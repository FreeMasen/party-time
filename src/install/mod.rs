//! `party-time init`: installs party-time as a systemd service.
//!
//! It asks its questions as the user who ran it (with a dialoguer form, or
//! taking every default with `--defaults`), shows a summary, then runs
//! itself again through `sudo` with the answers (`init --apply PLAN`) to do
//! the work. `--root DIR` stages everything under DIR instead, without
//! sudo, users, systemctl, proxies or certbot.
//!
//! Reruns are upgrades: the answers are saved as `install.json` in the
//! config directory and become the next run's defaults.

use std::{
    fs,
    io::{self, IsTerminal},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};
use dialoguer::{Confirm, Input, Select, theme::ColorfulTheme};
use serde::{Deserialize, Serialize};

mod files;
mod proxy;

use party::email::{Security, Transport};
pub use proxy::{Proxy, Tls};

const DEFAULT_CONFIG_DIR: &str = "/etc/party-time";
const ANSWERS_FILE: &str = "install.json";

/// Everything the installer asks, saved for the next run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Answers {
    pub public_url: String,
    pub proxy: Proxy,
    pub tls: Tls,
    pub timezone: Option<String>,
    pub rsvp_grace: String,
    pub listen: String,
    pub admin_port: u16,
    pub prefix: PathBuf,
    pub app_dir: PathBuf,
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub service_user: String,
    /// Outgoing email; off unless the admin turns it on (installs from
    /// before email existed read as off).
    #[serde(default)]
    pub email: EmailAnswers,
    /// Guests may ask to host parties from their page (PARTY_HOST_REQUESTS).
    /// Off unless the admin turns it on.
    #[serde(default)]
    pub host_requests: bool,
    /// Days unused after which a guest's link stops working
    /// (PARTY_LINK_DAYS); 0 for never. Only asked, and only used, with outgoing email on. Installs
    /// from before this keep permanent links until the admin says otherwise.
    #[serde(default)]
    pub link_days: u32,
    /// Guests can add passkeys and sign in with them (PARTY_PASSKEYS).
    #[serde(default = "yes")]
    pub passkeys: bool,
    /// Guests can turn on notifications in their browsers (PARTY_PUSH).
    #[serde(default = "yes")]
    pub push: bool,
}

fn yes() -> bool {
    true
}

/// Outgoing email settings. The SMTP password isn't here: it lives in
/// `smtp.password` in the config directory.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct EmailAnswers {
    pub transport: Transport,
    pub from: Option<String>,
    pub reply_to: Option<String>,
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    pub smtp_security: Security,
    pub smtp_username: Option<String>,
    /// For the file transport; defaults to `outbox` in the data directory.
    pub dir: Option<PathBuf>,
}

impl EmailAnswers {
    fn describe(&self) -> String {
        match self.transport {
            Transport::Off => "off".into(),
            Transport::File => format!(
                "files in {}",
                self.dir
                    .as_ref()
                    .map_or("the outbox".into(), |d| d.display().to_string())
            ),
            Transport::Smtp => format!(
                "SMTP {}:{} ({}){}, from {}",
                self.smtp_host.as_deref().unwrap_or("?"),
                self.port(),
                self.smtp_security.as_str(),
                self.smtp_username
                    .as_ref()
                    .map(|u| format!(" as {u}"))
                    .unwrap_or_default(),
                self.from.as_deref().unwrap_or("?")
            ),
        }
    }

    fn port(&self) -> u16 {
        self.smtp_port.unwrap_or(self.smtp_security.default_port())
    }
}

impl Answers {
    pub fn host(&self) -> String {
        url_host(&self.public_url).unwrap_or_default()
    }

    /// Where the proxy reaches party-time.
    pub fn upstream(&self) -> String {
        match self.listen.parse::<SocketAddr>() {
            Ok(a) if a.ip().is_unspecified() => format!("127.0.0.1:{}", a.port()),
            _ => self.listen.clone(),
        }
    }

    fn db(&self) -> PathBuf {
        self.data_dir.join("data.duckdb")
    }

    fn smtp_password_file(&self) -> PathBuf {
        self.config_dir.join("smtp.password")
    }

    fn email_dir(&self) -> PathBuf {
        self.email
            .dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("outbox"))
    }

    /// The settings `serve` will read, for sending a test from here.
    fn email_config(&self, root: &files::Target) -> party::email::EmailConfig {
        let e = &self.email;
        party::email::EmailConfig {
            transport: e.transport,
            email_from: e.from.clone(),
            email_reply_to: e.reply_to.clone(),
            smtp_host: e.smtp_host.clone(),
            smtp_port: e.smtp_port,
            smtp_security: e.smtp_security,
            smtp_username: e.smtp_username.clone(),
            smtp_password_file: Some(root.at(&self.smtp_password_file())),
            email_dir: Some(root.at(&self.email_dir())),
        }
    }
}

/// What `init --apply` does: the answers plus this run's one-off choices.
#[derive(Serialize, Deserialize, Debug)]
pub struct Plan {
    pub answers: Answers,
    /// The default host to create, when there's no database yet.
    pub host: Option<NewHost>,
    /// Start the service if it isn't running (a running one is restarted).
    pub start: bool,
    /// Stage under this directory instead of installing.
    pub root: Option<PathBuf>,
    /// The party-time binary to install.
    pub binary: PathBuf,
    /// The directory holding `public/` (templates and stylesheets).
    pub source: PathBuf,
    /// A new SMTP password to save (None keeps the current one).
    #[serde(default)]
    pub smtp_password: Option<String>,
    /// Send a test email here once installed.
    #[serde(default)]
    pub test_email: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct NewHost {
    pub name: String,
    pub email: Option<String>,
}

pub struct Options {
    pub defaults: bool,
    pub answers: Option<PathBuf>,
    pub root: Option<PathBuf>,
}

/// `party-time init` without `--name`/`--guest`.
pub fn run(opts: Options) -> anyhow::Result<()> {
    let staging = opts.root.is_some();
    if !staging && !cfg!(target_os = "linux") {
        bail!(
            "this installs a systemd service, so it needs Linux (use --root DIR for a trial run elsewhere)"
        );
    }
    if !opts.defaults
        && opts.answers.is_none()
        && !(io::stdin().is_terminal() && io::stderr().is_terminal())
    {
        bail!(
            "init asks questions, so it needs a terminal. Use `init --defaults` to rerun with the last answers, \
             or `init --name ...` to only set up a database"
        );
    }
    let config_dir = PathBuf::from(DEFAULT_CONFIG_DIR);
    let (previous, notes) = previous_answers(&config_dir, &files::Target::new(opts.root.clone()));
    for n in &notes {
        say(n);
    }
    let installed = previous.is_some();
    let defaults = previous.clone().unwrap_or_else(fresh_answers);

    let binary = std::env::current_exe().context("finding the party-time binary")?;
    // Rerun from the installed binary, the installed templates are the source.
    let installed_app = previous
        .as_ref()
        .map(|a| files::Target::new(opts.root.clone()).at(&a.app_dir));
    let source = find_source(&binary, installed_app.as_deref())?;

    let plan = if let Some(path) = &opts.answers {
        let (answers, host, start, smtp_password, test_email) = answers_from_file(path, &defaults)?;
        let host = match db_state_checked(&answers.db(), staging) {
            _ if staging => None,
            DbState::Exists => None,
            DbState::Missing if host.is_none() => {
                bail!(
                    "there's no database at {} yet, so {} needs a \"default_host\"",
                    answers.db().display(),
                    path.display()
                )
            }
            DbState::Unknown if host.is_none() && !installed => {
                bail!(
                    "{} needs a \"default_host\" for a first install",
                    path.display()
                )
            }
            _ => host,
        };
        let plan = Plan {
            answers,
            host,
            start,
            root: opts.root,
            binary,
            source,
            smtp_password,
            test_email,
        };
        print_summary(&plan);
        plan
    } else if opts.defaults {
        let db = db_state_checked(&defaults.db(), staging);
        if !staging && !installed && db != DbState::Exists {
            bail!(
                "a first install needs a default host; run `party-time init` in a terminal to answer its questions"
            );
        }
        if !staging && db == DbState::Missing {
            bail!(
                "there's no database at {} yet. Run `party-time init` in a terminal, which asks for the default \
                 host, or create it with: party-admin init --name \"Your Name\" --email you@example.com",
                defaults.db().display()
            );
        }
        Plan {
            answers: defaults,
            host: None,
            start: true,
            root: opts.root,
            binary,
            source,
            smtp_password: None,
            test_email: None,
        }
    } else {
        let theme = ColorfulTheme::default();
        let form = Form {
            theme: &theme,
            staging,
        };
        let password_saved =
            db_state(&files::Target::new(opts.root.clone()).at(&defaults.smtp_password_file()))
                != DbState::Missing;
        let (answers, smtp_password, test_email) =
            form.ask(&defaults, installed, password_saved)?;
        let host = match db_state_checked(&answers.db(), staging) {
            _ if staging => None,
            DbState::Exists => {
                say(&format!(
                    "{} already exists; keeping it and its hosts.",
                    answers.db().display()
                ));
                None
            }
            // sudo couldn't tell either: assume an upgrade, and let the
            // install (as root) ask if there's no database after all.
            DbState::Unknown if installed => None,
            _ => Some(form.default_host()?),
        };
        let start = installed
            || staging
            || Confirm::with_theme(&theme)
                .with_prompt("Start party-time when the install finishes?")
                .default(true)
                .interact()?;
        let plan = Plan {
            answers,
            host,
            start,
            root: opts.root,
            binary,
            source,
            smtp_password,
            test_email,
        };
        eprintln!();
        print_summary(&plan);
        if !Confirm::with_theme(&theme)
            .with_prompt("Install?")
            .default(true)
            .interact()?
        {
            bail!("nothing installed");
        }
        plan
    };

    if staging || is_root() {
        return apply(&plan);
    }
    // Do the work as root, with exactly these answers.
    let plan_file =
        std::env::temp_dir().join(format!("party-time-init-{}.json", party::data::new_token()));
    files::write(
        &plan_file,
        serde_json::to_string_pretty(&plan)?.as_bytes(),
        0o600,
    )?;
    say("Installing with sudo");
    let status = Command::new("sudo")
        .arg("--")
        .arg(&plan.binary)
        .args(["init", "--apply"])
        .arg(&plan_file)
        .status()
        .context("running sudo");
    let _ = fs::remove_file(&plan_file);
    if !status?.success() {
        bail!("the install didn't finish (see above)");
    }
    Ok(())
}

/// `party-time init --apply PLAN`, as root.
pub fn apply_file(path: &Path) -> anyhow::Result<()> {
    let plan: Plan = serde_json::from_slice(
        &fs::read(path).with_context(|| format!("reading {}", path.display()))?,
    )
    .context("reading the install plan")?;
    if plan.root.is_none() && !is_root() {
        bail!("--apply needs root");
    }
    apply(&plan)
}

struct Form<'a> {
    theme: &'a ColorfulTheme,
    staging: bool,
}

impl Form<'_> {
    /// The answers, plus a new SMTP password and a test address if given.
    fn ask(
        &self,
        d: &Answers,
        installed: bool,
        password_saved: bool,
    ) -> anyhow::Result<(Answers, Option<String>, Option<String>)> {
        eprintln!(
            "\n{}\n",
            if installed {
                "Upgrading party-time. Press Enter to keep each current answer."
            } else {
                "Installing party-time. Press Enter to take each default."
            }
        );
        let (proxy, tls) = self.proxy_and_tls(d)?;

        let url_default = if url_host(&d.public_url).is_some()
            && (d.public_url.starts_with("https://") || !tls.https())
        {
            d.public_url.clone()
        } else {
            default_url(proxy, &tls)
        };
        let needs_https = tls.https();
        let public_url: String = Input::with_theme(self.theme)
            .with_prompt("Address guests use (invite links are built from it)")
            .default(url_default)
            .validate_with(move |s: &String| check_url(s, needs_https))
            .interact_text()?;
        let public_url = public_url.trim().trim_end_matches('/').to_string();
        if proxy == Proxy::None && public_url.starts_with("https://") {
            say(
                "Guests will use https:// but party-time doesn't do TLS itself; something in front of it has to.",
            );
        }

        let timezone: String = Input::with_theme(self.theme)
            .with_prompt("Time zone for event times")
            .default(
                d.timezone
                    .clone()
                    .or_else(system_timezone)
                    .unwrap_or_else(|| "UTC".into()),
            )
            .validate_with(|s: &String| {
                jiff::tz::TimeZone::get(s.trim())
                    .map(|_| ())
                    .map_err(|_| "not an IANA time zone like America/Chicago")
            })
            .interact_text()?;

        let rsvp_grace: String = Input::with_theme(self.theme)
            .with_prompt("How long after a party RSVPs stay open")
            .default(d.rsvp_grace.clone())
            .validate_with(|s: &String| crate::parse_grace(s).map(|_| ()))
            .interact_text()?;

        let host_requests = Confirm::with_theme(self.theme)
            .with_prompt("Let guests ask you, from the site, to host their own parties? (You say yes or no with the CLI.)")
            .default(d.host_requests)
            .interact()?;

        let passkeys = Confirm::with_theme(self.theme)
            .with_prompt(if public_url.starts_with("https://") {
                "Let guests add passkeys, to sign in with Face ID, a fingerprint or their device PIN?"
            } else {
                "Let guests add passkeys? (Browsers only offer them over HTTPS, which this address isn't.)"
            })
            .default(d.passkeys && public_url.starts_with("https://"))
            .interact()?;

        let push = Confirm::with_theme(self.theme)
            .with_prompt(if public_url.starts_with("https://") {
                "Let guests turn on notifications in their browsers (announcements, replies, changes...)?"
            } else {
                "Let guests turn on browser notifications? (Browsers only allow them over HTTPS, which this address isn't.)"
            })
            .default(d.push && public_url.starts_with("https://"))
            .interact()?;

        // A proxy reaches party-time on loopback; without one guests do.
        let listen_default = match (d.listen.parse::<SocketAddr>(), proxy) {
            (Ok(a), Proxy::None) if a.ip().is_loopback() => format!("0.0.0.0:{}", a.port()),
            (Ok(a), p) if p != Proxy::None && a.ip().is_unspecified() => {
                format!("127.0.0.1:{}", a.port())
            }
            (Ok(_), _) => d.listen.clone(),
            (Err(_), Proxy::None) => "0.0.0.0:6565".into(),
            (Err(_), _) => "127.0.0.1:6565".into(),
        };
        let listen: String = Input::with_theme(self.theme)
            .with_prompt("Address party-time listens on")
            .default(listen_default)
            .validate_with(|s: &String| {
                s.trim()
                    .parse::<SocketAddr>()
                    .map(|_| ())
                    .map_err(|_| "an address like 127.0.0.1:6565")
            })
            .interact_text()?;

        let mut a = Answers {
            public_url,
            proxy,
            tls,
            timezone: Some(timezone.trim().to_string()),
            rsvp_grace: rsvp_grace.trim().to_string(),
            host_requests,
            passkeys,
            push,
            listen: listen.trim().to_string(),
            ..d.clone()
        };
        let host = a.host();
        let (email, smtp_password, test_email) = self.email(&d.email, &host, password_saved)?;
        a.email = email;
        if a.email.transport != Transport::Off {
            let days: String = Input::with_theme(self.theme)
                .with_prompt(
                    "Days unused before a guest's personal link stops working (then they sign in by email; 0 = never)",
                )
                .default(d.link_days.to_string())
                .validate_with(|s: &String| s.trim().parse::<u32>().map(|_| ()).map_err(|_| "a whole number of days, or 0"))
                .interact_text()?;
            a.link_days = days.trim().parse().unwrap_or(0);
        }
        if Confirm::with_theme(self.theme)
            .with_prompt("Change the install locations, service user or admin port?")
            .default(false)
            .interact()?
        {
            a.prefix = self.path("Binaries go in <this>/bin", &d.prefix)?;
            a.app_dir = self.path("Templates and stylesheets", &d.app_dir)?;
            a.data_dir = self.path("Database and admin token", &d.data_dir)?;
            a.config_dir = self.path("Settings (party-time.env)", &d.config_dir)?;
            a.service_user = Input::with_theme(self.theme)
                .with_prompt("System user the service runs as")
                .default(d.service_user.clone())
                .validate_with(|s: &String| check_user(s))
                .interact_text()?;
            a.admin_port = Input::with_theme(self.theme)
                .with_prompt("Admin API port (loopback only)")
                .default(d.admin_port)
                .interact_text()?;
        }
        Ok((a, smtp_password, test_email))
    }

    /// Outgoing email. Off by default; rerunning init turns it on later.
    fn email(
        &self,
        d: &EmailAnswers,
        host: &str,
        password_saved: bool,
    ) -> anyhow::Result<(EmailAnswers, Option<String>, Option<String>)> {
        let local = d.transport == Transport::Smtp
            && d.smtp_host.as_deref() == Some("localhost")
            && d.smtp_username.is_none();
        let mut items = vec![
            "Off: guests use their link, feed and calendar (rerun init to turn it on later)",
            "My mail provider's SMTP server",
            "A mail server on this machine (localhost:25)",
        ];
        if d.transport == Transport::File {
            items.push("Files in a directory (for testing)");
        }
        let default = match d.transport {
            Transport::Off => 0,
            Transport::Smtp if local => 2,
            Transport::Smtp => 1,
            Transport::File => 3,
        };
        let choice = Select::with_theme(self.theme)
            .with_prompt("Outgoing email (lets guests confirm a new email address)")
            .items(&items)
            .default(default)
            .interact()?;
        let mut e = d.clone();
        let mut password = None;
        match choice {
            0 => {
                return Ok((
                    EmailAnswers {
                        transport: Transport::Off,
                        ..d.clone()
                    },
                    None,
                    None,
                ));
            }
            1 => {
                e.transport = Transport::Smtp;
                let host_default = d
                    .smtp_host
                    .clone()
                    .filter(|h| h != "localhost")
                    .unwrap_or_default();
                let mut input = Input::<String>::with_theme(self.theme)
                    .with_prompt("SMTP server")
                    .validate_with(|s: &String| {
                        if s.trim().is_empty() || s.contains(char::is_whitespace) {
                            Err("a host name like smtp.example.com")
                        } else {
                            Ok(())
                        }
                    });
                if !host_default.is_empty() {
                    input = input.default(host_default);
                }
                e.smtp_host = Some(input.interact_text()?.trim().to_string());
                let securities = [Security::Starttls, Security::Tls, Security::None];
                let i = Select::with_theme(self.theme)
                    .with_prompt("Connection security")
                    .items([
                        "STARTTLS (usually port 587)",
                        "TLS (usually port 465)",
                        "None (only for a server on this machine)",
                    ])
                    .default(
                        securities
                            .iter()
                            .position(|s| *s == d.smtp_security)
                            .unwrap_or(0),
                    )
                    .interact()?;
                e.smtp_security = securities[i];
                let port_default = if e.smtp_security == d.smtp_security {
                    d.port()
                } else {
                    e.smtp_security.default_port()
                };
                let port: u16 = Input::with_theme(self.theme)
                    .with_prompt("Port")
                    .default(port_default)
                    .interact_text()?;
                e.smtp_port = (port != e.smtp_security.default_port()).then_some(port);
                let mut user = Input::<String>::with_theme(self.theme)
                    .with_prompt("Username (optional)")
                    .allow_empty(true);
                if let Some(u) = &d.smtp_username {
                    user = user.default(u.clone());
                }
                e.smtp_username =
                    Some(user.interact_text()?.trim().to_string()).filter(|u| !u.is_empty());
                if e.smtp_username.is_some() {
                    let keep = password_saved && d.smtp_username.is_some();
                    let p = dialoguer::Password::with_theme(self.theme)
                        .with_prompt(if keep {
                            "Password (Enter keeps the saved one)"
                        } else {
                            "Password"
                        })
                        .allow_empty_password(keep)
                        .interact()?;
                    password = Some(p).filter(|p| !p.is_empty());
                }
            }
            2 => {
                e.transport = Transport::Smtp;
                e.smtp_host = Some("localhost".into());
                e.smtp_security = Security::None;
                e.smtp_port = None;
                e.smtp_username = None;
            }
            _ => e.transport = Transport::File,
        }
        let from_default = d
            .from
            .clone()
            .unwrap_or_else(|| format!("Parties <parties@{host}>"));
        let from: String = Input::with_theme(self.theme)
            .with_prompt("Emails come from")
            .default(from_default)
            .validate_with(|s: &String| check_mailbox(s))
            .interact_text()?;
        e.from = Some(from.trim().to_string());
        let mut reply = Input::<String>::with_theme(self.theme)
            .with_prompt("Replies go to (optional)")
            .allow_empty(true)
            .validate_with(|s: &String| {
                if s.trim().is_empty() {
                    Ok(())
                } else {
                    check_mailbox(s)
                }
            });
        if let Some(r) = &d.reply_to {
            reply = reply.default(r.clone());
        }
        e.reply_to = Some(reply.interact_text()?.trim().to_string()).filter(|r| !r.is_empty());
        let test: String = Input::with_theme(self.theme)
            .with_prompt("Send a test email to (optional)")
            .allow_empty(true)
            .validate_with(|s: &String| {
                if s.trim().is_empty() {
                    Ok(())
                } else {
                    check_mailbox(s)
                }
            })
            .interact_text()?;
        let test = Some(test.trim().to_string()).filter(|t| !t.is_empty());
        Ok((e, password, test))
    }

    fn proxy_and_tls(&self, d: &Answers) -> anyhow::Result<(Proxy, Tls)> {
        loop {
            let labels: Vec<String> = Proxy::ALL
                .iter()
                .map(|p| match p.installed() {
                    Some(false) if !self.staging => format!("{} (not installed)", p.label()),
                    _ => p.label().to_string(),
                })
                .collect();
            let i = Select::with_theme(self.theme)
                .with_prompt("Reverse proxy in front of party-time")
                .items(&labels)
                .default(Proxy::ALL.iter().position(|p| *p == d.proxy).unwrap_or(0))
                .interact()?;
            let proxy = Proxy::ALL[i];
            if !self.staging && proxy.installed() == Some(false) {
                say(&format!(
                    "{} isn't installed. Install it (e.g. `sudo apt install {}`) and rerun, or pick another.",
                    proxy.label(),
                    proxy.package()
                ));
                continue;
            }
            if proxy == Proxy::None {
                return Ok((proxy, Tls::None));
            }
            if let Some(tls) = self.tls(proxy, d)? {
                return Ok((proxy, tls));
            }
        }
    }

    /// None means "go back to the proxy question".
    fn tls(&self, proxy: Proxy, d: &Answers) -> anyhow::Result<Option<Tls>> {
        let first = if proxy == Proxy::Caddy {
            "Automatic: Caddy gets and renews certificates itself"
        } else {
            "Let's Encrypt, with certbot"
        };
        let items = [
            first,
            "Certificate files I already have",
            "None: plain HTTP on port 80 (TLS is handled elsewhere)",
        ];
        let default = match (&d.tls, proxy) {
            (Tls::Files { .. }, _) => 1,
            (Tls::None, _) if d.proxy != Proxy::None => 2,
            _ => 0,
        };
        loop {
            let choice = Select::with_theme(self.theme)
                .with_prompt("TLS certificates")
                .items(items)
                .default(default)
                .interact()?;
            match choice {
                0 if proxy == Proxy::Caddy => return Ok(Some(Tls::Auto)),
                0 => {
                    if !self.staging && proxy::find_command("certbot").is_none() {
                        say(
                            "certbot isn't installed. Install it (e.g. `sudo apt install certbot`), or pick another option.",
                        );
                        continue;
                    }
                    let mut email = Input::<String>::with_theme(self.theme)
                        .with_prompt("Email for Let's Encrypt expiry notices (optional)")
                        .allow_empty(true);
                    if let Tls::Certbot { email: Some(e) } = &d.tls {
                        email = email.default(e.clone());
                    }
                    let email: String = email
                        .validate_with(|s: &String| {
                            if s.trim().is_empty() || s.contains('@') {
                                Ok(())
                            } else {
                                Err("not an email address")
                            }
                        })
                        .interact_text()?;
                    if !Confirm::with_theme(self.theme)
                        .with_prompt("Do you agree to the Let's Encrypt Subscriber Agreement (https://letsencrypt.org/repository/)?")
                        .default(true)
                        .interact()?
                    {
                        continue;
                    }
                    let email = Some(email.trim().to_string()).filter(|e| !e.is_empty());
                    return Ok(Some(Tls::Certbot { email }));
                }
                1 => {
                    let (cert_d, key_d) = match &d.tls {
                        Tls::Files { cert, key } => {
                            (cert.display().to_string(), key.display().to_string())
                        }
                        _ => (String::new(), String::new()),
                    };
                    let cert = self.existing_file("Certificate (full chain, PEM)", cert_d)?;
                    let key = self.existing_file("Private key (PEM)", key_d)?;
                    match proxy {
                        Proxy::Haproxy => say(
                            "HAProxy needs these in one file, so init combines them. Rerun init after you replace them.",
                        ),
                        Proxy::Caddy => say(
                            "Caddy can't read root's files, so init gives it copies. Rerun init after you replace them.",
                        ),
                        _ => {}
                    }
                    return Ok(Some(Tls::Files { cert, key }));
                }
                _ => return Ok(Some(Tls::None)),
            }
        }
    }

    fn existing_file(&self, prompt: &str, default: String) -> anyhow::Result<PathBuf> {
        let staging = self.staging;
        let mut input = Input::<String>::with_theme(self.theme)
            .with_prompt(prompt)
            .validate_with(move |s: &String| {
                let p = Path::new(s.trim());
                if !p.is_absolute() {
                    return Err("needs an absolute path".to_string());
                }
                match fs::metadata(p) {
                    Ok(m) if m.is_file() => Ok(()),
                    Ok(_) => Err("not a file".into()),
                    // Fine: root will read it (e.g. under /etc/letsencrypt).
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
                    Err(_) if staging => Ok(()),
                    Err(e) => Err(e.to_string()),
                }
            });
        if !default.is_empty() {
            input = input.default(default);
        }
        Ok(PathBuf::from(input.interact_text()?.trim()))
    }

    fn path(&self, prompt: &str, default: &Path) -> anyhow::Result<PathBuf> {
        let s: String = Input::with_theme(self.theme)
            .with_prompt(prompt)
            .default(default.display().to_string())
            .validate_with(|s: &String| {
                if Path::new(s.trim()).is_absolute() {
                    Ok(())
                } else {
                    Err("needs an absolute path")
                }
            })
            .interact_text()?;
        Ok(PathBuf::from(s.trim()))
    }

    fn default_host(&self) -> anyhow::Result<NewHost> {
        eprintln!("\nThe default host owns parties created from the command line.");
        let name: String = Input::with_theme(self.theme)
            .with_prompt("Default host's name")
            .validate_with(|s: &String| {
                if s.trim().is_empty() {
                    Err("can't be empty")
                } else {
                    Ok(())
                }
            })
            .interact_text()?;
        let email: String = Input::with_theme(self.theme)
            .with_prompt("Their email (optional)")
            .allow_empty(true)
            .validate_with(|s: &String| {
                if s.trim().is_empty() || s.contains('@') {
                    Ok(())
                } else {
                    Err("not an email address")
                }
            })
            .interact_text()?;
        Ok(NewHost {
            name: name.trim().into(),
            email: Some(email.trim().to_lowercase()).filter(|e| !e.is_empty()),
        })
    }
}

/// `--answers FILE`: the file's keys laid over the defaults, then checked
/// the way the form checks them.
#[allow(clippy::type_complexity)]
fn answers_from_file(
    path: &Path,
    defaults: &Answers,
) -> anyhow::Result<(
    Answers,
    Option<NewHost>,
    bool,
    Option<String>,
    Option<String>,
)> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let serde_json::Value::Object(mut given) =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
    else {
        bail!("{} should hold a JSON object", path.display());
    };
    let host: Option<NewHost> = match given.remove("default_host") {
        Some(v) => Some(
            serde_json::from_value(v)
                .context("default_host needs a \"name\" (and optionally \"email\")")?,
        ),
        None => None,
    };
    let smtp_password = match given.remove("smtp_password") {
        Some(v) => Some(
            v.as_str()
                .context("smtp_password should be a string")?
                .to_string(),
        ),
        None => None,
    };
    let test_email = match given.remove("test_email") {
        Some(v) => Some(
            v.as_str()
                .context("test_email should be a string")?
                .to_string(),
        ),
        None => None,
    };
    let start = match given.remove("start") {
        Some(v) => v.as_bool().context("start should be true or false")?,
        None => true,
    };
    let listen_given = given.contains_key("listen");
    let serde_json::Value::Object(mut merged) = serde_json::to_value(defaults)? else {
        unreachable!()
    };
    merged.extend(given);
    let mut a: Answers = serde_json::from_value(serde_json::Value::Object(merged))
        .with_context(|| format!("reading the answers in {}", path.display()))?;
    a.public_url = a.public_url.trim().trim_end_matches('/').to_string();
    // A proxy reaches party-time on loopback; without one, guests do.
    if !listen_given {
        a.listen = if a.proxy == Proxy::None {
            "0.0.0.0:6565"
        } else {
            "127.0.0.1:6565"
        }
        .into();
    }
    check_url(&a.public_url, a.tls.https()).map_err(|e| anyhow::anyhow!("public_url {}", e))?;
    if a.proxy == Proxy::None && a.tls != Tls::None {
        bail!("tls needs a proxy");
    }
    if a.tls == Tls::Auto && a.proxy != Proxy::Caddy {
        bail!("tls mode \"auto\" is only for Caddy");
    }
    if matches!(a.tls, Tls::Certbot { .. }) && a.proxy == Proxy::Caddy {
        bail!("Caddy gets its own certificates; use tls mode \"auto\"");
    }
    crate::parse_grace(&a.rsvp_grace).map_err(|e| anyhow::anyhow!("rsvp_grace: {e}"))?;
    a.listen
        .parse::<SocketAddr>()
        .map_err(|_| anyhow::anyhow!("listen should be an address like 127.0.0.1:6565"))?;
    if let Some(tz) = &a.timezone {
        jiff::tz::TimeZone::get(tz).with_context(|| format!("unknown time zone {tz:?}"))?;
    }
    check_user(&a.service_user).map_err(|e| anyhow::anyhow!("service_user: {e}"))?;
    if a.email.transport != Transport::Off {
        check_mailbox(a.email.from.as_deref().unwrap_or(""))
            .map_err(|e| anyhow::anyhow!("email.from: {e}"))?;
    }
    Ok((a, host, start, smtp_password, test_email))
}

fn print_summary(plan: &Plan) {
    let a = &plan.answers;
    let mut rows: Vec<(&str, String)> = vec![
        ("Guests use", a.public_url.clone()),
        ("Reverse proxy", a.proxy.label().to_string()),
    ];
    if a.proxy != Proxy::None {
        rows.push(("TLS", a.tls.describe()));
    }
    rows.extend([
        ("party-time listens on", a.listen.clone()),
        ("Time zone", a.timezone.clone().unwrap_or_default()),
        ("RSVPs stay open", format!("{} after a party", a.rsvp_grace)),
        (
            "Guests can ask to host",
            if a.host_requests { "yes" } else { "no" }.to_string(),
        ),
        (
            "Passkeys",
            if a.passkeys { "on" } else { "off" }.to_string(),
        ),
        (
            "Browser notifications",
            if a.push { "on" } else { "off" }.to_string(),
        ),
        (
            "Personal links work",
            match (a.email.transport, a.link_days) {
                (Transport::Off, _) | (_, 0) => "forever".to_string(),
                (_, 1) => "until unused for 1 day".to_string(),
                (_, n) => format!("until unused for {n} days"),
            },
        ),
        ("Binaries", a.prefix.join("bin").display().to_string()),
        ("Templates", a.app_dir.join("public").display().to_string()),
        ("Database", a.db().display().to_string()),
        (
            "Settings",
            a.config_dir.join("party-time.env").display().to_string(),
        ),
        ("Service user", a.service_user.clone()),
        ("Outgoing email", a.email.describe()),
    ]);
    if let Some(h) = &plan.host {
        let who = match &h.email {
            Some(e) => format!("{} <{e}>", h.name),
            None => h.name.clone(),
        };
        rows.push(("Default host", who));
    }
    if let Some(r) = &plan.root {
        rows.push(("Staged under", r.display().to_string()));
    }
    let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, v) in rows {
        eprintln!("  {k:width$}  {v}");
    }
    eprintln!();
}

// ---- applying the plan ------------------------------------------------------

fn apply(plan: &Plan) -> anyhow::Result<()> {
    let a = &plan.answers;
    let fs = files::Target::new(plan.root.clone());
    let live = plan.root.is_none();
    preflight(plan)?;

    if live && !user_exists(&a.service_user) {
        say(&format!("Creating system user {}", a.service_user));
        sh(
            "useradd",
            &[
                "--system",
                "--home-dir",
                &a.data_dir.display().to_string(),
                "--no-create-home",
                "--shell",
                "/usr/sbin/nologin",
                &a.service_user,
            ],
        )?;
    }
    let owner = if live {
        Some(files::Owner::lookup(&a.service_user)?)
    } else {
        None
    };

    let bin = a.prefix.join("bin");
    say(&format!("Installing party-time into {}", fs.show(&bin)));
    fs.mkdir(&bin, 0o755)?;
    fs.install_binary(&plan.binary, &bin.join("party-time"))?;
    fs.write(
        &bin.join("party-admin"),
        files::render("party-admin", &files::context(a))?.as_bytes(),
        0o755,
    )?;
    // Older versions shipped DuckDB as a separate library; it's built in now.
    for old in [
        a.prefix.join("lib/libduckdb.so"),
        PathBuf::from("/etc/ld.so.conf.d/party-time.conf"),
    ] {
        if fs.remove_if_exists(&old)? {
            say(&format!(
                "Removed the old {} (DuckDB is built in now)",
                fs.show(&old)
            ));
            if live {
                let _ = sh("ldconfig", &[]);
            }
        }
    }

    say(&format!(
        "Installing templates and stylesheets into {}",
        fs.show(&a.app_dir)
    ));
    fs.mkdir(&a.app_dir, 0o755)?;
    fs.replace_dir(&plan.source.join("public"), &a.app_dir.join("public"))?;

    fs.mkdir(&a.data_dir, 0o750)?;
    if let Some(o) = &owner {
        o.chown(&a.data_dir)?;
    }

    fs.mkdir(&a.config_dir, 0o755)?;
    // The SMTP password: root's, readable by the service's group.
    let password_file = a.smtp_password_file();
    let smtp_auth = a.email.transport == Transport::Smtp && a.email.smtp_username.is_some();
    match (&plan.smtp_password, smtp_auth) {
        (Some(p), true) => {
            say(&format!(
                "Saving the SMTP password to {}",
                fs.show(&password_file)
            ));
            fs.write(&password_file, format!("{p}\n").as_bytes(), 0o640)?;
            if let Some(o) = &owner {
                o.chgrp(&password_file)?;
            }
        }
        (_, false) => {
            if fs.remove_if_exists(&password_file)? {
                say("Removed the saved SMTP password (no longer used)");
            }
        }
        (None, true) => {}
    }
    if a.email.transport == Transport::File {
        fs.mkdir(&a.email_dir(), 0o750)?;
        if let Some(o) = &owner {
            o.chown(&a.email_dir())?;
        }
    }
    let env_path = a.config_dir.join("party-time.env");
    say(&format!("Writing settings to {}", fs.show(&env_path)));
    let base = match fs.read_to_string(&env_path)? {
        Some(text) => text,
        None => files::render("party-time.env", &files::context(a))?,
    };
    fs.write(
        &env_path,
        files::set_env(&base, &env_settings(a)).as_bytes(),
        0o640,
    )?;
    if let Some(o) = &owner {
        o.chgrp(&env_path)?;
    }

    let unit = PathBuf::from("/etc/systemd/system/party-time.service");
    say("Installing the systemd unit");
    fs.mkdir(unit.parent().unwrap(), 0o755)?;
    fs.write(
        &unit,
        files::render("party-time.service", &files::context(a))?.as_bytes(),
        0o644,
    )?;
    if live {
        sh("systemctl", &["daemon-reload"])?;
    }

    let db = a.db();
    match (&plan.host, live) {
        (_, false) => {}
        (Some(h), true) if !db.exists() => {
            say("Setting up the database");
            crate::init(
                &db,
                &a.public_url,
                party::data::HostSpec::New {
                    name: h.name.clone(),
                    email: h.email.clone(),
                },
            )?;
            if let Some(o) = &owner {
                o.chown_tree(&a.data_dir, 0o600)?;
            }
        }
        (Some(_), true) => say(&format!(
            "{} already exists; kept it as it is",
            db.display()
        )),
        (None, true) if !db.exists() && io::stdin().is_terminal() && io::stderr().is_terminal() => {
            say(&format!("There's no database at {} yet", db.display()));
            let theme = ColorfulTheme::default();
            let h = Form {
                theme: &theme,
                staging: false,
            }
            .default_host()?;
            say("Setting up the database");
            crate::init(
                &db,
                &a.public_url,
                party::data::HostSpec::New {
                    name: h.name,
                    email: h.email,
                },
            )?;
            if let Some(o) = &owner {
                o.chown_tree(&a.data_dir, 0o600)?;
            }
        }
        (None, true) if !db.exists() => say(
            "There's no database yet. Create it with: party-admin init --name \"Your Name\" --email you@example.com",
        ),
        (None, true) => {}
    }

    if live {
        if systemctl_active("party-time") {
            say("Restarting party-time");
            sh("systemctl", &["restart", "party-time"])?;
        } else if plan.start && db.exists() {
            say("Starting party-time");
            sh("systemctl", &["enable", "--now", "party-time"])?;
        } else {
            say("Start party-time with: sudo systemctl enable --now party-time");
        }
    }

    let proxy_result = proxy::setup(a, &fs);
    if let Err(e) = &proxy_result {
        eprintln!("warning: {} wasn't set up: {e:#}", a.proxy.label());
    }

    if let Some(to) = plan
        .test_email
        .as_deref()
        .filter(|_| live && a.email.transport != Transport::Off)
    {
        send_test_email(a, &fs, to);
    }

    let answers_path = a.config_dir.join(ANSWERS_FILE);
    fs.write(
        &answers_path,
        (serde_json::to_string_pretty(a)? + "\n").as_bytes(),
        0o644,
    )?;

    eprintln!();
    if !live {
        say(&format!(
            "Staged under {}",
            plan.root.as_ref().unwrap().display()
        ));
        return Ok(());
    }
    let ports = match (a.proxy, a.tls.https()) {
        (Proxy::None, _) => a.listen.rsplit(':').next().unwrap_or("6565").to_string(),
        (_, true) => "80 and 443".into(),
        (_, false) => "80".into(),
    };
    say(&format!(
        "Done. Guests reach the site at {}; open port {ports} in the firewall.",
        a.public_url
    ));
    say(
        "Manage it with party-admin, e.g. `party-admin guest list`. Rerun `party-time init` to upgrade or change answers.",
    );
    if proxy_result.is_err() {
        bail!(
            "party-time is installed, but {} isn't set up (see the warning above)",
            a.proxy.label()
        );
    }
    Ok(())
}

/// Sends a test with the settings just installed; a failure is a warning.
fn send_test_email(a: &Answers, fs: &files::Target, to: &str) {
    say(&format!("Sending a test email to {to}"));
    let config = a.email_config(fs);
    let site = a.host();
    let result = tokio::runtime::Runtime::new().map_err(anyhow::Error::from).and_then(|rt| {
        rt.block_on(async {
            let mailer = config.mailer()?.context("outgoing email is off")?;
            let body = format!("This is a test from party-time on {site}. If you're reading it, outgoing email works.\n");
            mailer.send(to, &format!("Test email from {site}"), body).await
        })
    });
    match result {
        Ok(()) => say("Sent. Check that it arrived (and isn't in spam)."),
        Err(e) => eprintln!(
            "warning: the test email failed: {e:#}\n  Fix the settings by rerunning `sudo party-time init`, \
             then try again with `party-admin email test --to {to}`."
        ),
    }
}

/// Checks that need root's view of the system, before changing anything.
fn preflight(plan: &Plan) -> anyhow::Result<()> {
    let a = &plan.answers;
    let e = &a.email;
    if e.transport != Transport::Off {
        check_mailbox(e.from.as_deref().unwrap_or(""))
            .map_err(|m| anyhow::anyhow!("the From address: {m}"))?;
    }
    if e.transport == Transport::Smtp {
        if e.smtp_host.as_deref().is_none_or(|h| h.trim().is_empty()) {
            bail!("outgoing email needs an SMTP server");
        }
        let target = files::Target::new(plan.root.clone());
        if e.smtp_username.is_some()
            && plan.smtp_password.is_none()
            && !target.at(&a.smtp_password_file()).exists()
        {
            bail!(
                "the SMTP username needs a password (there's no saved one in {})",
                a.smtp_password_file().display()
            );
        }
    }
    if !plan.source.join("public/templates").is_dir() {
        bail!(
            "no public/templates next to the binary in {}",
            plan.source.display()
        );
    }
    if plan.root.is_some() {
        return Ok(());
    }
    for cmd in ["systemctl", "useradd"] {
        if proxy::find_command(cmd).is_none() {
            bail!("{cmd} not found; this installs a systemd service");
        }
    }
    if a.proxy.installed() == Some(false) {
        bail!(
            "{} isn't installed (e.g. `sudo apt install {}`)",
            a.proxy.label(),
            a.proxy.package()
        );
    }
    match &a.tls {
        Tls::Certbot { .. } if proxy::find_command("certbot").is_none() => {
            bail!("certbot isn't installed (e.g. `sudo apt install certbot`)")
        }
        Tls::Files { cert, key } => {
            for f in [cert, key] {
                if !f.is_file() {
                    bail!("{} doesn't exist", f.display());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn env_settings(a: &Answers) -> Vec<(&'static str, Option<String>)> {
    vec![
        ("PARTY_PUBLIC_URL", Some(a.public_url.clone())),
        ("PARTY_TZ", a.timezone.clone()),
        ("PARTY_RSVP_GRACE", Some(a.rsvp_grace.clone())),
        (
            "PARTY_HOST_REQUESTS",
            Some(if a.host_requests { "on" } else { "off" }.to_string()),
        ),
        (
            "PARTY_PASSKEYS",
            Some(if a.passkeys { "on" } else { "off" }.to_string()),
        ),
        (
            "PARTY_PUSH",
            Some(if a.push { "on" } else { "off" }.to_string()),
        ),
        // What applies: links can't expire without email to sign in by.
        (
            "PARTY_LINK_DAYS",
            Some(
                if a.email.transport == Transport::Off {
                    0
                } else {
                    a.link_days
                }
                .to_string(),
            ),
        ),
        ("PARTY_LISTEN", Some(a.listen.clone())),
        (
            "PARTY_ADMIN_LISTEN",
            Some(format!("127.0.0.1:{}", a.admin_port)),
        ),
        (
            "PARTY_ADMIN_URL",
            Some(format!("http://127.0.0.1:{}", a.admin_port)),
        ),
        ("PARTY_DB", Some(a.db().display().to_string())),
        (
            "PARTY_ADMIN_TOKEN_FILE",
            Some(a.data_dir.join("admin.token").display().to_string()),
        ),
    ]
    .into_iter()
    .chain(email_settings(a))
    .collect()
}

/// The PARTY_EMAIL* and PARTY_SMTP_* lines; ones that don't apply are
/// commented out.
fn email_settings(a: &Answers) -> Vec<(&'static str, Option<String>)> {
    let e = &a.email;
    let on = e.transport != Transport::Off;
    let smtp = e.transport == Transport::Smtp;
    vec![
        ("PARTY_EMAIL", Some(e.transport.as_str().to_string())),
        (
            "PARTY_EMAIL_FROM",
            e.from.as_deref().filter(|_| on).map(env_quote),
        ),
        (
            "PARTY_EMAIL_REPLY_TO",
            e.reply_to.as_deref().filter(|_| on).map(env_quote),
        ),
        ("PARTY_SMTP_HOST", e.smtp_host.clone().filter(|_| smtp)),
        ("PARTY_SMTP_PORT", smtp.then(|| e.port().to_string())),
        (
            "PARTY_SMTP_SECURITY",
            smtp.then(|| e.smtp_security.as_str().to_string()),
        ),
        (
            "PARTY_SMTP_USERNAME",
            e.smtp_username.as_deref().filter(|_| smtp).map(env_quote),
        ),
        (
            "PARTY_SMTP_PASSWORD_FILE",
            (smtp && e.smtp_username.is_some())
                .then(|| a.smtp_password_file().display().to_string()),
        ),
        (
            "PARTY_EMAIL_DIR",
            (e.transport == Transport::File).then(|| a.email_dir().display().to_string()),
        ),
    ]
}

/// Quotes a value for party-time.env, which both systemd and the shell (in
/// party-admin) read: "Parties <parties@example.com>" would otherwise be a
/// shell redirect.
fn env_quote(v: &str) -> String {
    if v.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"@._+-:/".contains(&b))
    {
        v.to_string()
    } else {
        format!(
            "\"{}\"",
            v.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$")
                .replace('`', "\\`")
        )
    }
}

// ---- defaults ---------------------------------------------------------------

fn fresh_answers() -> Answers {
    let proxy = [Proxy::Haproxy, Proxy::Nginx, Proxy::Caddy, Proxy::Apache]
        .into_iter()
        .find(|p| p.installed() == Some(true))
        .unwrap_or(Proxy::None);
    let tls = match proxy {
        Proxy::None => Tls::None,
        Proxy::Caddy => Tls::Auto,
        _ => Tls::Certbot { email: None },
    };
    Answers {
        public_url: default_url(proxy, &tls),
        listen: if proxy == Proxy::None {
            "0.0.0.0:6565"
        } else {
            "127.0.0.1:6565"
        }
        .into(),
        proxy,
        tls,
        timezone: system_timezone(),
        rsvp_grace: "24h".into(),
        admin_port: 6566,
        prefix: "/usr/local".into(),
        app_dir: "/opt/party-time".into(),
        data_dir: "/var/lib/party-time".into(),
        config_dir: DEFAULT_CONFIG_DIR.into(),
        service_user: "party".into(),
        email: EmailAnswers::default(),
        host_requests: false,
        passkeys: true,
        push: true,
        // Only asked once email is on; a new install suggests 90 days unused.
        link_days: 90,
    }
}

/// The last run's answers, or what an install from before `init` (the old
/// build_and_install.sh) left in party-time.env.
fn previous_answers(config_dir: &Path, target: &files::Target) -> (Option<Answers>, Vec<String>) {
    let mut notes = Vec::new();
    let answers_path = target.at(&config_dir.join(ANSWERS_FILE));
    match fs::read(&answers_path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(a) => return (Some(a), notes),
            Err(e) => notes.push(format!("Ignoring {}: {e}", answers_path.display())),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => notes.push(format!("Can't read {}: {e}", answers_path.display())),
    }
    let env_path = target.at(&config_dir.join("party-time.env"));
    let text = match fs::read_to_string(&env_path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (None, notes),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            notes.push(format!(
                "There's an existing install, but {} is only readable by root; run `sudo party-time init` to start from its settings.",
                env_path.display()
            ));
            return (None, notes);
        }
        Err(e) => {
            notes.push(format!("Can't read {}: {e}", env_path.display()));
            return (None, notes);
        }
    };
    let env = files::parse_env(&text);
    let mut a = fresh_answers();
    if let Some(v) = env
        .get("PARTY_PUBLIC_URL")
        .filter(|v| url_host(v).is_some())
    {
        a.public_url = v.clone();
    }
    a.timezone = env.get("PARTY_TZ").cloned().or(a.timezone);
    if let Some(v) = env.get("PARTY_RSVP_GRACE") {
        a.rsvp_grace = v.clone();
    }
    // Before PARTY_LINK_DAYS existed, links were permanent: keep them so.
    a.link_days = env
        .get("PARTY_LINK_DAYS")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    if let Some(v) = env.get("PARTY_HOST_REQUESTS") {
        a.host_requests = matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "yes" | "true" | "1"
        );
    }
    // Before PARTY_PASSKEYS existed the server didn't have them; they're on
    // by default now, where browsers allow them.
    a.passkeys = match env.get("PARTY_PASSKEYS") {
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "yes" | "true" | "1"
        ),
        None => a.public_url.starts_with("https://"),
    };
    // New in rc6: on where browsers allow it, unless turned off.
    a.push = match env.get("PARTY_PUSH") {
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "yes" | "true" | "1"
        ),
        None => a.public_url.starts_with("https://"),
    };
    if let Some(v) = env.get("PARTY_LISTEN") {
        a.listen = v.clone();
    }
    if let Some(port) = env
        .get("PARTY_ADMIN_LISTEN")
        .and_then(|v| v.parse::<SocketAddr>().ok())
        .map(|s| s.port())
    {
        a.admin_port = port;
    }
    if let Some(dir) = env
        .get("PARTY_DB")
        .and_then(|v| Path::new(v).parent().map(Path::to_path_buf))
    {
        a.data_dir = dir;
    }
    a.config_dir = config_dir.to_path_buf();
    notes.push(format!(
        "Starting from the settings in {}.",
        env_path.display()
    ));
    (Some(a), notes)
}

fn default_url(proxy: Proxy, tls: &Tls) -> String {
    let host = system_hostname().unwrap_or_else(|| "party.example.com".into());
    match (proxy, tls.https()) {
        (Proxy::None, _) => format!("http://{host}:6565"),
        (_, true) => format!("https://{host}"),
        (_, false) => format!("http://{host}"),
    }
}

fn system_hostname() -> Option<String> {
    let out = Command::new("hostname")
        .arg("-f")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let name = String::from_utf8(out.stdout)
        .ok()?
        .trim()
        .to_ascii_lowercase();
    valid_host(&name).then_some(name)
}

fn system_timezone() -> Option<String> {
    jiff::tz::TimeZone::system().iana_name().map(String::from)
}

// ---- small helpers ----------------------------------------------------------

/// The host name in an http(s) URL, lowercased.
pub fn url_host(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.split(':').next()?.to_ascii_lowercase();
    valid_host(&host).then_some(host)
}

fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && !h.starts_with(['.', '-'])
        && !h.ends_with(['.', '-'])
}

fn check_url(s: &str, needs_https: bool) -> Result<(), String> {
    let s = s.trim();
    if url_host(s).is_none() {
        return Err("needs to look like https://party.example.com".into());
    }
    if needs_https && !s.starts_with("https://") {
        return Err("must start with https:// when the proxy handles TLS".into());
    }
    Ok(())
}

fn check_mailbox(s: &str) -> Result<(), &'static str> {
    s.trim()
        .parse::<lettre::message::Mailbox>()
        .map(|_| ())
        .map_err(|_| "an address like you@example.com or \"Name <you@example.com>\"")
}

fn check_user(s: &str) -> Result<(), &'static str> {
    let ok = s.len() <= 32
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err("lowercase letters, digits, _ and -, starting with a letter")
    }
}

#[derive(PartialEq, Eq, Debug)]
enum DbState {
    Exists,
    Missing,
    /// The directory isn't readable by this user.
    Unknown,
}

/// Whether a file exists, as far as this user can tell (the database, or
/// the saved SMTP password, both of which only root can see into).
fn db_state(db: &Path) -> DbState {
    match fs::metadata(db) {
        Ok(_) => DbState::Exists,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => DbState::Unknown,
        Err(_) => DbState::Missing,
    }
}

/// The directory with `public/`: next to the binary in a release archive,
/// the checkout root for target/{debug,release}/party-time, or else the
/// installed copy (rerunning init from the installed binary).
fn find_source(binary: &Path, installed: Option<&Path>) -> anyhow::Result<PathBuf> {
    let binary = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    for dir in binary.ancestors().skip(1).take(3).chain(installed) {
        if dir.join("public/templates").is_dir() {
            return Ok(dir.to_path_buf());
        }
    }
    bail!(
        "couldn't find public/templates near {}; run the party-time from an unpacked release (or a build in the checkout)",
        binary.display()
    )
}

/// `db_state`, but when this user can't see into the data directory (it
/// belongs to the service user), asks `sudo test` instead of guessing.
/// Guessing "it's an upgrade, so it's there" skipped the default host
/// question on a machine with an earlier install but no database.
fn db_state_checked(db: &Path, staging: bool) -> DbState {
    match db_state(db) {
        DbState::Unknown if !staging && !is_root() => {
            say(&format!("Checking for {} with sudo", db.display()));
            match Command::new("sudo")
                .arg("--")
                .args(["test", "-e"])
                .arg(db)
                .status()
            {
                Ok(s) if s.success() => DbState::Exists,
                Ok(s) if s.code() == Some(1) => DbState::Missing,
                _ => DbState::Unknown,
            }
        }
        state => state,
    }
}

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| o.stdout.trim_ascii() == b"0")
}

fn user_exists(name: &str) -> bool {
    Command::new("id")
        .arg("-u")
        .arg(name)
        .output()
        .is_ok_and(|o| o.status.success())
}

pub(crate) fn systemctl_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) fn say(msg: &str) {
    eprintln!("==> {msg}");
}

/// Runs a command with its output shown, failing if it fails.
pub(crate) fn sh(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("running {cmd}"))?;
    if !status.success() {
        bail!("`{cmd} {}` failed ({status})", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_from_urls() {
        assert_eq!(
            url_host("https://example.com/").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            url_host("http://party.example.com:6565/x?y").as_deref(),
            Some("party.example.com")
        );
        assert_eq!(url_host("ftp://party.example.com"), None);
        assert_eq!(url_host("https://"), None);
        assert_eq!(url_host("https://bad_host"), None);
        assert!(check_url("http://party.example.com", true).is_err());
        assert!(check_url("https://party.example.com", true).is_ok());
    }

    #[test]
    fn upstream_uses_loopback_for_wildcard_listens() {
        let mut a = fresh_answers();
        a.listen = "0.0.0.0:7000".into();
        assert_eq!(a.upstream(), "127.0.0.1:7000");
        a.listen = "127.0.0.1:6565".into();
        assert_eq!(a.upstream(), "127.0.0.1:6565");
    }

    #[test]
    fn env_values_are_quoted_for_the_shell() {
        assert_eq!(env_quote("parties@example.com"), "parties@example.com");
        assert_eq!(
            env_quote("Parties <parties@example.com>"),
            "\"Parties <parties@example.com>\""
        );
        assert_eq!(env_quote("Pat \"P\" $HOME"), "\"Pat \\\"P\\\" \\$HOME\"");
    }

    #[test]
    fn email_settings_comment_out_what_doesnt_apply() {
        let mut a = fresh_answers();
        let get = |a: &Answers, k: &str| {
            email_settings(a)
                .into_iter()
                .find(|(key, _)| *key == k)
                .unwrap()
                .1
        };
        assert_eq!(get(&a, "PARTY_EMAIL").as_deref(), Some("off"));
        a.email.from = Some("Parties <p@example.com>".into());
        assert_eq!(
            get(&a, "PARTY_EMAIL_FROM"),
            None,
            "off leaves the rest commented out"
        );
        a.email.transport = Transport::Smtp;
        a.email.smtp_host = Some("smtp.example.com".into());
        a.email.smtp_security = Security::Tls;
        assert_eq!(get(&a, "PARTY_SMTP_PORT").as_deref(), Some("465"));
        assert_eq!(
            get(&a, "PARTY_EMAIL_FROM").as_deref(),
            Some("\"Parties <p@example.com>\"")
        );
        assert_eq!(
            get(&a, "PARTY_SMTP_PASSWORD_FILE"),
            None,
            "no username, no password"
        );
        a.email.smtp_username = Some("p@example.com".into());
        assert_eq!(
            get(&a, "PARTY_SMTP_PASSWORD_FILE").as_deref(),
            Some("/etc/party-time/smtp.password")
        );
        assert_eq!(get(&a, "PARTY_EMAIL_DIR"), None);
    }

    #[test]
    fn old_install_json_without_email_reads_as_off() {
        let mut v = serde_json::to_value(fresh_answers()).unwrap();
        v.as_object_mut().unwrap().remove("email");
        let a: Answers = serde_json::from_value(v).unwrap();
        assert_eq!(a.email.transport, Transport::Off);
    }

    #[test]
    fn answers_round_trip_through_json() {
        let mut a = fresh_answers();
        a.proxy = Proxy::Nginx;
        a.tls = Tls::Files {
            cert: "/c.pem".into(),
            key: "/k.pem".into(),
        };
        let back: Answers = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
    }
}
