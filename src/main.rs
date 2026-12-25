use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use axum::http::HeaderValue;
use clap::{Parser, Subcommand};
use jiff::{SignedDuration, civil::DateTime, tz::TimeZone};
use party::{
    admin::{
        ChangeNote, CommentRow, CssInfo, EmailTest, EmailTestResult, EventChangeResult,
        EventCreation, GuestEdit, GuestLink, GuestSummary, HostChangeBody, HostRequests,
        ImportGuests, ImportedRow, InviteResult, MergeRequest, MergeResult, NewEvent, NewGuest,
        NewInvite, PushInfo, PushTest, PushTestResult, RsvpRow, SetCss,
    },
    client::AdminClient,
    data::{self, Event},
    state::AppState,
};
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod install;

/// Invite-only party planning.
#[derive(Parser)]
#[command(name = "party-time", version, propagate_version = true)]
struct Cli {
    /// Address of the server's admin API.
    #[arg(
        long,
        env = "PARTY_ADMIN_URL",
        default_value = "http://127.0.0.1:6566",
        global = true
    )]
    admin_url: String,

    /// File the server writes its admin token to, and the CLI reads it from.
    #[arg(
        long,
        env = "PARTY_ADMIN_TOKEN_FILE",
        default_value = "admin.token",
        global = true
    )]
    admin_token_file: PathBuf,

    /// Database file. Used by `serve` and `init`.
    #[arg(long, env = "PARTY_DB", default_value = "data.duckdb", global = true)]
    db: PathBuf,

    /// Base URL used in invite links; Used by
    /// `serve` and `init`.
    #[arg(
        long,
        env = "PARTY_PUBLIC_URL",
        default_value = "http://localhost:6565",
        global = true
    )]
    public_url: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install party-time as a service: asks where and how (reverse proxy,
    /// TLS, ...) with sensible defaults, then installs with sudo. Rerun it
    /// to upgrade or change the answers.
    ///
    /// With --name or --guest it only sets up the database and its default
    /// host (with the server stopped), as before.
    Init {
        /// Only set up the database, with a new guest of this name as the
        /// default host.
        #[arg(long, conflicts_with = "guest")]
        name: Option<String>,
        #[arg(long, requires = "name")]
        email: Option<String>,
        /// Only set up the database, with an existing guest as the default
        /// host.
        #[arg(long)]
        guest: Option<i64>,
        /// Don't ask anything: take every default (the last run's answers).
        /// For upgrades.
        #[arg(long, conflicts_with_all = ["name", "guest"])]
        defaults: bool,
        /// Don't ask anything: take the answers from this JSON file (the
        /// keys of install.json, any left out keep their defaults, plus an
        /// optional "default_host": {"name": ..., "email": ...}). For
        /// unattended installs.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["name", "guest", "defaults"])]
        answers: Option<PathBuf>,
        /// Stage the install under DIR instead: no sudo, users, systemctl,
        /// proxy checks or certbot.
        #[arg(long, value_name = "DIR", conflicts_with_all = ["name", "guest"])]
        root: Option<PathBuf>,
        /// Internal: carry out a plan the questions produced, as root.
        #[arg(long, hide = true, value_name = "PLAN", conflicts_with_all = ["name", "guest"])]
        apply: Option<PathBuf>,
    },
    /// Run the web server and the local admin API.
    Serve {
        /// Public address guests connect to.
        #[arg(long, env = "PARTY_LISTEN", default_value = "0.0.0.0:6565")]
        listen: SocketAddr,
        /// Admin API address. Must be a loopback address.
        #[arg(long, env = "PARTY_ADMIN_LISTEN", default_value = "127.0.0.1:6566")]
        admin_listen: SocketAddr,
        /// IANA time zone that event times are in, e.g. America/Chicago.
        /// Defaults to this machine's zone.
        #[arg(long, env = "PARTY_TZ")]
        timezone: Option<String>,
        /// How long guests can still RSVP after an event ends (or, with no
        /// end time, starts), e.g. "24h", "90m" or "0s" to close RSVPs
        /// right away. Lets people say they went, or fix a missed answer.
        #[arg(long, env = "PARTY_RSVP_GRACE", default_value = "24h", value_parser = parse_grace)]
        rsvp_grace: SignedDuration,
        /// A guest's link stops working after this many days unused (each
        /// time it signs a browser in starts the count again); after that
        /// they sign in by email. 0 (the default) keeps links working
        /// forever. Needs outgoing email; ignored without it.
        #[arg(long, env = "PARTY_LINK_DAYS", default_value_t = 0)]
        link_days: u32,
        /// Let guests ask to host parties from their "Your link" page ("on"
        /// or "off"). See `guest requests`.
        #[arg(long, env = "PARTY_HOST_REQUESTS", default_value = "off",
              value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
        host_requests: bool,
        /// Let guests add passkeys (Face ID, fingerprint or PIN on their
        /// device) and sign in with them, beside links and email ("on" or
        /// "off"). Browsers only offer passkeys over HTTPS (or on localhost).
        #[arg(long, env = "PARTY_PASSKEYS", default_value = "on",
              value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
        passkeys: bool,
        /// Let guests turn on notifications in their browsers, beside email
        /// ("on" or "off"). Browsers only allow them over HTTPS (or on
        /// localhost).
        #[arg(long, env = "PARTY_PUSH", default_value = "on",
              value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
        push: bool,
        #[command(flatten)]
        email: party::email::EmailConfig,
    },
    /// Show or change the site's CSS framework. Takes effect immediately.
    #[command(subcommand)]
    Css(CssCommand),
    /// Browser notifications (PARTY_PUSH): how many browsers have them on,
    /// a test one, or a new key for them.
    #[command(subcommand)]
    Push(PushCommand),
    /// Add or remove an event's hosts.
    #[command(subcommand)]
    Host(HostCommand),
    /// Manage events.
    #[command(subcommand)]
    Event(EventCommand),
    /// Manage guests.
    #[command(subcommand)]
    Guest(GuestCommand),
    /// Outgoing email (set up with `party-time init`, or PARTY_EMAIL and
    /// friends in party-time.env).
    #[command(subcommand)]
    Email(EmailCommand),
    /// Invite a guest to an event and print their link. Each guest has one
    /// link that shows all of their events.
    Invite {
        #[arg(long)]
        event: i64,
        /// Guest ID, from `guest add` or `guest list`.
        #[arg(long)]
        guest: i64,
    },
    /// Show who's coming to an event, with their links.
    Rsvps {
        #[arg(long)]
        event: i64,
    },
    /// Show every comment on an event, private ones included.
    Comments {
        #[arg(long)]
        event: i64,
    },
    /// Save a backup of the database as a .tar.xz, while the server keeps
    /// running. Restore by stopping the server, deleting any leftover .wal
    /// file next to the database, and extracting it in place of the
    /// database file. Keep it private (it's saved readable only by you): it
    /// holds every guest's link and sign-ins, and the key browser
    /// notifications are signed with.
    Snapshot {
        /// Where to save it. Defaults to party-snapshot-<time>.tar.xz here.
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Give a guest a new link. Their old link stops working, and every
    /// browser they were signed in on is signed out.
    RotateLink {
        #[arg(long)]
        guest: i64,
        /// Replace their feed and calendar addresses too, which means they
        /// have to subscribe again. Without this those keep working.
        #[arg(long)]
        feed: bool,
        /// Don't sign them out anywhere: just a fresh link, say to resend
        /// one that expired (see PARTY_LINK_DAYS).
        #[arg(long)]
        keep_signed_in: bool,
    },
}

#[derive(Subcommand)]
enum EventCommand {
    /// Create an event.
    Add {
        #[arg(long)]
        title: String,
        /// Start time, e.g. "2027-01-02 19:00"
        #[arg(long, value_parser = parse_datetime)]
        when: DateTime,
        /// End time, e.g. "2027-01-02 23:00". Without one, the event counts
        /// as over once it starts.
        #[arg(long, value_parser = parse_datetime)]
        ends: Option<DateTime>,
        #[arg(long, default_value = "")]
        location: String,
        /// Markdown, shown on the event's page.
        #[arg(long, default_value = "", conflicts_with = "description_file")]
        description: String,
        /// Read the Markdown description from a file instead.
        #[arg(long)]
        description_file: Option<PathBuf>,
        /// Guest ID of a host; repeat for several. Defaults to the default
        /// host from `init`. Hosts are RSVP'd yes automatically.
        #[arg(long = "host")]
        hosts: Vec<i64>,
        /// How many people each guest may bring (0: nobody).
        #[arg(long, default_value_t = data::DEFAULT_PLUS_ONES,
              value_parser = clap::value_parser!(i64).range(0..=data::MAX_PLUS_ONES))]
        plus_ones: i64,
        /// When you'd like answers by, e.g. "2027-07-01 12:00". Shown on the
        /// party; guests can still answer after it.
        #[arg(long, value_parser = parse_datetime)]
        rsvp_by: Option<DateTime>,
        /// A door, gate or buzzer code: "Buzz 4B". Shown only to invited
        /// guests, on the party's page, until it ends; never in emails,
        /// calendars or feeds (so keep it out of --description).
        #[arg(long, conflicts_with = "no_code")]
        door_code: Option<String>,
        /// Guests don't need a code: the party's page says so, so nobody
        /// goes looking for one.
        #[arg(long)]
        no_code: bool,
    },
    /// List all events.
    List,
    /// Change an event's details. RSVPs and comments are kept. A new time
    /// or place puts a banner on the event and an entry in guests' feeds.
    Edit {
        /// The event's ID (see `event list`).
        id: i64,
        #[arg(long)]
        title: Option<String>,
        /// New start, e.g. "2027-07-10 18:00". An existing end time moves
        /// with it unless you also pass --ends.
        #[arg(long, value_parser = parse_datetime)]
        when: Option<DateTime>,
        #[arg(long, value_parser = parse_datetime, conflicts_with = "no_ends")]
        ends: Option<DateTime>,
        /// Remove the end time.
        #[arg(long)]
        no_ends: bool,
        #[arg(long)]
        location: Option<String>,
        #[arg(long, conflicts_with = "description_file")]
        description: Option<String>,
        #[arg(long)]
        description_file: Option<PathBuf>,
        /// How many people each guest may bring (0: nobody). Guests already
        /// bringing more keep their RSVP; hosts see them as over.
        #[arg(long, value_parser = clap::value_parser!(i64).range(0..=data::MAX_PLUS_ONES))]
        plus_ones: Option<i64>,
        /// When you'd like answers by, e.g. "2027-07-01 12:00".
        #[arg(long, value_parser = parse_datetime, conflicts_with = "no_rsvp_by")]
        rsvp_by: Option<DateTime>,
        /// Remove the RSVP-by time.
        #[arg(long)]
        no_rsvp_by: bool,
        /// A message for guests, shown in the banner: "Rain! Moved a week".
        #[arg(long, default_value = "")]
        note: String,
        /// Set the door, gate or buzzer code; "" removes it. Guests aren't
        /// emailed about it: it's only on the party's page.
        #[arg(long, conflicts_with = "no_code")]
        door_code: Option<String>,
        /// Say guests don't need a code (removes any code).
        #[arg(long)]
        no_code: bool,
    },
    /// Call an event off. Guests see a "Cancelled" banner and can't RSVP;
    /// RSVPs and comments are kept in case you restore it.
    Cancel {
        id: i64,
        /// Shown to guests: "Sorry, I've got the flu".
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Undo `event cancel`.
    Restore {
        id: i64,
        #[arg(long, default_value = "")]
        note: String,
    },
}

#[derive(Subcommand)]
enum EmailCommand {
    /// Send a test email through the running server's settings.
    Test {
        /// Where to send it.
        #[arg(long)]
        to: String,
    },
}

#[derive(Subcommand)]
enum CssCommand {
    /// Show the current CSS framework and the available presets.
    Show,
    /// Switch frameworks: a preset name (see `css show`) or any stylesheet
    /// URL, including a site path like /css/my-theme.css.
    Set {
        /// e.g. pico, water, or https://example.com/theme.css
        framework: String,
    },
}

#[derive(Subcommand)]
enum PushCommand {
    /// Whether guests can turn on browser notifications, and how many have.
    Show,
    /// Replace the key browser notifications are signed with, say after a
    /// snapshot (which holds it) got out: whoever has the old key could
    /// send notifications to guests' browsers as the site. Every browser's
    /// notifications stop until its guest next opens "Your link and
    /// settings", which renews them without asking again.
    NewKey,
    /// Send a test notification to every browser a guest has them on in,
    /// and say how each went.
    Test {
        /// Guest ID, from `guest list`.
        #[arg(long)]
        guest: i64,
    },
}

#[derive(Subcommand)]
enum HostCommand {
    /// Make a guest a host of an event (inviting them if needed).
    Add {
        #[arg(long)]
        event: i64,
        #[arg(long)]
        guest: i64,
    },
    /// Stop a guest hosting an event. They stay invited.
    Remove {
        #[arg(long)]
        event: i64,
        #[arg(long)]
        guest: i64,
    },
}

#[derive(Subcommand)]
enum GuestCommand {
    /// Create a guest and print their ID and link.
    Add {
        #[arg(long)]
        name: String,
        /// Optional; no two guests can share one.
        #[arg(long)]
        email: Option<String>,
    },
    /// List all guests with their IDs and links.
    List,
    /// Let a guest plan their own parties on the site. They host whatever
    /// they create.
    AllowEvents {
        /// The guest's ID (see `guest list`).
        id: i64,
    },
    /// Stop a guest creating parties. Ones they already made stay.
    DisallowEvents { id: i64 },
    /// List guests waiting on an answer to host. Say yes with
    /// `guest allow-events ID`, no with `guest deny-host ID`. Guests can
    /// only ask when `party-time init` turned it on (PARTY_HOST_REQUESTS).
    Requests,
    /// Say no to a guest's request to host. They can ask again later.
    DenyHost {
        /// The guest's ID (see `guest requests`).
        id: i64,
    },
    /// Change a guest's name or email. (Guests can also change both
    /// themselves, on their "Your link" page.)
    Edit {
        /// The guest's ID (see `guest list`).
        id: i64,
        #[arg(long)]
        name: Option<String>,
        /// No two guests can share one; see `guest merge` for duplicates.
        #[arg(long, conflicts_with = "no_email")]
        email: Option<String>,
        /// Remove their email.
        #[arg(long)]
        no_email: bool,
    },
    /// Combine two guests who are the same person. KEEP gets everything
    /// OTHER was invited to, said, created and added, and their email if
    /// KEEP has none; then OTHER is deleted and their link stops working.
    ///
    /// Without --yes it only shows what would happen.
    Merge {
        /// The guest who remains, keeping their name and link.
        keep: i64,
        /// The guest folded into KEEP and deleted.
        other: i64,
        /// Do it.
        #[arg(long)]
        yes: bool,
    },
    /// Write guests as CSV for a mail merge: name, email and invite link
    /// for everyone, or one event's guest list with their answers too.
    ///
    /// The links are the guests' logins, so treat the file like a password
    /// list and delete it once the emails are sent.
    Export {
        /// Only this event's guests, with their RSVPs and host flags.
        #[arg(long)]
        event: Option<i64>,
        /// Write here instead of standard output (created private, 0600).
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Create guests from a CSV and optionally invite them all to an event.
    ///
    /// Needs a header row with a `name` column; `email`, `guest_id` and
    /// `host` are optional, other columns are ignored, so an export can be
    /// imported again. Guests are matched by guest_id, then email, then
    /// name, and created when nothing matches. Nothing changes if any row is
    /// bad.
    Import {
        /// The CSV file, or - for standard input.
        file: PathBuf,
        /// Invite everyone to this event.
        #[arg(long)]
        event: Option<i64>,
        /// Make rows with host=yes hosts of the event. Without it they're
        /// only invited, so copying one party's list to another doesn't
        /// hand its hosts the new party's private comments.
        #[arg(long, requires = "event")]
        keep_hosts: bool,
    },
}

/// Accepts "2027-01-02 19:00" as well as ISO 8601's "2027-01-02T19:00".
fn parse_datetime(s: &str) -> Result<DateTime, String> {
    s.trim()
        .replacen(' ', "T", 1)
        .parse()
        .map_err(|e| format!("expected a date and time like \"2027-01-02 19:00\": {e}"))
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init {
            name,
            email,
            guest,
            defaults,
            answers,
            root,
            apply,
        } => {
            let spec = match (guest, name) {
                (Some(id), _) => data::HostSpec::Existing(id),
                (None, Some(name)) => data::HostSpec::New { name, email },
                (None, None) => {
                    return match apply {
                        Some(plan) => install::apply_file(&plan),
                        None => install::run(install::Options {
                            defaults,
                            answers,
                            root,
                        }),
                    };
                }
            };
            init(&cli.db, &cli.public_url, spec)?;
            println!("Start the server with `party-time serve`.");
            Ok(())
        }
        Command::Serve {
            listen,
            admin_listen,
            timezone,
            rsvp_grace,
            link_days,
            host_requests,
            passkeys,
            push,
            email,
        } => {
            let (db, public_url) = (cli.db, cli.public_url);
            let tz = match timezone {
                Some(name) => {
                    TimeZone::get(&name).with_context(|| format!("unknown time zone {name:?}"))?
                }
                None => TimeZone::system(),
            };
            tokio::runtime::Runtime::new()?.block_on(serve(
                listen,
                admin_listen,
                &db,
                &public_url,
                tz,
                rsvp_grace,
                link_days,
                host_requests,
                passkeys,
                push,
                &email,
                &cli.admin_token_file,
            ))
        }
        command => run_admin_command(
            command,
            AdminClient::new(&cli.admin_url, &cli.admin_token_file)?,
        ),
    }
}

/// A non-negative duration like "24h" or "PT24H".
fn parse_grace(s: &str) -> Result<SignedDuration, String> {
    let d: SignedDuration = s
        .trim()
        .parse()
        .map_err(|e| format!("{e} (try something like 24h or 90m)"))?;
    if d.is_negative() {
        return Err("can't be negative".into());
    }
    Ok(d)
}

/// Opens the database directly (not through the server), so it must run
/// while the server is stopped: DuckDB lets only one process open the file.
fn init(db: &Path, public_url: &str, spec: data::HostSpec) -> anyhow::Result<()> {
    let spec = match spec {
        data::HostSpec::New { name, email } => {
            let name = name.trim().to_string();
            if name.is_empty() {
                bail!("--name can't be empty");
            }
            let email = email
                .map(|e| e.trim().to_lowercase())
                .filter(|e| !e.is_empty());
            data::HostSpec::New { name, email }
        }
        existing => existing,
    };
    let mut conn = duckdb::Connection::open(db).with_context(|| {
        format!(
            "opening {} (stop `party-time serve` first; only one process can use it)",
            db.display()
        )
    })?;
    let link = |g: &data::Guest| format!("{}/i/{}", public_url.trim_end_matches('/'), g.token);
    match data::initialize(&mut conn, spec)? {
        data::InitOutcome::Initialized {
            host,
            events_assigned,
        } => {
            println!(
                "Initialized {}. Default host: {} (guest {}).",
                db.display(),
                host.name,
                host.id
            );
            if events_assigned > 0 {
                println!("They now host the {events_assigned} existing events, RSVP'd yes.");
            }
            println!("Their link: {}", link(&host));
        }
        data::InitOutcome::AlreadyInitialized(host) => {
            bail!(
                "{} is already initialized; the default host is {} (guest {})",
                db.display(),
                host.name,
                host.id
            )
        }
        data::InitOutcome::NoSuchGuest(id) => bail!("no guest with id {id}"),
        data::InitOutcome::EmailTaken(g) => bail!(
            "{} already belongs to guest {} ({}); use `init --guest {}`",
            g.email.as_deref().unwrap_or_default(),
            g.id,
            g.name,
            g.id
        ),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // `serve`'s flags, passed through
async fn serve(
    listen: SocketAddr,
    admin_listen: SocketAddr,
    db: &Path,
    public_url: &str,
    tz: TimeZone,
    rsvp_grace: SignedDuration,
    link_days: u32,
    host_requests: bool,
    passkeys: bool,
    push: bool,
    email: &party::email::EmailConfig,
    token_file: &Path,
) -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                format!(
                    "{}=debug,party=debug,tower_http=debug",
                    env!("CARGO_CRATE_NAME")
                )
                .into()
            }),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    if !admin_listen.ip().is_loopback() {
        bail!("--admin-listen must be a loopback address, got {admin_listen}");
    }

    let admin_token = data::new_token();
    write_private_file(token_file, &admin_token)
        .with_context(|| format!("writing admin token to {}", token_file.display()))?;

    let mut templates = minijinja::Environment::new();
    templates.set_loader(minijinja::path_loader("public/templates"));
    tracing::info!(
        "event times are in {}",
        tz.iana_name().unwrap_or("this machine's local time zone")
    );
    tracing::info!("RSVPs stay open for {rsvp_grace:#} after an event ends");
    let mailer = email.mailer().context("outgoing email settings")?;
    match &mailer {
        Some(m) => tracing::info!("outgoing email: {} from {}", m.describe(), m.from()),
        None => tracing::info!("outgoing email is off"),
    }
    let state = AppState::new(db, templates, public_url, admin_token, tz, rsvp_grace)
        .await
        .with_context(|| format!("opening database {}", db.display()))?
        .with_mailer(mailer)
        .with_host_requests(host_requests)
        .with_passkeys(passkeys)
        .with_link_days(link_days)
        .with_push(push)
        .await
        .context("browser notifications' key")?;
    match (state.push(), state.public_url.starts_with("https://")) {
        (Some(_), false) if !state.public_url.contains("://localhost") => tracing::warn!(
            "browser notifications are on, but browsers only allow them over HTTPS; {} isn't",
            state.public_url
        ),
        (Some(_), _) => tracing::info!("guests can turn on notifications in their browsers"),
        (None, _) => tracing::info!("browser notifications are off"),
    }
    match &state.passkeys {
        Some(rp) if !rp.origin.starts_with("https://") && rp.id != "localhost" => {
            tracing::warn!(
                "passkeys are on, but browsers only offer them over HTTPS; {} isn't",
                rp.origin
            )
        }
        Some(rp) => tracing::info!("guests can sign in with passkeys for {}", rp.id),
        None => tracing::info!("passkeys are off"),
    }
    match state.link_days {
        Some(days) => tracing::info!("guests' links stop working after {days} days unused"),
        None if link_days > 0 => tracing::warn!(
            "PARTY_LINK_DAYS is set but outgoing email is off, so links stay permanent"
        ),
        None => tracing::info!("guests' links don't expire"),
    }
    party::notify::spawn_reminders(state.clone());
    tracing::info!(
        "guests {} ask to host parties",
        if host_requests { "can" } else { "can't" }
    );
    tracing::info!("CSS framework: {} ({})", state.css().spec, state.css().url);

    let public = party::web::router(state.clone())
        .layer(TraceLayer::new_for_http())
        .layer(
            CorsLayer::new()
                .allow_origin("https://freemasen.com".parse::<HeaderValue>().unwrap())
                .allow_private_network(true),
        );
    let admin = party::admin::router(state).layer(TraceLayer::new_for_http());

    let public_listener = tokio::net::TcpListener::bind(listen).await?;
    let admin_listener = tokio::net::TcpListener::bind(admin_listen).await?;
    tracing::info!("guests: http://{listen}, admin API: http://{admin_listen}");
    tokio::try_join!(
        async {
            axum::serve(
                public_listener,
                public.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        },
        async { axum::serve(admin_listener, admin).await },
    )?;
    Ok(())
}

/// Writes `contents` to `path`, readable only by the current user.
fn print_push(info: &PushInfo) {
    if !info.on {
        println!("Browser notifications are off (PARTY_PUSH=off).");
    }
    match (info.browsers, info.guests) {
        (0, _) => println!("No browser has notifications on."),
        (1, _) => println!("1 browser has notifications on."),
        (b, 1) => println!("{b} browsers have notifications on, all one guest's."),
        (b, g) => println!("{b} browsers have notifications on, for {g} guests."),
    }
}

fn write_private_file(path: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        // `mode` only applies when the file is created; tighten an existing one too.
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(contents.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}

/// "2026-12-31 20:00 → 2027-01-01 01:00", compact for the terminal.
fn describe_span(e: &Event) -> String {
    const FMT: &str = "%Y-%m-%d %H:%M";
    match e.ends_at {
        Some(end) => format!("{} → {}", e.starts_at.strftime(FMT), end.strftime(FMT)),
        None => e.starts_at.strftime(FMT).to_string(),
    }
}

/// Nothing emails guests, so say who might be caught out.
fn print_to_tell(event_id: i64, names: &[String]) {
    if names.is_empty() {
        return;
    }
    println!(
        "{} said yes or maybe and may not check the site: {}",
        names.len(),
        names.join(", ")
    );
    println!(
        "For a mail merge with their links: party-time guest export --event {event_id} -o guests.csv"
    );
}

fn print_css(info: &CssInfo) {
    println!("Current: {} ({})", info.current.spec, info.current.url);
    println!("Presets:");
    for (name, url) in &info.presets {
        let marker = if *name == info.current.spec { "*" } else { " " };
        println!("  {marker} {name:<8} {url}");
    }
}

fn describe_plus_ones(limit: i64) -> String {
    match limit {
        0 => "Guests can't bring anyone.".into(),
        1 => "Guests can bring one person.".into(),
        n => format!("Guests can bring up to {n} people."),
    }
}

fn set_door(
    client: &AdminClient,
    event: i64,
    code: Option<String>,
    no_code: bool,
) -> anyhow::Result<data::DoorCode> {
    let body = data::DoorCode {
        code: code.unwrap_or_default(),
        none_needed: no_code,
    };
    client.post(&format!("/events/{event}/door"), &body)
}

fn describe_door(door: &data::DoorCode) -> String {
    match (door.code.as_str(), door.none_needed) {
        ("", true) => "No door code needed: the party's page tells guests so.".into(),
        ("", false) => "No door code.".into(),
        (code, _) => format!("Door code: {code} (only on the party's page, for invited guests)"),
    }
}

fn run_admin_command(command: Command, client: AdminClient) -> anyhow::Result<()> {
    match command {
        Command::Serve { .. } | Command::Init { .. } => unreachable!("handled in main"),
        Command::Event(EventCommand::Add {
            title,
            when,
            ends,
            location,
            description,
            description_file,
            hosts,
            plus_ones,
            rsvp_by,
            door_code,
            no_code,
        }) => {
            let description = match description_file {
                Some(path) => std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
                None => description,
            };
            let event: Event = client.post(
                "/events",
                &NewEvent {
                    title,
                    starts_at: when,
                    ends_at: ends,
                    location,
                    description,
                    plus_one_limit: Some(plus_ones),
                    rsvp_by,
                    host_ids: hosts,
                },
            )?;
            println!(
                "Created event {}: {} ({})",
                event.id,
                event.title,
                describe_span(&event)
            );
            println!("{}", describe_plus_ones(event.plus_one_limit));
            println!("Hosted by {}", event.hosts.join(", "));
            if door_code.is_some() || no_code {
                let door = set_door(&client, event.id, door_code, no_code)?;
                println!("{}", describe_door(&door));
            }
        }
        Command::Event(EventCommand::Edit {
            id,
            title,
            when,
            ends,
            no_ends,
            location,
            description,
            description_file,
            plus_ones,
            rsvp_by,
            no_rsvp_by,
            note,
            door_code,
            no_code,
        }) => {
            let door_only = door_code.is_some() || no_code;
            if door_only {
                let door = set_door(&client, id, door_code, no_code)?;
                println!("Event {id}: {}", describe_door(&door));
            }
            let door_only = door_only
                && title.is_none()
                && when.is_none()
                && ends.is_none()
                && !no_ends
                && location.is_none()
                && description.is_none()
                && description_file.is_none()
                && plus_ones.is_none()
                && rsvp_by.is_none()
                && !no_rsvp_by;
            if door_only {
                return Ok(());
            }
            let description = match description_file {
                Some(path) => Some(
                    std::fs::read_to_string(&path)
                        .with_context(|| format!("reading {}", path.display()))?,
                ),
                None => description,
            };
            let edit = data::EventEdit {
                title,
                starts_at: when,
                ends_at: ends,
                clear_ends: no_ends,
                location,
                description,
                plus_one_limit: plus_ones,
                rsvp_by,
                clear_rsvp_by: no_rsvp_by,
                note,
            };
            let r: EventChangeResult = client.post(&format!("/events/{id}/edit"), &edit)?;
            if plus_ones.is_some() {
                println!("{}", describe_plus_ones(r.event.plus_one_limit));
            }
            if rsvp_by.is_some() || no_rsvp_by {
                match r.event.rsvp_by {
                    Some(by) => {
                        println!("Answers wanted by {}", by.strftime("%a %b %-d, %-I:%M %p"))
                    }
                    None => println!("No RSVP-by time."),
                }
            }
            match &r.change {
                None if plus_ones.is_some() || rsvp_by.is_some() || no_rsvp_by => {}
                None => println!("Nothing changed: event {id} already looks like that."),
                Some(change) => {
                    println!(
                        "Updated event {id}: {} ({})",
                        r.event.title,
                        describe_span(&r.event)
                    );
                    let b = &change.before;
                    if let Some(old) = &b.title {
                        println!("  title was: {old}");
                    }
                    if b.starts_at.is_some() || b.ends_changed {
                        let old = Event {
                            starts_at: b.starts_at.unwrap_or(r.event.starts_at),
                            ends_at: if b.ends_changed {
                                b.ends_at
                            } else {
                                r.event.ends_at
                            },
                            ..r.event.clone()
                        };
                        println!("  time was:  {}", describe_span(&old));
                    }
                    if let Some(old) = &b.location {
                        println!(
                            "  place was: {}",
                            if old.is_empty() { "(none)" } else { old }
                        );
                    }
                    if b.description_changed {
                        println!("  description updated");
                    }
                    if b.moved() {
                        println!("Guests see a banner on the event and an entry in their feeds.");
                    }
                }
            }
            print_to_tell(id, &r.to_tell);
        }
        Command::Event(EventCommand::Cancel { id, note }) => {
            let r: EventChangeResult =
                client.post(&format!("/events/{id}/cancel"), &ChangeNote { note })?;
            println!(
                "Cancelled event {id}: {} ({}).",
                r.event.title,
                describe_span(&r.event)
            );
            println!(
                "Guests see a \"Cancelled\" banner and a feed entry, and can't RSVP. `event restore {id}` undoes it."
            );
            print_to_tell(id, &r.to_tell);
        }
        Command::Event(EventCommand::Restore { id, note }) => {
            let r: EventChangeResult =
                client.post(&format!("/events/{id}/restore"), &ChangeNote { note })?;
            println!(
                "Event {id} is back on: {} ({}).",
                r.event.title,
                describe_span(&r.event)
            );
            print_to_tell(id, &r.to_tell);
        }
        Command::Css(CssCommand::Show) => {
            let info: CssInfo = client.get("/css")?;
            print_css(&info);
        }
        Command::Css(CssCommand::Set { framework }) => {
            let info: CssInfo = client.post("/css", &SetCss { spec: framework })?;
            println!("Switched; pages use it on their next load.");
            print_css(&info);
        }
        Command::Push(PushCommand::Show) => {
            let info: PushInfo = client.get("/push")?;
            print_push(&info);
        }
        Command::Push(PushCommand::NewKey) => {
            let info: PushInfo = client.post("/push/new-key", &serde_json::json!({}))?;
            let dropped = info.dropped.unwrap_or(0);
            println!(
                "New key saved; the old one can't send to anyone now. {}",
                match dropped {
                    0 => "No browser had notifications on.".to_string(),
                    1 => "One browser's notifications stop until its guest opens \
                          \"Your link and settings\" again, which renews them."
                        .to_string(),
                    n => format!(
                        "{n} browsers' notifications stop until their guests open \
                         \"Your link and settings\" again, which renews them."
                    ),
                }
            );
            if !info.on {
                println!(
                    "(Browser notifications are off: PARTY_PUSH. The key is kept for when they're on.)"
                );
            }
        }
        Command::Push(PushCommand::Test { guest }) => {
            let r: PushTestResult = client.post("/push/test", &PushTest { guest })?;
            let name = &r.name;
            match r.delivered {
                0 => {}
                1 => println!("Sent a test notification to {name}'s browser."),
                n => println!("Sent a test notification to {n} of {name}'s browsers."),
            }
            match r.gone {
                0 => {}
                1 => println!("One browser had turned them off or expired; it's forgotten now."),
                n => {
                    println!("{n} browsers had turned them off or expired; they're forgotten now.")
                }
            }
            for e in &r.failed {
                println!("Couldn't reach a browser: {e}");
            }
            if r.delivered == 0 {
                anyhow::bail!("no browser of {name}'s took the test notification");
            }
        }
        Command::Host(HostCommand::Add { event, guest }) => {
            let g: GuestLink = client.post(
                &format!("/events/{event}/hosts"),
                &HostChangeBody { guest_id: guest },
            )?;
            println!(
                "{} (guest {}) now hosts event {event}, RSVP'd yes.",
                g.name, g.guest_id
            );
            println!("Their link: {}", g.link);
        }
        Command::Host(HostCommand::Remove { event, guest }) => {
            let g: GuestLink = client.post(
                &format!("/events/{event}/hosts/remove"),
                &HostChangeBody { guest_id: guest },
            )?;
            println!(
                "{} (guest {}) no longer hosts event {event}; they're still invited.",
                g.name, g.guest_id
            );
        }
        Command::Event(EventCommand::List) => {
            let events: Vec<Event> = client.get("/events")?;
            if events.is_empty() {
                println!("No events yet. Create one with `party-time event add`.");
            }
            for e in events {
                let cancelled = if e.cancelled { "  [cancelled]" } else { "" };
                println!(
                    "{:>4}  {:<33}  {}  {}{cancelled}",
                    e.id,
                    describe_span(&e),
                    e.title,
                    e.location
                );
                println!("      hosted by {}", e.hosts.join(", "));
            }
        }
        Command::Guest(GuestCommand::Add { name, email }) => {
            let g: GuestLink = client.post("/guests", &NewGuest { name, email })?;
            println!("Created guest {}: {}", g.guest_id, g.name);
            println!(
                "Invite them with `party-time invite --event <ID> --guest {}`",
                g.guest_id
            );
            println!("Their link: {}", g.link);
        }
        Command::Guest(GuestCommand::List) => {
            let guests: Vec<GuestSummary> = client.get("/guests")?;
            if guests.is_empty() {
                println!("No guests yet. Create one with `party-time guest add`.");
            }
            for GuestSummary {
                guest: g,
                invitations,
            } in guests
            {
                let email = g.email.as_deref().unwrap_or("-");
                let events = if invitations == 1 { "event" } else { "events" };
                let creates = if g.can_create_events {
                    "  [can create events]"
                } else {
                    ""
                };
                let added = match (g.added_by, g.link_unclaimed) {
                    (Some(host), true) => {
                        format!("  [added by guest {host}; hasn't opened their link yet]")
                    }
                    (Some(host), false) => format!("  [added by guest {host}]"),
                    (None, _) => String::new(),
                };
                println!(
                    "{:>4}  {}  <{email}>  ({invitations} {events}){creates}{added}",
                    g.guest_id, g.name
                );
                println!("      link: {}", g.link);
                println!("      feed: {}", g.feed);
                println!("      calendar: {}", g.calendar);
            }
        }
        Command::Guest(GuestCommand::AllowEvents { id }) => {
            let g: GuestLink = client.post(
                &format!("/guests/{id}/event-creation"),
                &EventCreation { allowed: true },
            )?;
            let site = g
                .link
                .rsplit_once("/i/")
                .map_or(g.link.as_str(), |(base, _)| base);
            println!(
                "{} (guest {}) can now create parties at {site}/events/new.",
                g.name, g.guest_id
            );
            println!(
                "They host whatever they create, and can invite people by email from its page."
            );
        }
        Command::Guest(GuestCommand::Edit {
            id,
            name,
            email,
            no_email,
        }) => {
            let g: GuestLink = client.post(
                &format!("/guests/{id}/edit"),
                &GuestEdit {
                    name,
                    email,
                    clear_email: no_email,
                },
            )?;
            println!(
                "Guest {}: {} <{}>",
                g.guest_id,
                g.name,
                g.email.as_deref().unwrap_or("no email")
            );
        }
        Command::Guest(GuestCommand::Merge { keep, other, yes }) => {
            let m: MergeResult = client.post(
                "/guests/merge",
                &MergeRequest {
                    keep,
                    other,
                    dry_run: !yes,
                },
            )?;
            let removed = match &m.removed_email {
                Some(e) => format!("{} <{e}> (guest {})", m.removed_name, m.removed_id),
                None => format!("{} (guest {})", m.removed_name, m.removed_id),
            };
            let kept = format!("{} (guest {})", m.kept.name, m.kept.guest_id);
            if m.dry_run {
                println!("Merging {removed} into {kept} would make these changes:");
            } else {
                println!("Merged {removed} into {kept}:");
            }
            let mut lines = Vec::new();
            let mut count = |n: usize, what: &str| {
                if n > 0 {
                    lines.push(format!("{n} {what}"));
                }
            };
            count(m.invitations_moved, "invitation(s) moved over");
            count(
                m.invitations_combined,
                "invitation(s) to events both were invited to combined",
            );
            count(m.comments_moved, "comment(s) moved over");
            count(m.events_moved, "event(s) they created moved over");
            count(m.guests_added_moved, "guest(s) they added moved over");
            count(m.invites_sent_moved, "invitation(s) they sent moved over");
            if m.default_host_moved {
                lines.push(format!("{} becomes the default host", m.kept.name));
            }
            if m.email_moved {
                lines.push(format!(
                    "{} gets the email {}",
                    m.kept.name,
                    m.kept.email.as_deref().unwrap_or_default()
                ));
            }
            lines.push(format!(
                "guest {} deleted, so their link stops working",
                m.removed_id
            ));
            for l in lines {
                println!("  - {l}");
            }
            if m.dry_run {
                println!("Nothing has changed yet. Run it again with --yes to merge.");
            } else {
                println!("{}'s link: {}", m.kept.name, m.kept.link);
            }
        }
        Command::Email(EmailCommand::Test { to }) => {
            let r: EmailTestResult = client.post("/email/test", &EmailTest { to: to.clone() })?;
            println!("Sent a test email to {to} via {}.", r.via);
        }
        Command::Guest(GuestCommand::Requests) => {
            let HostRequests {
                enabled,
                requests: rows,
            } = client.get("/guests/host-requests")?;
            if !enabled {
                println!(
                    "Guests can't ask to host from the site (turn it on with `sudo party-time init`)."
                );
            }
            if rows.is_empty() {
                println!("Nobody is waiting to host.");
            }
            for r in rows {
                let email = r.email.as_deref().unwrap_or("no email");
                println!(
                    "{:>4}  {}  <{email}>  asked {} UTC",
                    r.guest_id,
                    r.name,
                    r.asked_at.replace('T', " ")
                );
            }
        }
        Command::Guest(GuestCommand::DenyHost { id }) => {
            let g: GuestLink =
                client.post(&format!("/guests/{id}/deny-host"), &serde_json::json!({}))?;
            println!(
                "Said no to {} (guest {}) hosting. They can ask again later.",
                g.name, g.guest_id
            );
        }
        Command::Guest(GuestCommand::DisallowEvents { id }) => {
            let g: GuestLink = client.post(
                &format!("/guests/{id}/event-creation"),
                &EventCreation { allowed: false },
            )?;
            println!(
                "{} (guest {}) can no longer create parties. Parties they already made are unchanged.",
                g.name, g.guest_id
            );
        }
        Command::Guest(GuestCommand::Export { event, output }) => {
            let path = match event {
                Some(event) => format!("/events/{event}/guests.csv"),
                None => "/guests.csv".to_string(),
            };
            let (_, csv) = client.get_download(&path)?;
            let csv = String::from_utf8(csv).context("the server sent CSV that isn't UTF-8")?;
            match output {
                Some(path) => {
                    write_private_file(&path, &csv)
                        .with_context(|| format!("writing {}", path.display()))?;
                    let rows = csv.lines().count().saturating_sub(1);
                    eprintln!("Wrote {rows} guests to {}.", path.display());
                }
                None => print!("{csv}"),
            }
        }
        Command::Guest(GuestCommand::Import {
            file,
            event,
            keep_hosts,
        }) => {
            let text = if file.as_os_str() == "-" {
                std::io::read_to_string(std::io::stdin()).context("reading standard input")?
            } else {
                std::fs::read_to_string(&file)
                    .with_context(|| format!("reading {}", file.display()))?
            };
            let mut rows = party::guest_csv::parse_import(&text)?;
            let mut demoted = 0;
            if !keep_hosts {
                for r in rows.iter_mut().filter(|r| r.host) {
                    r.host = false;
                    demoted += 1;
                }
            }
            let imported: Vec<ImportedRow> = client.post(
                "/guests/import",
                &ImportGuests {
                    event_id: event,
                    rows,
                },
            )?;
            let mut created = 0;
            let mut invited = 0;
            for r in &imported {
                let matched = match r.matched {
                    data::Matched::Created => "new guest",
                    data::Matched::ById => "matched by id",
                    data::Matched::ByEmail => "matched by email",
                    data::Matched::ByName => "matched by name",
                };
                let action = match r.invited {
                    data::Invited::NotAsked => "",
                    data::Invited::Invited => ", invited",
                    data::Invited::AlreadyInvited => ", already invited",
                    data::Invited::MadeHost => ", now a host",
                    data::Invited::AlreadyHost => ", already a host",
                };
                created += usize::from(r.matched == data::Matched::Created);
                invited += usize::from(matches!(
                    r.invited,
                    data::Invited::Invited | data::Invited::MadeHost
                ));
                println!(
                    "line {:>3}  {:>4}  {}  ({matched}{action})",
                    r.line, r.guest.guest_id, r.guest.name
                );
            }
            let plural = |n: usize, one: &str, many: &str| {
                format!("{n} {}", if n == 1 { one } else { many })
            };
            print!(
                "Imported {}: {}",
                plural(imported.len(), "row", "rows"),
                plural(created, "new guest", "new guests")
            );
            match event {
                Some(event) => println!(", {invited} newly invited to event {event}."),
                None => println!("."),
            }
            if demoted > 0 && event.is_some() {
                println!(
                    "{} marked host in the file only invited; pass --keep-hosts to make them hosts.",
                    plural(demoted, "guest", "guests")
                );
            }
            if created > 0 {
                println!("New guests need their link before they can see anything:");
                for r in imported
                    .iter()
                    .filter(|r| r.matched == data::Matched::Created)
                {
                    println!("  {}: {}", r.guest.name, r.guest.link);
                }
            }
        }
        Command::Invite { event, guest } => {
            let r: InviteResult = client.post(
                "/invites",
                &NewInvite {
                    event_id: event,
                    guest_id: guest,
                },
            )?;
            let g = r.guest;
            if r.already_invited {
                println!(
                    "{} (guest {}) was already invited to event {event}.",
                    g.name, g.guest_id
                );
            } else {
                println!(
                    "Invited {} (guest {}) to event {event}.",
                    g.name, g.guest_id
                );
            }
            println!("Their link (same for all their events): {}", g.link);
        }
        Command::Rsvps { event } => {
            let rows: Vec<RsvpRow> = client.get(&format!("/events/{event}/rsvps"))?;
            if rows.is_empty() {
                println!("Nobody is invited to event {event} yet.");
            }
            for r in rows {
                let email = r.guest.email.as_deref().unwrap_or("-");
                let response = r.response.as_deref().unwrap_or("(no reply)");
                let host = if r.is_host { "  [host]" } else { "" };
                println!(
                    "{:>4}  {:<10}  {}  <{email}>{host}",
                    r.guest.guest_id, response, r.guest.name
                );
                println!("      link: {}", r.guest.link);
            }
        }
        Command::Comments { event } => {
            let comments: Vec<CommentRow> = client.get(&format!("/events/{event}/comments"))?;
            if comments.is_empty() {
                println!("No comments on event {event} yet.");
            }
            for CommentRow {
                comment: c,
                submitted,
            } in comments
            {
                let private = if c.private { "  [private]" } else { "" };
                let deleted = if c.deleted {
                    "  [deleted by its author]"
                } else {
                    ""
                };
                println!(
                    "{submitted}  {} (guest {}){private}{deleted}",
                    c.author, c.guest_id
                );
                for line in c.content.lines() {
                    println!("    {line}");
                }
            }
        }
        Command::Snapshot { output } => {
            let (suggested, archive) = client.post_download("/snapshot")?;
            let path = output.unwrap_or_else(|| {
                PathBuf::from(suggested.unwrap_or_else(|| "party-snapshot.tar.xz".into()))
            });
            // create_new: never overwrite an existing backup. Only its owner
            // can read it: it holds every guest's link and sign-ins, and the
            // key browser notifications are signed with.
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            std::io::Write::write_all(&mut file, &archive)
                .with_context(|| format!("writing {}", path.display()))?;
            println!(
                "Saved {} ({} KB).",
                path.display(),
                archive.len().div_ceil(1024)
            );
            println!(
                "To restore: stop the server, delete the database's .wal file if there is one \
                 (it belongs to the old database), then `tar -xJf {}` where the database lives.",
                path.display()
            );
        }
        Command::RotateLink {
            guest,
            feed,
            keep_signed_in,
        } => {
            let g: GuestLink = client.post_empty(&format!(
                "/guests/{guest}/rotate-link?feed={feed}&keep_sessions={keep_signed_in}"
            ))?;
            println!("New link for {} (the old one no longer works):", g.name);
            if !keep_signed_in {
                println!("They're signed out everywhere until they open it (or sign in by email).");
            }
            println!("{}", g.link);
            if feed {
                println!(
                    "Their feed and calendar URLs changed too, so they'll need to subscribe again:"
                );
            } else {
                println!("Their feed and calendar URLs didn't change (--feed replaces them too):");
            }
            println!("  {}", g.feed);
            println!("  {}", g.calendar);
        }
    }
    Ok(())
}
