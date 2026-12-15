use std::{path::Path, sync::Arc};

use deadpool_r2d2::Pool;
use duckdb::{Config, Connection, DuckdbConnectionManager};
use jiff::{ZonedDateTime, tz::TimeZone};

use crate::data;

type DuckManager = deadpool_r2d2::Manager<DuckdbConnectionManager>;
type DuckPool = deadpool_r2d2::Pool<DuckManager>;

#[derive(Clone)]
pub struct AppState {
    db: DuckPool,
    pub templates: Arc<minijinja::Environment<'static>>,
    /// Where guests reach the site, e.g. `https://mashton.party`. Used to
    /// build invite links.
    pub public_url: Arc<str>,
    /// Shared secret the CLI must present to the admin API.
    pub admin_token: Arc<str>,
    /// The zone event times are written in. Used to decide what "now" is.
    pub tz: TimeZone,
}

impl AppState {
    pub async fn new(
        db_path: impl AsRef<Path>,
        templates: minijinja::Environment<'static>,
        public_url: &str,
        admin_token: String,
        tz: TimeZone,
    ) -> anyhow::Result<Self> {
        let mgr = DuckdbConnectionManager::file_with_flags(db_path.as_ref(), Config::default())?;
        let mgr = DuckManager::new(mgr, deadpool_r2d2::Runtime::Tokio1);
        let db = Pool::builder(mgr).build()?;
        let state = Self {
            db,
            templates: Arc::new(templates),
            public_url: public_url.trim_end_matches('/').into(),
            admin_token: admin_token.into(),
            tz,
        };
        state.db(data::init).await?;
        if let Some(reason) = state.db(|c| data::not_ready_reason(c)).await? {
            anyhow::bail!("the database isn't set up yet ({reason}); run `party-time init` first");
        }
        Ok(state)
    }

    /// Runs `f` with a pooled connection on a blocking thread.
    pub async fn db<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.db.get().await?;
        conn.interact(f)
            .await
            .map_err(|e| anyhow::anyhow!("database task failed: {e}"))?
    }

    /// The current wall-clock time in the events' zone.
    pub fn now(&self) -> ZonedDateTime {
        ZonedDateTime::now().with_time_zone(self.tz.clone())
    }

    pub fn invite_link(&self, token: &str) -> String {
        format!("{}/i/{token}", self.public_url)
    }

    /// Only mark cookies `Secure` when the site is actually served over
    /// HTTPS, otherwise local http testing can't log in.
    pub fn secure_cookies(&self) -> bool {
        self.public_url.starts_with("https://")
    }
}
