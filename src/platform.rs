//! What differs between the real server and the browser-only demo, server
//! side. `platform_browser.rs` is the demo's version of this file, with the
//! same names; lib.rs picks one, so nothing else needs `cfg(browser)`.

use std::net::{IpAddr, SocketAddr};

use deadpool_r2d2::{Manager, Pool, Runtime};
use duckdb::{Config, Connection, DuckdbConnectionManager};

/// The database: pooled connections, each used on a blocking thread.
#[derive(Clone)]
pub struct Db(Pool<Manager<DuckdbConnectionManager>>);

impl Db {
    pub fn open(path: &std::path::Path) -> anyhow::Result<Self> {
        let mgr = DuckdbConnectionManager::file_with_flags(path, Config::default())?;
        let mgr = Manager::new(mgr, Runtime::Tokio1);
        Ok(Self(Pool::builder(mgr).build()?))
    }

    /// Runs `f` with a connection on a blocking thread.
    pub async fn run<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.0.get().await?;
        conn.interact(f)
            .await
            .map_err(|e| anyhow::anyhow!("database task failed: {e}"))?
    }
}

/// Runs slow CPU work (password hashing) on a blocking thread, so it doesn't
/// hold up other requests.
pub async fn blocking<T, F>(f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow::anyhow!("blocking task failed: {e}"))
}

/// The address a request came from, when the server was started with
/// connection info (not in tests).
pub fn peer_ip(parts: &axum::http::request::Parts) -> Option<IpAddr> {
    parts
        .extensions
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
}

/// DuckDB registers its built-in extensions (core_functions: `string_agg`
/// and friends) itself here, with a static constructor.
pub fn register_duckdb_extensions() {}
