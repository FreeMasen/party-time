use std::{
    collections::HashMap,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

use deadpool_r2d2::Pool;
use duckdb::{Config, Connection, DuckdbConnectionManager};
use jiff::{SignedDuration, ZonedDateTime, civil::DateTime, tz::TimeZone};

use crate::{css::CssChoice, data};

type DuckManager = deadpool_r2d2::Manager<DuckdbConnectionManager>;
type DuckPool = deadpool_r2d2::Pool<DuckManager>;

#[derive(Clone)]
pub struct AppState {
    db: DuckPool,
    db_path: PathBuf,
    /// Every database call holds this shared; `snapshot` holds it exclusively
    /// so no write is in flight while it checkpoints and reads the file.
    gate: Arc<tokio::sync::RwLock<()>>,
    pub templates: Arc<minijinja::Environment<'static>>,
    /// Where guests reach the site; Used to
    /// build invite links.
    pub public_url: Arc<str>,
    /// Shared secret the CLI must present to the admin API.
    pub admin_token: Arc<str>,
    /// The zone event times are written in. Used to decide what "now" is.
    pub tz: TimeZone,
    /// How long after an event is over guests can still RSVP.
    pub rsvp_grace: SignedDuration,
    /// The CSS framework pages load. Changed live by `party-time css set`.
    css: Arc<RwLock<CssChoice>>,
    /// Outgoing email; None when it's off.
    pub mailer: Option<Arc<crate::email::Mailer>>,
    /// Guests may ask to host from their page (`PARTY_HOST_REQUESTS`).
    pub host_requests: bool,
    /// Days unused after which a guest's link stops working
    /// (`PARTY_LINK_DAYS`); None for never. Only with email on, since email is how they sign in after.
    pub link_days: Option<u32>,
    /// Who passkeys are for, when they're on (`PARTY_PASSKEYS`).
    pub passkeys: Option<Arc<crate::passkey::RelyingParty>>,
    /// The site's key for browser notifications, when they're on
    /// (`PARTY_PUSH`). Replaced live by `party-time push new-key`.
    push: Option<Arc<RwLock<Arc<crate::push::Vapid>>>>,
    /// Recent sign-in-email requests per client address (see
    /// `sign_in_allowed`). In memory: a restart forgets them, which is fine.
    sign_in_ips: Arc<Mutex<HashMap<IpAddr, Vec<jiff::Timestamp>>>>,
    /// Recent password sign-in tries per client address (`password_try_allowed`).
    password_ips: Arc<Mutex<HashMap<IpAddr, Vec<jiff::Timestamp>>>>,
}

/// Password tries one address gets per `SIGN_IN_IP_WINDOW`, across all accounts.
pub const PASSWORD_IP_LIMIT: usize = 20;

/// How many sign-in emails one address can ask for per `SIGN_IN_IP_WINDOW`.
/// Each guest also gets at most one per `data::SIGN_IN_EVERY`.
pub const SIGN_IN_IP_LIMIT: usize = 5;
pub const SIGN_IN_IP_WINDOW: SignedDuration = SignedDuration::from_mins(15);

impl AppState {
    pub async fn new(
        db_path: impl AsRef<Path>,
        templates: minijinja::Environment<'static>,
        public_url: &str,
        admin_token: String,
        tz: TimeZone,
        rsvp_grace: SignedDuration,
    ) -> anyhow::Result<Self> {
        let mgr = DuckdbConnectionManager::file_with_flags(db_path.as_ref(), Config::default())?;
        let mgr = DuckManager::new(mgr, deadpool_r2d2::Runtime::Tokio1);
        let db = Pool::builder(mgr).build()?;
        let mut templates = templates;
        // Shown in every page's footer.
        templates.add_global("version", env!("CARGO_PKG_VERSION"));
        let state = Self {
            db,
            db_path: db_path.as_ref().to_path_buf(),
            gate: Arc::new(tokio::sync::RwLock::new(())),
            templates: Arc::new(templates),
            public_url: public_url.trim_end_matches('/').into(),
            admin_token: admin_token.into(),
            tz,
            rsvp_grace,
            host_requests: false,
            link_days: None,
            passkeys: None,
            push: None,
            sign_in_ips: Arc::default(),
            password_ips: Arc::default(),
            css: Arc::new(RwLock::new(CssChoice::default_choice())),
            mailer: None,
        };
        state.db(data::init).await?;
        if let Some(reason) = state.db(|c| data::not_ready_reason(c)).await? {
            anyhow::bail!("the database isn't set up yet ({reason}); run `party-time init` first");
        }
        if let Some(spec) = state.db(|c| data::get_setting(c, data::CSS_KEY)).await? {
            match CssChoice::new(&spec) {
                Ok(choice) => *state.css.write().unwrap() = choice,
                // Only possible if a preset was removed from css.rs.
                Err(e) => tracing::warn!("ignoring saved CSS setting: {e:#}"),
            }
        }
        Ok(state)
    }

    /// Whether anything can reach guests: outgoing email, or browser
    /// notifications.
    pub fn notifies(&self) -> bool {
        self.mailer.is_some() || self.push_on()
    }

    /// The site's host name
    pub fn site_name(&self) -> String {
        let rest = self
            .public_url
            .split_once("://")
            .map_or(&*self.public_url, |(_, r)| r);
        rest.split(['/', ':']).next().unwrap_or(rest).to_string()
    }

    /// Counts a sign-in-email request from `ip`; false once it has made
    /// `SIGN_IN_IP_LIMIT` in the last `SIGN_IN_IP_WINDOW`.
    pub fn sign_in_allowed(&self, ip: IpAddr) -> bool {
        Self::under_limit(&self.sign_in_ips, ip, SIGN_IN_IP_LIMIT)
    }

    /// Counts a password try from `ip`; false once it has had too many.
    pub fn password_try_allowed(&self, ip: IpAddr) -> bool {
        Self::under_limit(&self.password_ips, ip, PASSWORD_IP_LIMIT)
    }

    fn under_limit(
        map: &Mutex<HashMap<IpAddr, Vec<jiff::Timestamp>>>,
        ip: IpAddr,
        limit: usize,
    ) -> bool {
        let now = crate::clock::now();
        let mut recent = map.lock().unwrap();
        recent.retain(|_, times| {
            times.retain(|t| now.duration_since(*t) < SIGN_IN_IP_WINDOW);
            !times.is_empty()
        });
        let times = recent.entry(ip).or_default();
        if times.len() >= limit {
            return false;
        }
        times.push(now);
        true
    }

    /// Makes links expire after `days` (0: never). Call after `with_mailer`:
    /// without email there'd be no way back in, so links stay permanent.
    pub fn with_link_days(mut self, days: u32) -> Self {
        self.link_days = Some(days).filter(|&d| d > 0 && self.mailer.is_some());
        self
    }

    /// Lets guests add passkeys and sign in with them.
    pub fn with_passkeys(mut self, on: bool) -> Self {
        self.passkeys = on
            .then(|| {
                crate::passkey::RelyingParty::from_public_url(&self.public_url, "Party Party Party")
            })
            .flatten()
            .map(Arc::new);
        self
    }

    /// Lets guests turn on browser notifications. The site's key pair is
    /// made the first time and kept in the database, so browsers that
    /// subscribed keep working across restarts.
    pub async fn with_push(mut self, on: bool) -> anyhow::Result<Self> {
        if !on {
            self.push = None;
            return Ok(self);
        }
        let saved = self
            .db(|c| data::get_setting(c, crate::push::VAPID_KEY))
            .await?;
        let pkcs8 = match saved.as_deref().and_then(crate::passkey::from_b64url) {
            Some(k) => k,
            None => {
                let k = crate::push::Vapid::generate()?;
                let text = crate::passkey::b64url(&k);
                self.db(move |c| data::set_setting(c, crate::push::VAPID_KEY, &text))
                    .await?;
                k
            }
        };
        let vapid = crate::push::Vapid::from_pkcs8(&pkcs8, &self.public_url)?;
        self.push = Some(Arc::new(RwLock::new(Arc::new(vapid))));
        Ok(self)
    }

    /// The site's key for browser notifications; None when they're off.
    pub fn push(&self) -> Option<Arc<crate::push::Vapid>> {
        self.push.as_ref().map(|k| k.read().unwrap().clone())
    }

    /// Whether guests can turn on browser notifications.
    pub fn push_on(&self) -> bool {
        self.push.is_some()
    }

    /// Replaces the site's key for browser notifications, as after a
    /// snapshot (which holds it) got out. Every subscription was made for
    /// the old key and push services refuse them now, so they're dropped;
    /// each browser gets a new one the next time its guest opens their
    /// "Your link" page. Saved even with notifications off, for when
    /// they're turned on. Returns how many subscriptions were dropped.
    pub async fn new_push_key(&self) -> anyhow::Result<usize> {
        let pkcs8 = crate::push::Vapid::generate()?;
        let vapid = crate::push::Vapid::from_pkcs8(&pkcs8, &self.public_url)?;
        let text = crate::passkey::b64url(&pkcs8);
        let dropped = self
            .db(move |c| {
                let t = c.transaction()?;
                data::set_setting(&t, crate::push::VAPID_KEY, &text)?;
                let dropped = data::delete_all_push_subscriptions(&t)?;
                t.commit()?;
                Ok(dropped)
            })
            .await?;
        if let Some(key) = &self.push {
            *key.write().unwrap() = Arc::new(vapid);
        }
        Ok(dropped)
    }

    /// Lets guests ask to host parties from their page.
    pub fn with_host_requests(mut self, on: bool) -> Self {
        self.host_requests = on;
        self
    }

    /// Turns on outgoing email.
    pub fn with_mailer(mut self, mailer: Option<crate::email::Mailer>) -> Self {
        self.mailer = mailer.map(Arc::new);
        self
    }

    pub fn css(&self) -> CssChoice {
        self.css.read().unwrap().clone()
    }

    /// Switches the CSS framework, saving it so it survives restarts.
    pub async fn set_css(&self, choice: CssChoice) -> anyhow::Result<()> {
        let spec = choice.spec.clone();
        self.db(move |c| data::set_setting(c, data::CSS_KEY, &spec))
            .await?;
        *self.css.write().unwrap() = choice;
        Ok(())
    }

    /// Runs `f` with a pooled connection on a blocking thread.
    pub async fn db<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let _shared = self.gate.read().await;
        self.run(f).await
    }

    /// `db` without the gate, for callers already holding it.
    async fn run<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.db.get().await?;
        conn.interact(f)
            .await
            .map_err(|e| anyhow::anyhow!("database task failed: {e}"))?
    }

    /// A consistent backup of the database file as a `.tar.xz`.
    ///
    /// DuckDB keeps recent writes in a separate `.wal` file until it
    /// checkpoints, so copying the main file alone could miss them, and
    /// copying mid-write could catch a torn state. So: wait for in-flight
    /// database calls and hold new ones (the gate), fold the WAL into the
    /// main file (`FORCE CHECKPOINT`), read the file, then let requests
    /// continue while it's compressed.
    pub async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        let exclusive = self.gate.write().await;
        self.run(|c| Ok(c.execute_batch("FORCE CHECKPOINT")?))
            .await?;
        let path = self.db_path.clone();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(path)).await??;
        drop(exclusive);

        let taken = crate::clock::now();
        let name = self
            .db_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "data.duckdb".into());
        let archive = tokio::task::spawn_blocking(move || {
            crate::snapshot::tar_xz(&name, &bytes, taken.as_second().max(0) as u64)
        })
        .await??;
        Ok(Snapshot {
            file_name: format!("party-snapshot-{}.tar.xz", taken.strftime("%Y%m%d-%H%M%SZ")),
            archive,
        })
    }

    /// The current wall-clock time in the events' zone.
    pub fn now(&self) -> ZonedDateTime {
        crate::clock::now().to_zoned_datetime(self.tz.clone())
    }

    /// When RSVPs to an event that's over at `over_at` stop being accepted.
    pub fn rsvps_close_at(&self, over_at: DateTime) -> DateTime {
        rsvps_close_at(over_at, self.rsvp_grace)
    }

    pub fn invite_link(&self, token: &str) -> String {
        format!("{}/i/{token}", self.public_url)
    }

    /// A guest's Atom feed URL, keyed by their read-only feed token.
    pub fn feed_link(&self, feed_token: &str) -> String {
        format!("{}/feed/{feed_token}", self.public_url)
    }

    /// A guest's calendar subscription URL, with its own read-only token
    /// (reset apart from the feed's and the sign-in link).
    pub fn calendar_link(&self, calendar_token: &str) -> String {
        format!("{}/calendar/{calendar_token}.ics", self.public_url)
    }

    /// Only mark cookies `Secure` when the site is actually served over
    /// HTTPS, otherwise local http testing can't log in.
    pub fn secure_cookies(&self) -> bool {
        self.public_url.starts_with("https://")
    }
}

/// A `.tar.xz` holding the database file, from `AppState::snapshot`.
pub struct Snapshot {
    /// A suggested name, e.g. `party-snapshot-20261214-203000Z.tar.xz`.
    pub file_name: String,
    pub archive: Vec<u8>,
}

/// `over_at` plus the grace period, saturating at the end of time.
pub fn rsvps_close_at(over_at: DateTime, grace: SignedDuration) -> DateTime {
    over_at.checked_add(grace).unwrap_or(DateTime::MAX)
}
