use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use axum::http::HeaderValue;
use clap::{Parser, Subcommand};
use jiff::{civil::DateTime, tz::TimeZone};
use party::{
    admin::{CommentRow, GuestLink, GuestSummary, InviteResult, NewEvent, NewGuest, NewInvite, RsvpRow},
    client::AdminClient,
    data::{self, Event},
    state::AppState,
};
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Invite-only party planning.
#[derive(Parser)]
#[command(name = "party-time")]
struct Cli {
    /// Address of the server's admin API.
    #[arg(long, env = "PARTY_ADMIN_URL", default_value = "http://127.0.0.1:6566", global = true)]
    admin_url: String,

    /// File the server writes its admin token to, and the CLI reads it from.
    #[arg(long, env = "PARTY_ADMIN_TOKEN_FILE", default_value = "admin.token", global = true)]
    admin_token_file: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web server and the local admin API.
    Serve {
        /// Public address guests connect to.
        #[arg(long, env = "PARTY_LISTEN", default_value = "0.0.0.0:6565")]
        listen: SocketAddr,
        /// Admin API address. Must be a loopback address.
        #[arg(long, env = "PARTY_ADMIN_LISTEN", default_value = "127.0.0.1:6566")]
        admin_listen: SocketAddr,
        #[arg(long, env = "PARTY_DB", default_value = "data.duckdb")]
        db: PathBuf,
        /// Base URL used in invite links, e.g. https://mashton.party
        #[arg(long, env = "PARTY_PUBLIC_URL", default_value = "http://localhost:6565")]
        public_url: String,
        /// IANA time zone that event times are in, e.g. America/Chicago.
        /// Defaults to this machine's zone.
        #[arg(long, env = "PARTY_TZ")]
        timezone: Option<String>,
    },
    /// Manage events.
    #[command(subcommand)]
    Event(EventCommand),
    /// Manage guests.
    #[command(subcommand)]
    Guest(GuestCommand),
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
    /// Give a guest a new link. Their old link stops working.
    RotateLink {
        #[arg(long)]
        guest: i64,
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
    },
    /// List all events.
    List,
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
        Command::Serve { listen, admin_listen, db, public_url, timezone } => {
            let tz = match timezone {
                Some(name) => TimeZone::get(&name)
                    .with_context(|| format!("unknown time zone {name:?}"))?,
                None => TimeZone::system(),
            };
            tokio::runtime::Runtime::new()?.block_on(serve(
                listen,
                admin_listen,
                &db,
                &public_url,
                tz,
                &cli.admin_token_file,
            ))
        }
        command => run_admin_command(
            command,
            AdminClient::new(&cli.admin_url, &cli.admin_token_file)?,
        ),
    }
}

async fn serve(
    listen: SocketAddr,
    admin_listen: SocketAddr,
    db: &Path,
    public_url: &str,
    tz: TimeZone,
    token_file: &Path,
) -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                format!("{}=debug,party=debug,tower_http=debug", env!("CARGO_CRATE_NAME")).into()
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
    let state = AppState::new(db, templates, public_url, admin_token, tz)
        .await
        .with_context(|| format!("opening database {}", db.display()))?;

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
        async { axum::serve(public_listener, public).await },
        async { axum::serve(admin_listener, admin).await },
    )?;
    Ok(())
}

/// Writes `contents` to `path`, readable only by the current user.
fn write_private_file(path: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::io::Write;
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

fn run_admin_command(command: Command, client: AdminClient) -> anyhow::Result<()> {
    match command {
        Command::Serve { .. } => unreachable!("handled in main"),
        Command::Event(EventCommand::Add { title, when, ends, location, description, description_file }) => {
            let description = match description_file {
                Some(path) => std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
                None => description,
            };
            let event: Event = client.post(
                "/events",
                &NewEvent { title, starts_at: when, ends_at: ends, location, description },
            )?;
            println!("Created event {}: {} ({})", event.id, event.title, describe_span(&event));
        }
        Command::Event(EventCommand::List) => {
            let events: Vec<Event> = client.get("/events")?;
            if events.is_empty() {
                println!("No events yet. Create one with `party-time event add`.");
            }
            for e in events {
                println!("{:>4}  {:<33}  {}  {}", e.id, describe_span(&e), e.title, e.location);
            }
        }
        Command::Guest(GuestCommand::Add { name, email }) => {
            let g: GuestLink = client.post("/guests", &NewGuest { name, email })?;
            println!("Created guest {}: {}", g.guest_id, g.name);
            println!("Invite them with `party-time invite --event <ID> --guest {}`", g.guest_id);
            println!("Their link: {}", g.link);
        }
        Command::Guest(GuestCommand::List) => {
            let guests: Vec<GuestSummary> = client.get("/guests")?;
            if guests.is_empty() {
                println!("No guests yet. Create one with `party-time guest add`.");
            }
            for GuestSummary { guest: g, invitations } in guests {
                let email = g.email.as_deref().unwrap_or("-");
                let events = if invitations == 1 { "event" } else { "events" };
                println!("{:>4}  {}  <{email}>  ({invitations} {events})", g.guest_id, g.name);
                println!("      link: {}", g.link);
            }
        }
        Command::Invite { event, guest } => {
            let r: InviteResult =
                client.post("/invites", &NewInvite { event_id: event, guest_id: guest })?;
            let g = r.guest;
            if r.already_invited {
                println!("{} (guest {}) was already invited to event {event}.", g.name, g.guest_id);
            } else {
                println!("Invited {} (guest {}) to event {event}.", g.name, g.guest_id);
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
                println!("{:>4}  {:<10}  {}  <{email}>", r.guest.guest_id, response, r.guest.name);
                println!("      link: {}", r.guest.link);
            }
        }
        Command::Comments { event } => {
            let comments: Vec<CommentRow> = client.get(&format!("/events/{event}/comments"))?;
            if comments.is_empty() {
                println!("No comments on event {event} yet.");
            }
            for CommentRow { comment: c, submitted } in comments {
                let private = if c.private { "  [private]" } else { "" };
                println!("{submitted}  {} (guest {}){private}", c.author, c.guest_id);
                for line in c.content.lines() {
                    println!("    {line}");
                }
            }
        }
        Command::RotateLink { guest } => {
            let g: GuestLink = client.post_empty(&format!("/guests/{guest}/rotate-link"))?;
            println!("New link for {} (the old one no longer works):", g.name);
            println!("{}", g.link);
        }
    }
    Ok(())
}
