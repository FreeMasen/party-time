//! The browser-only demo's version of platform.rs (same names): no threads
//! and no connections, in WebAssembly. lib.rs uses this file when building
//! for wasm32-unknown-emscripten (`cfg(browser)`, see build.rs).

use std::{
    net::IpAddr,
    sync::{Arc, Mutex},
};

use duckdb::Connection;

/// The database: one connection, used in place.
#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(path: &std::path::Path) -> anyhow::Result<Self> {
        Ok(Self(Arc::new(Mutex::new(Connection::open(path)?))))
    }

    pub async fn run<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let mut conn = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut conn)
    }
}

/// Runs `f` in place: there's no other thread to run it on.
pub async fn blocking<T, F>(f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    Ok(f())
}

/// No connections, so no peer.
pub fn peer_ip(_parts: &axum::http::request::Parts) -> Option<IpAddr> {
    None
}

/// Registers the extensions compiled into DuckDB, such as core_functions
/// (`string_agg` and friends). Natively a static constructor does it, but
/// those don't run in WebAssembly. Call it before opening a database: ones
/// already open don't get them.
pub fn register_duckdb_extensions() {
    unsafe extern "C" {
        fn duckdb_register_static_extensions() -> i32;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: takes no arguments and only touches DuckDB's own registry.
    ONCE.call_once(|| unsafe {
        duckdb_register_static_extensions();
    });
}

/// Tests open their databases themselves, so in the test build register
/// before any test runs, as a constructor (`.init_array`).
#[cfg(test)]
#[used]
#[unsafe(link_section = ".init_array")]
static REGISTER_FOR_TESTS: extern "C" fn() = {
    extern "C" fn register() {
        register_duckdb_extensions();
    }
    register
};
