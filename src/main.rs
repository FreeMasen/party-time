use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use axum::http::HeaderValue;
use clap::{Parser, Subcommand};
use party::{
    admin::{GuestLink, NewEvent, NewInvite, RsvpRow},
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
    },
    /// Manage events.
    #[command(subcommand)]
    Event(EventCommand),
    /// Invite someone to an event and print their link.
    Invite {
        #[arg(long)]
        event: i64,
        #[arg(long)]
        name: String,
        /// Guests with the same email share one link across events.
        #[arg(long)]
        email: Option<String>,
    },
    /// Show who's coming to an event, with their links.
    Rsvps {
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
        #[arg(long)]
        when: String,
        #[arg(long, default_value = "")]
        location: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List all events.
    List,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve { listen, admin_listen, db, public_url } => {
            tokio::runtime::Runtime::new()?.block_on(serve(
                listen,
                admin_listen,
                &db,
                &public_url,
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
    let state = AppState::new(db, templates, public_url, admin_token)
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

fn run_admin_command(command: Command, client: AdminClient) -> anyhow::Result<()> {
    match command {
        Command::Serve { .. } => unreachable!("handled in main"),
        Command::Event(EventCommand::Add { title, when, location, description }) => {
            let event: Event = client.post(
                "/events",
                &NewEvent { title, starts_at: when, location, description },
            )?;
            println!("Created event {}: {} ({})", event.id, event.title, event.when);
        }
        Command::Event(EventCommand::List) => {
            let events: Vec<Event> = client.get("/events")?;
            if events.is_empty() {
                println!("No events yet. Create one with `party-time event add`.");
            }
            for e in events {
                println!("{:>4}  {}  {}  {}", e.id, e.starts_at, e.title, e.location);
            }
        }
        Command::Invite { event, name, email } => {
            let g: GuestLink = client.post("/invites", &NewInvite { event_id: event, name, email })?;
            println!("Invited {} (guest {}). Send them this link:", g.name, g.guest_id);
            println!("{}", g.link);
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
                if !r.note.is_empty() {
                    println!("      note: {}", r.note);
                }
                println!("      link: {}", r.guest.link);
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
