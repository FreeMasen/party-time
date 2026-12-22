//! Reverse proxies (HAProxy, nginx, Caddy, Apache) and their certificates.
//!
//! Each proxy gets one file of its own, checked with the proxy's own config
//! test before it's kept (a failed check puts the old file back). With
//! certbot, every proxy forwards /.well-known/acme-challenge/ to certbot on
//! 127.0.0.1:8888, so first certificates and renewals work the same way
//! everywhere and nothing else has to stop.

use std::{
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use super::{Answers, files, files::Target, say, sh, systemctl_active};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Proxy {
    None,
    Haproxy,
    Nginx,
    Caddy,
    Apache,
}

impl Proxy {
    pub const ALL: [Proxy; 5] = [
        Proxy::None,
        Proxy::Haproxy,
        Proxy::Nginx,
        Proxy::Caddy,
        Proxy::Apache,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Proxy::None => "None: guests connect to party-time directly",
            Proxy::Haproxy => "HAProxy",
            Proxy::Nginx => "nginx",
            Proxy::Caddy => "Caddy",
            Proxy::Apache => "Apache",
        }
    }

    pub fn package(self) -> &'static str {
        match self {
            Proxy::None => "",
            Proxy::Haproxy => "haproxy",
            Proxy::Nginx => "nginx",
            Proxy::Caddy => "caddy",
            Proxy::Apache => "apache2",
        }
    }

    /// Whether its program is on this machine (None for no proxy).
    pub fn installed(self) -> Option<bool> {
        let cmds: &[&str] = match self {
            Proxy::None => return None,
            Proxy::Haproxy => &["haproxy"],
            Proxy::Nginx => &["nginx"],
            Proxy::Caddy => &["caddy"],
            Proxy::Apache => &["apache2ctl", "apachectl"],
        };
        Some(cmds.iter().any(|c| find_command(c).is_some()))
    }

    fn service(self) -> &'static str {
        match self {
            Proxy::None => "",
            Proxy::Haproxy => "haproxy",
            Proxy::Nginx => "nginx",
            Proxy::Caddy => "caddy",
            Proxy::Apache if Path::new("/etc/apache2").is_dir() => "apache2",
            Proxy::Apache => "httpd",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum Tls {
    /// Let's Encrypt, with certbot.
    Certbot { email: Option<String> },
    /// Certificate and key files the user already has.
    Files { cert: PathBuf, key: PathBuf },
    /// Caddy's own automatic HTTPS.
    Auto,
    /// Plain HTTP; TLS is someone else's job.
    None,
}

impl Tls {
    pub fn https(&self) -> bool {
        !matches!(self, Tls::None)
    }

    fn name(&self) -> &'static str {
        match self {
            Tls::Certbot { .. } => "certbot",
            Tls::Files { .. } => "files",
            Tls::Auto => "auto",
            Tls::None => "none",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Tls::Certbot { email: Some(e) } => {
                format!("Let's Encrypt via certbot (notices to {e})")
            }
            Tls::Certbot { email: None } => "Let's Encrypt via certbot".into(),
            Tls::Files { cert, key } => format!("{} and {}", cert.display(), key.display()),
            Tls::Auto => "Caddy's automatic HTTPS".into(),
            Tls::None => "none (plain HTTP on port 80)".into(),
        }
    }
}

/// Looks on PATH and in the sbin directories, which a normal user's PATH
/// may leave out.
pub fn find_command(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/local/sbin", "/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

const ACME_PORT: u16 = 8888;
const HOOK: &str = "/etc/letsencrypt/renewal-hooks/deploy/party-time.sh";

fn live_dir(host: &str) -> PathBuf {
    PathBuf::from(format!("/etc/letsencrypt/live/{host}"))
}

/// Caddy runs as its own user, which usually can't read a private key, so
/// it gets copies it owns.
fn caddy_copies(host: &str) -> (PathBuf, PathBuf) {
    (
        PathBuf::from(format!("/etc/caddy/certs/{host}.crt")),
        PathBuf::from(format!("/etc/caddy/certs/{host}.key")),
    )
}

fn haproxy_pem(host: &str) -> PathBuf {
    PathBuf::from(format!("/etc/haproxy/certs/{host}.pem"))
}

/// Renders the proxy's config. `https` is false while bootstrapping a
/// certbot certificate (port 80 only, answering the challenge).
pub fn render(a: &Answers, https: bool) -> anyhow::Result<String> {
    let host = a.host();
    let (cert, key) = match (&a.tls, a.proxy) {
        (Tls::Files { .. }, Proxy::Caddy) => caddy_copies(&host),
        (Tls::Files { cert, key }, _) => (cert.clone(), key.clone()),
        _ => (
            live_dir(&host).join("fullchain.pem"),
            live_dir(&host).join("privkey.pem"),
        ),
    };
    let ctx = minijinja::context! {
        https => https,
        acme => matches!(a.tls, Tls::Certbot { .. }),
        scheme => if https { "https" } else { "http" },
        tls => a.tls.name(),
        proxy => a.proxy.package(),
        service => a.proxy.service(),
        pem => haproxy_pem(&host).display().to_string(),
        cert => cert.display().to_string(),
        key => key.display().to_string(),
        log_dir => if a.proxy.service() == "httpd" { "/var/log/httpd" } else { "/var/log/apache2" },
        ..files::context(a)
    };
    let template = match a.proxy {
        Proxy::None => bail!("no proxy to configure"),
        Proxy::Haproxy => "haproxy.cfg",
        Proxy::Nginx => "nginx.conf",
        Proxy::Caddy => "Caddyfile",
        Proxy::Apache => "apache.conf",
    };
    files::render(template, &ctx)
}

pub fn render_hook(a: &Answers) -> anyhow::Result<String> {
    let host = a.host();
    let ctx = minijinja::context! {
        proxy => a.proxy.package(),
        service => a.proxy.service(),
        pem => haproxy_pem(&host).display().to_string(),
        ..files::context(a)
    };
    files::render("certbot-hook.sh", &ctx)
}

/// Where each proxy's file goes and how it's switched on and checked.
struct Site {
    proxy: Proxy,
    config: PathBuf,
    /// nginx and Apache on Debian: the sites-enabled link.
    enabled_link: Option<PathBuf>,
}

impl Site {
    fn new(proxy: Proxy) -> Self {
        let debian_nginx = Path::new("/etc/nginx/sites-available").is_dir();
        let debian_apache = Path::new("/etc/apache2/sites-available").is_dir();
        let (config, enabled_link) = match proxy {
            Proxy::Haproxy => ("/etc/haproxy/conf.d/party-time.cfg".into(), None),
            Proxy::Nginx if debian_nginx => (
                "/etc/nginx/sites-available/party-time.conf".into(),
                Some("/etc/nginx/sites-enabled/party-time.conf".into()),
            ),
            Proxy::Nginx => ("/etc/nginx/conf.d/party-time.conf".into(), None),
            Proxy::Caddy => ("/etc/caddy/party-time.caddy".into(), None),
            Proxy::Apache if debian_apache => (
                "/etc/apache2/sites-available/party-time.conf".into(),
                Some("/etc/apache2/sites-enabled/party-time.conf".into()),
            ),
            Proxy::Apache => ("/etc/httpd/conf.d/party-time.conf".into(), None),
            Proxy::None => (PathBuf::new(), None),
        };
        Site {
            proxy,
            config,
            enabled_link,
        }
    }

    /// Writes the config, switches it on and runs the proxy's check. If the
    /// check fails, everything is put back as it was.
    fn install(&self, fs: &Target, text: &str) -> anyhow::Result<()> {
        let old = fs.read(&self.config)?;
        fs.write(&self.config, text.as_bytes(), 0o644)?;
        let mut undo: Vec<Box<dyn Fn()>> = Vec::new();
        let result = (|| -> anyhow::Result<()> {
            if let Some(link) = &self.enabled_link
                && !link.exists()
            {
                if self.proxy == Proxy::Apache {
                    sh("a2ensite", &["-q", "party-time"])?;
                    undo.push(Box::new(|| {
                        let _ = sh("a2dissite", &["-q", "party-time"]);
                    }));
                } else {
                    let _ = std::fs::remove_file(link);
                    symlink(&self.config, link)
                        .with_context(|| format!("linking {}", link.display()))?;
                    let link = link.clone();
                    undo.push(Box::new(move || {
                        let _ = std::fs::remove_file(&link);
                    }));
                }
            }
            if self.proxy == Proxy::Caddy {
                caddy_prepare()?;
            }
            self.check()
        })();
        if let Err(e) = result {
            for u in undo.iter().rev() {
                u();
            }
            match old {
                Some(bytes) => fs.write(&self.config, &bytes, 0o644)?,
                None => {
                    fs.remove_if_exists(&self.config)?;
                }
            }
            return Err(e.context(format!(
                "{} rejected the new config, so it was put back",
                self.proxy.label()
            )));
        }
        Ok(())
    }

    fn check(&self) -> anyhow::Result<()> {
        match self.proxy {
            Proxy::Haproxy => sh(
                "haproxy",
                &[
                    "-c",
                    "-f",
                    "/etc/haproxy/haproxy.cfg",
                    "-f",
                    "/etc/haproxy/conf.d",
                ],
            ),
            Proxy::Nginx => sh("nginx", &["-t", "-q"]),
            Proxy::Caddy => sh(
                "caddy",
                &[
                    "validate",
                    "--config",
                    "/etc/caddy/Caddyfile",
                    "--adapter",
                    "caddyfile",
                ],
            ),
            Proxy::Apache => {
                let ctl = if find_command("apache2ctl").is_some() {
                    "apache2ctl"
                } else {
                    "apachectl"
                };
                sh(ctl, &["configtest"])
            }
            Proxy::None => Ok(()),
        }
    }

    /// Makes the proxy load its file. True when that needs a restart
    /// rather than a reload.
    fn enable(&self) -> anyhow::Result<bool> {
        match self.proxy {
            Proxy::Haproxy => {
                haproxy_load_conf_d()?;
                Ok(haproxy_running_without_conf_d())
            }
            Proxy::Apache if self.enabled_link.is_some() => {
                sh(
                    "a2enmod",
                    &["-q", "proxy", "proxy_http", "headers", "rewrite", "ssl"],
                )?;
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    fn activate(&self, restart: bool) -> anyhow::Result<()> {
        let service = self.proxy.service();
        if !systemctl_active(service) {
            say(&format!("Starting {service}"));
            sh("systemctl", &["enable", "--now", service])
        } else if restart {
            say(&format!("Restarting {service}"));
            sh("systemctl", &["restart", service])
        } else {
            say(&format!("Reloading {service}"));
            sh("systemctl", &["reload", service])
        }
    }
}

/// Sets up the chosen proxy. Staging just writes the files.
pub fn setup(a: &Answers, fs: &Target) -> anyhow::Result<()> {
    if a.proxy == Proxy::None {
        return Ok(());
    }
    let host = a.host();
    let site = Site::new(a.proxy);
    let certbot = matches!(a.tls, Tls::Certbot { .. });

    if !fs.is_live() {
        say(&format!(
            "Writing the {} config to {}",
            a.proxy.label(),
            fs.show(&site.config)
        ));
        fs.write(&site.config, render(a, a.tls.https())?.as_bytes(), 0o644)?;
        if certbot {
            fs.write(Path::new(HOOK), render_hook(a)?.as_bytes(), 0o755)?;
        }
        return Ok(());
    }

    for other in Proxy::ALL {
        if other != Proxy::None
            && other != a.proxy
            && other.installed() == Some(true)
            && systemctl_active(other.service())
        {
            eprintln!(
                "warning: {} is running too; if it holds port 80{}, {} can't have it.",
                other.label(),
                if a.tls.https() { " or 443" } else { "" },
                a.proxy.label()
            );
        }
    }

    // Refuse before changing anything (enable() edits /etc/default/haproxy).
    if a.proxy == Proxy::Haproxy {
        haproxy_port_conflicts()?;
    }
    // A new -f on HAProxy's command line takes a restart, not a reload.
    let mut restart = site.enable()?;
    if certbot {
        fs.write(Path::new(HOOK), render_hook(a)?.as_bytes(), 0o755)?;
        if !live_dir(&host).join("fullchain.pem").exists() {
            say(&format!(
                "Getting a certificate for {host} from Let's Encrypt"
            ));
            site.install(fs, &render(a, false)?)?;
            site.activate(restart)?;
            restart = false;
            obtain_certificate(a)?;
            // The final config below reloads the proxy anyway; HAProxy
            // also needs the hook's combined file first.
            if a.proxy == Proxy::Haproxy {
                run_hook(&host)?;
            }
        } else {
            if a.proxy == Proxy::Haproxy && !haproxy_pem(&host).exists() {
                run_hook(&host)?;
            }
            check_renewal(&host);
        }
    }
    if let (Tls::Files { cert, key }, Proxy::Haproxy) = (&a.tls, a.proxy) {
        let mut pem = std::fs::read(cert).with_context(|| format!("reading {}", cert.display()))?;
        if !pem.ends_with(b"\n") {
            pem.push(b'\n');
        }
        pem.extend(std::fs::read(key).with_context(|| format!("reading {}", key.display()))?);
        let path = haproxy_pem(&host);
        std::fs::create_dir_all(path.parent().unwrap())?;
        files::write(&path, &pem, 0o600)?;
    }

    if let (Tls::Files { cert, key }, Proxy::Caddy) = (&a.tls, a.proxy) {
        let (cert_copy, key_copy) = caddy_copies(&host);
        std::fs::create_dir_all(cert_copy.parent().unwrap())?;
        let caddy = files::Owner::lookup("caddy")?;
        for (from, to, mode) in [(cert, &cert_copy, 0o644), (key, &key_copy, 0o600)] {
            let bytes =
                std::fs::read(from).with_context(|| format!("reading {}", from.display()))?;
            files::write(to, &bytes, mode)?;
            caddy.chown(to)?;
        }
    }

    say(&format!(
        "Installing the {} config as {}",
        a.proxy.label(),
        site.config.display()
    ));
    site.install(fs, &render(a, a.tls.https())?)?;
    site.activate(restart)
}

fn obtain_certificate(a: &Answers) -> anyhow::Result<()> {
    let Tls::Certbot { email } = &a.tls else {
        unreachable!()
    };
    let host = a.host();
    let port = ACME_PORT.to_string();
    let mut args = vec![
        "certonly",
        "--standalone",
        "--preferred-challenges",
        "http",
        "--http-01-address",
        "127.0.0.1",
        "--http-01-port",
        &port,
        "-d",
        &host,
        "--non-interactive",
        "--agree-tos",
    ];
    match email {
        Some(e) => args.extend(["-m", e]),
        None => args.push("--register-unsafely-without-email"),
    }
    sh("certbot", &args)
        .context("certbot couldn't get a certificate (is port 80 open, and does DNS point here?)")
}

/// The deploy hook only runs on renewals, so run it by hand for a new
/// certificate.
fn run_hook(host: &str) -> anyhow::Result<()> {
    let status = Command::new(HOOK)
        .env("RENEWED_LINEAGE", live_dir(host))
        .status()?;
    if !status.success() {
        bail!("{HOOK} failed ({status})");
    }
    Ok(())
}

/// Warns if renewals for an existing certificate won't go through port 8888.
fn check_renewal(host: &str) {
    let conf = std::fs::read_to_string(format!("/etc/letsencrypt/renewal/{host}.conf"))
        .unwrap_or_default();
    let standalone = conf
        .lines()
        .any(|l| l.replace(' ', "") == "authenticator=standalone");
    let port = conf
        .lines()
        .any(|l| l.replace(' ', "") == format!("http01_port={ACME_PORT}"));
    if !(standalone && port) {
        eprintln!(
            "warning: renewals for {host}'s certificate don't go through the proxy yet. Run:\n  \
             sudo certbot reconfigure --cert-name {host} --standalone --http-01-address 127.0.0.1 --http-01-port {ACME_PORT}"
        );
    }
}

/// The drop-in owns 80 (and 443); a second bind there would split traffic.
fn haproxy_port_conflicts() -> anyhow::Result<()> {
    let mut files = vec![PathBuf::from("/etc/haproxy/haproxy.cfg")];
    if let Ok(dir) = std::fs::read_dir("/etc/haproxy/conf.d") {
        files.extend(dir.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| {
            p.extension().is_some_and(|x| x == "cfg") && !p.ends_with("party-time.cfg")
        }));
    }
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        let binds = text.lines().any(|l| {
            let mut words = l.split_whitespace();
            words.next() == Some("bind")
                && words
                    .next()
                    .is_some_and(|addr| addr.ends_with(":80") || addr.ends_with(":443"))
        });
        if binds {
            let stock = Path::new("/etc/haproxy/haproxy.cfg.dpkg-dist");
            let hint = if f == Path::new("/etc/haproxy/haproxy.cfg") && stock.exists() {
                format!(
                    " To go back to the stock file: sudo cp {} {}",
                    stock.display(),
                    f.display()
                )
            } else {
                String::new()
            };
            bail!(
                "{} already binds port 80 or 443; move that frontend out of the way and rerun.{hint}",
                f.display()
            );
        }
    }
    Ok(())
}

/// Debian's unit runs `haproxy -f $CONFIG ... $EXTRAOPTS` and reads
/// /etc/default/haproxy, so conf.d is loaded by adding it to EXTRAOPTS.
fn haproxy_load_conf_d() -> anyhow::Result<()> {
    let defaults = Path::new("/etc/default/haproxy");
    let text = std::fs::read_to_string(defaults).unwrap_or_default();
    let live_extraopts = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("EXTRAOPTS="));
    match live_extraopts {
        Some(l) if l.contains("-f /etc/haproxy/conf.d") => return Ok(()),
        Some(_) => bail!(
            "HAProxy doesn't load /etc/haproxy/conf.d: add `-f /etc/haproxy/conf.d` to EXTRAOPTS in {} and rerun",
            defaults.display()
        ),
        None => {}
    }
    let unit = Command::new("systemctl")
        .args(["cat", "haproxy"])
        .output()?;
    if !String::from_utf8_lossy(&unit.stdout).contains("EXTRAOPTS=-S /run/haproxy-master.sock") {
        bail!(
            "HAProxy's service isn't Debian's, so init can't add /etc/haproxy/conf.d to it; add `-f /etc/haproxy/conf.d` to its command line and rerun"
        );
    }
    say(&format!(
        "Making HAProxy load /etc/haproxy/conf.d ({})",
        defaults.display()
    ));
    let mut text = text;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("\n# Added by party-time init: also load /etc/haproxy/conf.d/*.cfg.\n");
    text.push_str("EXTRAOPTS=\"-S /run/haproxy-master.sock -f /etc/haproxy/conf.d\"\n");
    files::write(defaults, text.as_bytes(), 0o644)?;
    Ok(())
}

/// A reload keeps HAProxy's command line, so a running HAProxy started
/// without conf.d needs a restart to pick it up.
fn haproxy_running_without_conf_d() -> bool {
    let pid = Command::new("systemctl")
        .args(["show", "-p", "MainPID", "--value", "haproxy"])
        .output();
    let pid = pid
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if pid.is_empty() || pid == "0" {
        return false;
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    !String::from_utf8_lossy(&cmdline).contains("/etc/haproxy/conf.d")
}

/// Imports our file from the main Caddyfile, and creates the log file as
/// caddy's (a check run as root would otherwise create it as root's).
fn caddy_prepare() -> anyhow::Result<()> {
    let main = Path::new("/etc/caddy/Caddyfile");
    let line = "import /etc/caddy/party-time.caddy";
    let text = std::fs::read_to_string(main).unwrap_or_default();
    if !text.lines().any(|l| l.trim() == line) {
        let mut text = text;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("\n# Added by party-time init.\n{line}\n"));
        files::write(main, text.as_bytes(), 0o644)?;
    }
    let log = Path::new("/var/log/caddy/party-time.access.log");
    if !log.exists() {
        std::fs::create_dir_all(log.parent().unwrap())?;
        std::fs::write(log, b"")?;
        if let Ok(o) = files::Owner::lookup("caddy") {
            o.chown(log)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(proxy: Proxy, tls: Tls) -> Answers {
        let mut a = super::super::fresh_answers();
        a.public_url = "https://party.example.com".into();
        a.listen = "127.0.0.1:6565".into();
        a.proxy = proxy;
        a.tls = tls;
        a
    }

    #[test]
    fn every_proxy_and_tls_combination_renders() {
        let tls_modes = [
            Tls::Certbot { email: None },
            Tls::Files {
                cert: "/srv/c.pem".into(),
                key: "/srv/k.pem".into(),
            },
            Tls::Auto,
            Tls::None,
        ];
        for proxy in [Proxy::Haproxy, Proxy::Nginx, Proxy::Caddy, Proxy::Apache] {
            for tls in &tls_modes {
                for https in [false, true] {
                    let a = answers(proxy, tls.clone());
                    let out = render(&a, https && tls.https()).unwrap();
                    assert!(
                        !out.contains("{{") && !out.contains("{%"),
                        "{proxy:?}/{tls:?}:\n{out}"
                    );
                    assert!(out.contains("party.example.com"), "{proxy:?}/{tls:?}");
                    assert!(out.contains("127.0.0.1:6565"), "{proxy:?}/{tls:?}");
                    let acme = matches!(tls, Tls::Certbot { .. });
                    if proxy != Proxy::Caddy {
                        assert_eq!(out.contains(":8888"), acme, "{proxy:?}/{tls:?}:\n{out}");
                    }
                }
            }
        }
    }

    #[test]
    fn haproxy_http_only_still_serves_the_site() {
        let out = render(&answers(Proxy::Haproxy, Tls::None), false).unwrap();
        assert!(!out.contains("bind :443"));
        assert!(!out.contains("redirect scheme https"));
        assert!(out.contains("X-Forwarded-Proto http\n"));
        assert!(!out.contains("Strict-Transport-Security"));

        let out = render(&answers(Proxy::Haproxy, Tls::Certbot { email: None }), true).unwrap();
        assert!(out.contains("bind :443 ssl crt /etc/haproxy/certs/party.example.com.pem"));
        assert!(out.contains("redirect scheme https code 301 unless acme_challenge\n"));
    }

    #[test]
    fn nginx_certbot_paths() {
        let out = render(&answers(Proxy::Nginx, Tls::Certbot { email: None }), true).unwrap();
        assert!(
            out.contains("ssl_certificate /etc/letsencrypt/live/party.example.com/fullchain.pem;")
        );
        assert!(out.contains("return 301 https://"));
    }

    #[test]
    fn caddy_tls_modes() {
        let auto = render(&answers(Proxy::Caddy, Tls::Auto), true).unwrap();
        assert!(auto.contains("\nparty.example.com {"));
        let plain = render(&answers(Proxy::Caddy, Tls::None), false).unwrap();
        assert!(plain.contains("\nhttp://party.example.com {"));
        let files = render(
            &answers(
                Proxy::Caddy,
                Tls::Files {
                    cert: "/c".into(),
                    key: "/k".into(),
                },
            ),
            true,
        )
        .unwrap();
        assert!(files.contains(
            "tls /etc/caddy/certs/party.example.com.crt /etc/caddy/certs/party.example.com.key"
        ));
    }

    #[test]
    fn hook_only_combines_for_haproxy() {
        let h = render_hook(&answers(Proxy::Haproxy, Tls::Certbot { email: None })).unwrap();
        assert!(h.contains("/etc/haproxy/certs/party.example.com.pem.new"));
        assert!(h.contains("systemctl reload haproxy"));
        let n = render_hook(&answers(Proxy::Nginx, Tls::Certbot { email: None })).unwrap();
        assert!(!n.contains("haproxy"));
    }
}
