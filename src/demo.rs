//! The browser-only demo: the whole site running in a visitor's browser, for
//! GitHub Pages, with no server.
//!
//! This module is built only for `wasm32-unknown-emscripten` (`cfg(browser)`).
//! A service worker (demo/sw.js) loads it and hands it every request for the
//! site's pages; it answers them with the real router, templates and DuckDB
//! database, which lives in the browser (saved to IndexedDB by the worker).
//! Email, browser notifications and the admin API don't exist here.
//!
//! What a service worker can't do, this does instead:
//! - Cookies: browsers hide them from service workers and ignore
//!   `Set-Cookie` on responses a worker makes up, so the demo keeps its own
//!   cookie jar (one visitor per browser), saved in the database.
//! - A path prefix: GitHub Pages serves a project at `/<repo>/`, but the
//!   site's links start at `/`. Requests have the prefix taken off, and
//!   redirects and links in HTML pages get it put back.
//!
//! The ABI the worker calls is in demo_main.rs; this is the Rust side.

use std::{cell::RefCell, collections::BTreeMap};

use anyhow::Context;
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderValue, Request, header},
    response::{IntoResponse, Response},
    routing::get,
};
use axum_extra::extract::{CookieJar, cookie::Cookie};
use duckdb::Connection;
use jiff::{SignedDuration, ToSpan, civil::DateTime, tz::TimeZone};
use serde::{Deserialize, Serialize};
use tower::ServiceExt;

use crate::{data, state::AppState};

/// Where the demo's cookie jar is kept, in `settings`.
const COOKIES_KEY: &str = "demo_cookies";

/// What the worker tells the demo when it starts.
#[derive(Deserialize)]
pub struct Config {
    /// Where the site is, prefix included, e.g. "https://you.github.io/party-time".
    pub public_url: String,
    /// The visitor's time zone (IANA name), for event times.
    pub tz: String,
    /// The database file in Emscripten's in-memory file system. The worker
    /// writes the saved copy there before `start`, and reads it back to save.
    pub db_path: String,
}

/// A request from the worker: the head as one JSON line, then the body.
#[derive(Deserialize)]
struct RequestHead {
    method: String,
    /// Path and query, prefix included, e.g. "/party-time/events?x=1".
    url: String,
    headers: Vec<(String, String)>,
}

/// The response's head, sent back the same way.
#[derive(Serialize)]
struct ResponseHead {
    status: u16,
    headers: Vec<(String, String)>,
}

struct Demo {
    rt: tokio::runtime::Runtime,
    router: Router,
    state: AppState,
    /// The path prefix ("/party-time"), or "" at a domain's root.
    base: String,
    cookies: BTreeMap<String, String>,
}

thread_local! {
    static DEMO: RefCell<Option<Demo>> = const { RefCell::new(None) };
}

/// Opens (or makes and fills) the database and gets the site ready.
pub fn start(cfg: Config) -> anyhow::Result<()> {
    // Before any connection is opened.
    crate::platform::register_duckdb_extensions();
    let tz = TimeZone::get(&cfg.tz)
        .or_else(|_| TimeZone::get("UTC"))
        .context("time zones")?;
    let public_url = cfg.public_url.trim_end_matches('/').to_string();
    let base = match public_url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("", |i| &rest[i..]).to_string(),
        None => String::new(),
    };
    {
        let mut c = Connection::open(&cfg.db_path).context("opening the demo database")?;
        if data::default_host(&c).ok().flatten().is_none() {
            seed(&mut c, &tz).context("filling the demo database")?;
        }
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let mut templates = minijinja::Environment::new();
    // demo/build.sh embeds public/templates in the module's file system.
    templates.set_loader(minijinja::path_loader("/public/templates"));
    let state = rt.block_on(async {
        let state = AppState::new(
            &cfg.db_path,
            templates,
            &public_url,
            // No admin API in the demo; nothing can present this.
            data::new_token(),
            tz,
            SignedDuration::from_hours(24),
        )
        .await?
        .with_host_requests(true);
        anyhow::Ok(state)
    })?;
    let saved = rt.block_on(state.db(|c| data::get_setting(c, COOKIES_KEY)))?;
    let cookies = saved
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let router = Router::new()
        .route("/demo", get(demo_page))
        .with_state(state.clone())
        .merge(crate::web::router(state.clone()));
    DEMO.with(|d| {
        *d.borrow_mut() = Some(Demo {
            rt,
            router,
            state,
            base,
            cookies,
        })
    });
    Ok(())
}

/// Answers one request (see `RequestHead`); the answer is the response's
/// head as one JSON line, then its body.
pub fn handle(request: &[u8]) -> Vec<u8> {
    let (status, headers, body) = match DEMO.with(|d| match d.borrow_mut().as_mut() {
        Some(demo) => demo.handle(request),
        None => Err(anyhow::anyhow!("the demo hasn't started")),
    }) {
        Ok(r) => r,
        Err(e) => (
            500,
            vec![("content-type".into(), "text/plain; charset=utf-8".into())],
            format!("The demo couldn't answer that: {e:#}").into_bytes(),
        ),
    };
    let mut out = serde_json::to_vec(&ResponseHead { status, headers }).unwrap_or_default();
    out.push(b'\n');
    out.extend_from_slice(&body);
    out
}

/// Folds DuckDB's write-ahead log into the database file, so the worker can
/// save the file alone.
pub fn checkpoint() -> anyhow::Result<()> {
    DEMO.with(|d| match d.borrow().as_ref() {
        Some(demo) => demo
            .rt
            .block_on(demo.state.db(|c| Ok(c.execute_batch("FORCE CHECKPOINT")?))),
        None => Ok(()),
    })
}

type Answer = (u16, Vec<(String, String)>, Vec<u8>);

impl Demo {
    fn handle(&mut self, request: &[u8]) -> anyhow::Result<Answer> {
        let split = request
            .iter()
            .position(|&b| b == b'\n')
            .context("no request head")?;
        let head: RequestHead = serde_json::from_slice(&request[..split])?;
        let body = request[split + 1..].to_vec();

        let Some(path) = head.url.strip_prefix(&self.base) else {
            return Ok((404, vec![], b"not part of the demo".to_vec()));
        };
        let path = if path.is_empty() || path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_string()
        };
        let mut req = Request::builder().method(head.method.as_str()).uri(path);
        for (name, value) in &head.headers {
            // The browser's own cookies never reach a worker; ours replace them.
            if !name.eq_ignore_ascii_case("cookie") {
                req = req.header(name, value);
            }
        }
        if !self.cookies.is_empty() {
            let jar: Vec<String> = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            req = req.header(header::COOKIE, jar.join("; "));
        }
        let req = req.body(Body::from(body))?;

        let router = self.router.clone();
        let resp = self.rt.block_on(async move {
            let resp = router.oneshot(req).await?;
            let (parts, body) = resp.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await?;
            anyhow::Ok((parts, bytes))
        });
        let (parts, bytes) = resp?;

        if self.take_cookies(&parts.headers) {
            let jar = serde_json::to_string(&self.cookies)?;
            self.rt.block_on(
                self.state
                    .db(move |c| data::set_setting(c, COOKIES_KEY, &jar)),
            )?;
        }
        let html = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.starts_with("text/html"));
        let mut headers = Vec::new();
        for (name, value) in &parts.headers {
            if name == header::SET_COOKIE || name == header::CONTENT_LENGTH {
                continue;
            }
            let value = value.to_str().unwrap_or_default();
            let value = if name == header::LOCATION {
                self.prefixed(value)
            } else {
                value.to_string()
            };
            headers.push((name.as_str().to_string(), value));
        }
        let body = if html && !self.base.is_empty() {
            prefix_links(&String::from_utf8_lossy(&bytes), &self.base).into_bytes()
        } else {
            bytes.to_vec()
        };
        Ok((parts.status.as_u16(), headers, body))
    }

    /// Applies a response's `Set-Cookie`s to the jar; true if it changed.
    fn take_cookies(&mut self, headers: &axum::http::HeaderMap) -> bool {
        let mut changed = false;
        for value in headers.get_all(header::SET_COOKIE) {
            let Some(cookie) = value.to_str().ok().and_then(|v| Cookie::parse(v).ok()) else {
                continue;
            };
            // Removal is a cookie that's already expired (see CookieJar::remove).
            let gone = cookie
                .max_age()
                .is_some_and(|d| d.is_zero() || d.is_negative())
                || cookie.value().is_empty();
            changed |= if gone {
                self.cookies.remove(cookie.name()).is_some()
            } else {
                self.cookies
                    .insert(cookie.name().to_string(), cookie.value().to_string())
                    != Some(cookie.value().to_string())
            };
        }
        changed
    }

    /// A site path ("/events") with the prefix put back.
    fn prefixed(&self, location: &str) -> String {
        if location.starts_with('/') && !location.starts_with("//") {
            format!("{}{location}", self.base)
        } else {
            location.to_string()
        }
    }
}

/// Puts `base` in front of the site paths in an HTML page's links, forms,
/// scripts and stylesheets: `href="/…"` and the like, and `href="&#x2f;…"`,
/// which is how templates write a path from a variable (minijinja escapes
/// `/`). Not `href="//…"`, which is another site.
fn prefix_links(html: &str, base: &str) -> String {
    const SLASH: &str = "&#x2f;";
    let mut out = String::with_capacity(html.len() + 1024);
    let mut rest = html;
    while let Some(i) = rest.find("=\"") {
        let (before, after) = rest.split_at(i + 2); // up to and including the quote
        out.push_str(before);
        let attr = before[..i].rsplit(char::is_whitespace).next().unwrap_or("");
        let link = matches!(attr, "href" | "action" | "src" | "formaction");
        let path = match after.strip_prefix('/') {
            Some(r) => !r.starts_with('/'),
            None => after
                .strip_prefix(SLASH)
                .is_some_and(|r| !r.starts_with(SLASH) && !r.starts_with('/')),
        };
        if link && path {
            out.push_str(base);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The demo's front page: who to visit the site as.
async fn demo_page(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<Response, crate::web::WebError> {
    let current = crate::web::current_guest(&state, &jar).await?;
    let guests = state
        .db(|c| {
            let host = data::default_host(c)?;
            let guests = data::list_guests(c)?;
            Ok((host, guests))
        })
        .await?;
    let (host, guests) = guests;
    let host_id = host.map(|h| h.id);
    let mut guests: Vec<_> = guests.into_iter().map(|(g, _)| g).collect();
    // The host first, then everyone else as list_guests has them.
    guests.sort_by_key(|g| Some(g.id) != host_id);
    let people: Vec<_> = guests
        .into_iter()
        .map(|g| {
            minijinja::context! {
                name => g.name,
                link => format!("/i/{}", g.token),
                host => Some(g.id) == host_id,
                can_host => g.can_create_events,
                current => current.as_ref().is_some_and(|c| c.id == g.id),
            }
        })
        .collect();
    let mut resp = crate::web::render(
        &state,
        "demo.html",
        minijinja::context! { people, current => current.map(|c| c.name) },
    )?;
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp.into_response())
}

/// A host, four guests, two parties coming up and one that's over, with some
/// answers, comments and things to bring: enough to look around.
fn seed(c: &mut Connection, tz: &TimeZone) -> anyhow::Result<()> {
    let host = match data::initialize(
        c,
        data::HostSpec::New {
            name: "Sam".into(),
            email: None,
        },
    )? {
        data::InitOutcome::Initialized { host, .. } => host,
        data::InitOutcome::AlreadyInitialized(host) => host,
        _ => anyhow::bail!("couldn't make the demo's host"),
    };
    let mut guests = Vec::new();
    for name in ["Riley", "Jordan", "Casey", "Morgan"] {
        match data::create_guest(c, name, None)? {
            data::CreateGuest::Created(g) => guests.push(g),
            data::CreateGuest::EmailTaken(_) => anyhow::bail!("couldn't make {name}"),
        }
    }
    // Riley can plan parties too.
    data::set_can_create_events(c, guests[0].id, true)?;

    let now = crate::clock::now();
    let today = now.to_zoned_datetime(tz.clone()).date();
    let at = |days: i64, hour: i8| -> anyhow::Result<DateTime> {
        Ok(today.checked_add(days.days())?.at(hour, 0, 0, 0))
    };
    let civil_now = now.to_zoned_datetime(tz.clone()).datetime();
    let grace = SignedDuration::from_hours(24);

    let event = |c: &mut Connection,
                 title: &str,
                 starts_at: DateTime,
                 hours: i64,
                 location: &str,
                 description: &str|
     -> anyhow::Result<i64> {
        let new = data::NewEventRow {
            title,
            starts_at,
            ends_at: Some(starts_at.checked_add(SignedDuration::from_hours(hours))?),
            location,
            description,
            plus_one_limit: 1,
            rsvp_by: None,
            host_ids: &[],
            created_by: None,
        };
        match data::create_event(c, new)? {
            data::CreateEvent::Created(e) => Ok(e.id),
            _ => anyhow::bail!("couldn't make {title}"),
        }
    };
    let games = event(
        c,
        "Board game night",
        at(3, 19)?,
        4,
        "Sam's place",
        "Bring a game if you have a favorite. **Snacks provided**, drinks welcome.",
    )?;
    let bbq = event(
        c,
        "Backyard BBQ",
        at(10, 16)?,
        5,
        "Riverside Park, by the big oak",
        "Grill's on from 4. Veggie options too.\n\nRain date is the next day.",
    )?;
    let past = event(
        c,
        "Winter potluck",
        at(-14, 18)?,
        4,
        "Sam's place",
        "Thanks for coming, everyone!",
    )?;

    for &event_id in &[games, bbq, past] {
        for g in &guests {
            data::invite(c, event_id, g.id)?;
        }
    }
    let rsvp = |c: &mut Connection, event_id: i64, guest_id: i64, response: &str, plus: i64| {
        let answer = data::RsvpAnswer {
            response,
            plus_ones: plus,
            plus_one_names: if plus > 0 { "Alex" } else { "" },
            host_note: None,
            private: false,
        };
        data::set_rsvp(c, event_id, guest_id, &answer, civil_now, grace).map(|_| ())
    };
    rsvp(c, games, guests[0].id, "yes", 1)?;
    rsvp(c, games, guests[1].id, "maybe", 0)?;
    rsvp(c, games, guests[2].id, "no", 0)?;
    rsvp(c, bbq, guests[0].id, "yes", 0)?;
    rsvp(c, bbq, guests[3].id, "yes", 0)?;

    let comment = |c: &mut Connection, event_id: i64, guest_id: i64, text: &str, announce| {
        let new = data::NewComment {
            content: text,
            private: false,
            announce,
            parent: None,
        };
        data::add_comment(c, event_id, guest_id, new, now).map(|_| ())
    };
    comment(
        c,
        games,
        host.id,
        "Parking is tight on the street, so the lot behind the bakery is your friend.",
        true,
    )?;
    comment(
        c,
        games,
        guests[0].id,
        "Can't wait! I'll bring Wingspan.",
        false,
    )?;
    comment(
        c,
        bbq,
        guests[3].id,
        "Is there shade? Asking for my dog.",
        false,
    )?;

    let bring = |c: &mut Connection, event_id: i64, guest_id: i64, what: &str, bringing| {
        data::bring(
            c,
            event_id,
            guest_id,
            data::BringAction::Add { what, bringing },
            now,
        )
        .map(|_| ())
    };
    bring(c, games, guests[0].id, "Wingspan", true)?;
    bring(c, games, host.id, "Ice", false)?;
    bring(c, bbq, host.id, "Burger buns", false)?;
    bring(c, bbq, guests[3].id, "Watermelon", true)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn prefix_links() {
        let html = r#"<a href="/events/3">x</a> <a href="&#x2f;i&#x2f;abc">y</a>
            <form action="/me"></form> <img src="//cdn.example/x.png"> <a href="https://a.b/">z</a>
            <a title="/not-a-link">w</a> <link href="&#x2f;&#x2f;cdn">"#;
        let want = r#"<a href="/b/events/3">x</a> <a href="/b&#x2f;i&#x2f;abc">y</a>
            <form action="/b/me"></form> <img src="//cdn.example/x.png"> <a href="https://a.b/">z</a>
            <a title="/not-a-link">w</a> <link href="&#x2f;&#x2f;cdn">"#;
        assert_eq!(super::prefix_links(html, "/b"), want);
    }
}
