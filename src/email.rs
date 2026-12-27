//! Outgoing email, which is optional. With it off, guests get their links
//! from whoever runs the site and follow parties with their feed and
//! calendar, as always. With it on, guests confirm email changes by email,
//! can ask for a sign-in link, and get email about their parties (see
//! `notify.rs`) unless they turn that off.
//!
//! `serve` reads the settings from the environment (PARTY_EMAIL and
//! friends in party-time.env); `party-time init` writes them.

use std::path::PathBuf;

use anyhow::{Context, bail};
use lettre::{
    AsyncFileTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, header::ContentType},
};
// SMTP needs sockets, which the browser-only demo doesn't have.
#[cfg(not(browser))]
use lettre::{
    AsyncSmtpTransport,
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters},
    },
};
use serde::{Deserialize, Serialize};

/// How mail leaves the server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    /// No email.
    #[default]
    Off,
    /// An SMTP server: the mail provider's, or one on this machine.
    Smtp,
    /// Write each message as an .eml file in PARTY_EMAIL_DIR instead of
    /// sending it. For development and tests.
    File,
}

/// How the SMTP connection is secured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    /// Plain connection upgraded with STARTTLS (usually port 587).
    #[default]
    Starttls,
    /// TLS from the start (usually port 465).
    Tls,
    /// No encryption: only for a mail server on this machine.
    None,
}

impl Security {
    pub fn default_port(self) -> u16 {
        match self {
            Security::Starttls => 587,
            Security::Tls => 465,
            Security::None => 25,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Security::Starttls => "starttls",
            Security::Tls => "tls",
            Security::None => "none",
        }
    }
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Off => "off",
            Transport::Smtp => "smtp",
            Transport::File => "file",
        }
    }
}

/// The email settings, as `serve` takes them.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct EmailConfig {
    /// Outgoing email: off, smtp, or file (write .eml files to --email-dir).
    #[arg(long = "email", env = "PARTY_EMAIL", value_enum, default_value_t)]
    pub transport: Transport,
    /// Who emails come from, e.g. "Parties <parties@example.com>".
    #[arg(long, env = "PARTY_EMAIL_FROM")]
    pub email_from: Option<String>,
    /// Where replies go, if not to the From address.
    #[arg(long, env = "PARTY_EMAIL_REPLY_TO")]
    pub email_reply_to: Option<String>,
    #[arg(long, env = "PARTY_SMTP_HOST")]
    pub smtp_host: Option<String>,
    /// Defaults to 587 for starttls, 465 for tls and 25 for none.
    #[arg(long, env = "PARTY_SMTP_PORT")]
    pub smtp_port: Option<u16>,
    #[arg(long, env = "PARTY_SMTP_SECURITY", value_enum, default_value_t)]
    pub smtp_security: Security,
    #[arg(long, env = "PARTY_SMTP_USERNAME")]
    pub smtp_username: Option<String>,
    /// A file holding the SMTP password (kept out of party-time.env).
    #[arg(long, env = "PARTY_SMTP_PASSWORD_FILE")]
    pub smtp_password_file: Option<PathBuf>,
    /// Where the file transport writes messages.
    #[arg(long, env = "PARTY_EMAIL_DIR")]
    pub email_dir: Option<PathBuf>,
}

/// Sends the site's emails.
pub struct Mailer {
    inner: Inner,
    from: Mailbox,
    reply_to: Option<Mailbox>,
    description: String,
}

impl std::fmt::Debug for Mailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mailer")
            .field("via", &self.description)
            .field("from", &self.from.to_string())
            .finish()
    }
}

enum Inner {
    #[cfg(not(browser))]
    Smtp(AsyncSmtpTransport<Tokio1Executor>),
    File(AsyncFileTransport<Tokio1Executor>),
}

impl EmailConfig {
    /// The mailer these settings describe, or None when email is off.
    /// Checks everything it can without sending anything. Call it inside a
    /// Tokio runtime: the SMTP connection pool starts a task.
    pub fn mailer(&self) -> anyhow::Result<Option<Mailer>> {
        let empty = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        if self.transport == Transport::Off {
            return Ok(None);
        }
        let from: Mailbox = empty(&self.email_from)
            .context("PARTY_EMAIL_FROM is needed to send email")?
            .parse()
            .context("PARTY_EMAIL_FROM should look like \"Parties <parties@example.com>\"")?;
        let reply_to: Option<Mailbox> = match empty(&self.email_reply_to) {
            Some(r) => Some(
                r.parse()
                    .context("PARTY_EMAIL_REPLY_TO isn't an email address")?,
            ),
            None => None,
        };
        let (inner, description) = match self.transport {
            Transport::Off => unreachable!(),
            Transport::File => {
                let dir = self
                    .email_dir
                    .clone()
                    .context("PARTY_EMAIL_DIR is needed for PARTY_EMAIL=file")?;
                std::fs::create_dir_all(&dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
                let description = format!("files in {}", dir.display());
                (Inner::File(AsyncFileTransport::new(dir)), description)
            }
            #[cfg(browser)]
            Transport::Smtp => bail!("the browser demo can't send email over SMTP"),
            #[cfg(not(browser))]
            Transport::Smtp => {
                let host = empty(&self.smtp_host)
                    .context("PARTY_SMTP_HOST is needed for PARTY_EMAIL=smtp")?;
                let port = self.smtp_port.unwrap_or(self.smtp_security.default_port());
                let tls = match self.smtp_security {
                    Security::None => Tls::None,
                    Security::Starttls => Tls::Required(TlsParameters::new(host.clone())?),
                    Security::Tls => Tls::Wrapper(TlsParameters::new(host.clone())?),
                };
                let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host)
                    .port(port)
                    .tls(tls);
                let username = empty(&self.smtp_username);
                if let Some(user) = &username {
                    let file = self
                        .smtp_password_file
                        .as_ref()
                        .context("PARTY_SMTP_PASSWORD_FILE is needed with PARTY_SMTP_USERNAME")?;
                    let password = std::fs::read_to_string(file).with_context(|| {
                        format!("reading the SMTP password from {}", file.display())
                    })?;
                    builder = builder.credentials(Credentials::new(
                        user.clone(),
                        password.trim_end_matches(['\r', '\n']).to_string(),
                    ));
                }
                let description = format!(
                    "SMTP {host}:{port} ({}){}",
                    self.smtp_security.as_str(),
                    username.map(|u| format!(" as {u}")).unwrap_or_default()
                );
                (Inner::Smtp(builder.build()), description)
            }
        };
        Ok(Some(Mailer {
            inner,
            from,
            reply_to,
            description,
        }))
    }
}

impl Mailer {
    /// "SMTP smtp.example.com:587 (starttls) as parties@example.com"
    pub fn describe(&self) -> &str {
        &self.description
    }

    pub fn from(&self) -> &Mailbox {
        &self.from
    }

    /// Sends a plain-text email.
    pub async fn send(&self, to: &str, subject: &str, body: String) -> anyhow::Result<()> {
        let to: Mailbox = to
            .parse()
            .with_context(|| format!("{to:?} isn't an email address"))?;
        let mut message = Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(subject);
        if let Some(r) = &self.reply_to {
            message = message.reply_to(r.clone());
        }
        let message = message.header(ContentType::TEXT_PLAIN).body(body)?;
        match &self.inner {
            #[cfg(not(browser))]
            Inner::Smtp(t) => {
                t.send(message).await.context("sending email")?;
            }
            Inner::File(t) => {
                t.send(message).await.context("writing email")?;
            }
        }
        Ok(())
    }

    /// Connects (and logs in) without sending, to check the settings.
    pub async fn check(&self) -> anyhow::Result<()> {
        #[cfg(not(browser))]
        if let Inner::Smtp(t) = &self.inner
            && !t
                .test_connection()
                .await
                .context("connecting to the SMTP server")?
        {
            bail!("the SMTP server didn't accept the connection");
        }
        Ok(())
    }
}

// Tests what the browser demo leaves out.
#[cfg(all(test, not(browser)))]
mod tests {
    use super::*;

    #[test]
    fn off_needs_nothing() {
        assert!(EmailConfig::default().mailer().unwrap().is_none());
    }

    #[tokio::test]
    async fn smtp_needs_a_host_and_from() {
        let mut c = EmailConfig {
            transport: Transport::Smtp,
            ..Default::default()
        };
        assert!(c.mailer().is_err());
        c.email_from = Some("Parties <parties@example.com>".into());
        assert!(
            c.mailer()
                .unwrap_err()
                .to_string()
                .contains("PARTY_SMTP_HOST")
        );
        c.smtp_host = Some("smtp.example.com".into());
        let m = c.mailer().unwrap().unwrap();
        assert_eq!(m.describe(), "SMTP smtp.example.com:587 (starttls)");
        c.smtp_username = Some("parties@example.com".into());
        assert!(
            c.mailer()
                .unwrap_err()
                .to_string()
                .contains("PARTY_SMTP_PASSWORD_FILE")
        );
    }

    #[test]
    fn bad_from_is_caught_up_front() {
        let c = EmailConfig {
            transport: Transport::File,
            email_from: Some("not an address".into()),
            email_dir: Some(std::env::temp_dir()),
            ..Default::default()
        };
        assert!(c.mailer().is_err());
    }
}
