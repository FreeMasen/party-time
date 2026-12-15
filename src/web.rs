//! The guest-facing site. A guest's only credential is the random token in
//! their invite link; visiting the link stores it in an HttpOnly cookie.

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use axum_extra::extract::{
    Form,
    cookie::{Cookie, CookieJar, SameSite},
};
use jiff::{Timestamp, ToSpan, ZonedDateTime, civil::DateTime, tz::TimeZone};
use minijinja::value::Serde;
use serde::{Deserialize, Serialize};
use tower_http::services::ServeDir;

use crate::{data, state::AppState};

const GUEST_COOKIE: &str = "party_guest";
const NOT_FOUND_PAGE: &str = "public/not-found.html";
const MAX_COMMENT_CHARS: usize = 2000;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/i/{token}", get(accept_invite))
        .route("/events", get(events))
        .route("/events/past", get(past_events))
        .route("/events/{id}", get(event_page))
        .route("/events/{id}/rsvp", post(rsvp))
        .route("/events/{id}/comments", post(add_comment))
        // Only stylesheets are served from disk, so nothing else in
        // `public/` is exposed by accident.
        .nest_service("/css", ServeDir::new("public/css"))
        .fallback(|| async { not_found().await })
        .method_not_allowed_fallback(|| async { not_found().await })
        .with_state(state)
}

/// Looks up the guest from their cookie. `None` means no cookie or a token
/// that no longer exists (e.g. the link was rotated).
async fn current_guest(state: &AppState, jar: &CookieJar) -> Result<Option<data::Guest>, WebError> {
    let Some(token) = jar.get(GUEST_COOKIE).map(|c| c.value().to_string()) else {
        return Ok(None);
    };
    Ok(state.db(move |c| data::guest_by_token(c, &token)).await?)
}

/// Not found, plus forget any stale guest cookie.
async fn unknown_guest(jar: CookieJar) -> Response {
    (jar.remove(Cookie::build(GUEST_COOKIE).path("/")), not_found().await).into_response()
}

async fn home(State(state): State<AppState>, jar: CookieJar) -> Result<Response, WebError> {
    Ok(match current_guest(&state, &jar).await? {
        Some(_) => Redirect::to("/events").into_response(),
        None => unknown_guest(jar).await,
    })
}

async fn accept_invite(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    let guest = state.db(move |c| data::guest_by_token(c, &token)).await?;
    let Some(guest) = guest else {
        return Ok(unknown_guest(jar).await);
    };
    let cookie = Cookie::build((GUEST_COOKIE, guest.token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.secure_cookies())
        .permanent()
        .build();
    // Redirecting drops the token from the address bar; no-referrer keeps it
    // out of Referer headers sent to the CSS CDN.
    Ok((
        jar.add(cookie),
        [(header::REFERRER_POLICY, "no-referrer")],
        Redirect::to("/events"),
    )
        .into_response())
}

/// Events that have been over for longer than this are left off the first
/// page load and fetched lazily as the guest scrolls.
const RECENT_DAYS: i64 = 7;
/// How many past events each lazy-load request returns.
const PAST_PAGE_SIZE: u32 = 10;

/// An invitation as the templates see it. The description isn't here: it's
/// rendered only on the event's own page.
#[derive(Serialize)]
struct InviteView {
    id: i64,
    title: String,
    /// Just the start, for the list: "Thursday, December 31, 2026 at 8:00 PM".
    starts: String,
    /// Start and end, for the event page.
    when: String,
    location: String,
    response: Option<String>,
    counts: data::RsvpCounts,
    over: bool,
    #[serde(skip)]
    over_at: DateTime,
    /// "Alice and Bob", "Alice, Bob and You" and so on.
    hosts: String,
    /// The guest viewing the page hosts this event.
    is_host: bool,
}

impl InviteView {
    fn new(invite: data::GuestInvite, viewer_name: &str, now: DateTime) -> Self {
        let e = invite.event;
        Self {
            is_host: invite.is_host,
            hosts: describe_hosts(&e.hosts, viewer_name, invite.is_host),
            over: e.over_at() <= now,
            over_at: e.over_at(),
            starts: describe_when(e.starts_at, None),
            when: describe_when(e.starts_at, e.ends_at),
            id: e.id,
            title: e.title,
            location: e.location,
            response: invite.response,
            counts: invite.counts,
        }
    }
}

/// A comment as the templates see it.
#[derive(Serialize)]
struct CommentView {
    author: String,
    /// Written by the guest viewing the page.
    mine: bool,
    submitted: String,
    content: String,
    private: bool,
}

fn invite_views(invites: Vec<data::GuestInvite>, viewer_name: &str, now: DateTime) -> Vec<InviteView> {
    invites.into_iter().map(|i| InviteView::new(i, viewer_name, now)).collect()
}

/// Lists hosts in plain English, with the viewer (if hosting) as "you" at
/// the end: "Alice", "Alice and Bob", "Alice, Bob and you".
fn describe_hosts(hosts: &[String], viewer_name: &str, viewer_is_host: bool) -> String {
    let mut names: Vec<&str> = hosts.iter().map(String::as_str).collect();
    if viewer_is_host {
        // Drop one copy of the viewer's name; another guest may share it.
        if let Some(pos) = names.iter().position(|n| *n == viewer_name) {
            names.remove(pos);
        }
        names.push("you");
    }
    match names.as_slice() {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

impl CommentView {
    fn new(c: data::Comment, viewer_id: i64, tz: &TimeZone) -> Self {
        Self {
            mine: c.guest_id == viewer_id,
            submitted: c
                .created_at
                .to_zoned_datetime(tz.clone())
                .strftime("%b %-d, %Y at %-I:%M %p")
                .to_string(),
            author: c.author,
            content: c.content,
            private: c.private,
        }
    }
}

/// Renders the host's Markdown event description to HTML. Raw HTML in the
/// source is shown as text rather than passed through, so a description
/// can't inject markup or scripts into guests' pages.
fn render_markdown(source: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, html};
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let events = Parser::new_ext(source, options).map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
        other => other,
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out
}

/// "Thursday, December 31, 2026 at 8:00 PM", plus the end time when there is
/// one. The end only repeats the date when it's on a different day.
fn describe_when(start: DateTime, end: Option<DateTime>) -> String {
    const DATE: &str = "%A, %B %-d, %Y";
    const TIME: &str = "%-I:%M %p";
    let mut s = format!("{} at {}", start.strftime(DATE), start.strftime(TIME));
    if let Some(end) = end {
        if end.date() == start.date() {
            s += &format!(" – {}", end.strftime(TIME));
        } else {
            s += &format!(" – {} at {}", end.strftime(DATE), end.strftime(TIME));
        }
    }
    s
}

/// The boundary between "recent" and "past": anything over before this is
/// lazy-loaded.
fn recent_cutoff(now: &ZonedDateTime) -> anyhow::Result<DateTime> {
    Ok(now.checked_sub(RECENT_DAYS.days())?.datetime())
}

async fn events(State(state): State<AppState>, jar: CookieJar) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar).await);
    };
    let now = state.now();
    let cutoff = recent_cutoff(&now)?;
    let guest_id = guest.id;
    let (recent, has_past) = state
        .db(move |c| {
            let recent = data::recent_invitations(c, guest_id, cutoff)?;
            // A zero-size page still reports whether any past events exist.
            let has_past = data::past_invitations(c, guest_id, cutoff, 0, 0)?.has_more;
            Ok((recent, has_past))
        })
        .await?;
    // Upcoming events go first, soonest first. Events that ended this week
    // start the "past" section, newest first, so they line up with the
    // lazily loaded older ones that follow.
    let (mut ended, upcoming): (Vec<_>, Vec<_>) = invite_views(recent, &guest.name, now.datetime())
        .into_iter()
        .partition(|i| i.over);
    ended.sort_by(|a, b| b.over_at.cmp(&a.over_at).then(b.id.cmp(&a.id)));
    let html = state
        .templates
        .get_template("events.html")?
        .render(minijinja::context! {
            guest => Serde(&guest),
            upcoming => Serde(upcoming),
            recently_ended => Serde(ended),
            has_older => has_past,
        })?;
    Ok(Html(html).into_response())
}

#[derive(Deserialize)]
struct PastQuery {
    #[serde(default)]
    offset: u32,
}

/// An HTML fragment with the next page of past events, for the lazy loader
/// on the events page.
async fn past_events(
    State(state): State<AppState>,
    jar: CookieJar,
    Query(q): Query<PastQuery>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar).await);
    };
    let now = state.now();
    let cutoff = recent_cutoff(&now)?;
    let guest_id = guest.id;
    let page = state
        .db(move |c| data::past_invitations(c, guest_id, cutoff, q.offset, PAST_PAGE_SIZE))
        .await?;
    let next_offset = page.has_more.then(|| q.offset + PAST_PAGE_SIZE);
    let html = state
        .templates
        .get_template("past_events.html")?
        .render(minijinja::context! {
            invites => Serde(invite_views(page.invites, &guest.name, now.datetime())),
            next_offset => next_offset,
        })?;
    Ok(Html(html).into_response())
}

/// One event's page: the details, the rendered description and the
/// comments this guest may see. Only for invited guests.
async fn event_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar).await);
    };
    let guest_id = guest.id;
    let found = state
        .db(move |c| {
            let Some(invite) = data::guest_invitation(c, guest_id, event_id)? else {
                return Ok(None);
            };
            let comments = data::comments_visible_to(c, guest_id, &[event_id])?;
            Ok(Some((invite, comments)))
        })
        .await?;
    let Some((invite, comments)) = found else {
        return Ok(not_found().await);
    };
    let now = state.now();
    let description_html = render_markdown(&invite.event.description);
    let comments: Vec<CommentView> = comments
        .into_iter()
        .map(|c| CommentView::new(c, guest_id, &state.tz))
        .collect();
    let html = state
        .templates
        .get_template("event.html")?
        .render(minijinja::context! {
            guest => Serde(&guest),
            invite => Serde(InviteView::new(invite, &guest.name, now.datetime())),
            description_html => minijinja::Value::from_safe_string(description_html),
            comments => Serde(comments),
        })?;
    Ok(Html(html).into_response())
}

#[derive(Deserialize)]
struct RsvpForm {
    response: String,
    /// Which page the form was on: "event" for the event's own page,
    /// anything else for the list.
    #[serde(default)]
    from: String,
}

/// Back to the event's card on the list, so the browser scrolls to it.
fn back_to_list(event_id: i64) -> Response {
    Redirect::to(&format!("/events#event-{event_id}")).into_response()
}

/// Back to the event's own page, optionally at an anchor.
fn back_to_event_page(event_id: i64, anchor: &str) -> Response {
    Redirect::to(&format!("/events/{event_id}{anchor}")).into_response()
}

async fn rsvp(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<RsvpForm>,
) -> Result<Response, WebError> {
    // The guest cookie is SameSite=Lax, so browsers won't attach it to a
    // cross-site POST. That's the CSRF protection for this form.
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar).await);
    };
    if !data::RESPONSES.contains(&form.response.as_str()) {
        return Ok((StatusCode::BAD_REQUEST, "response must be yes, no or maybe").into_response());
    }
    let guest_id = guest.id;
    let now = state.now().datetime();
    let response = form.response.clone();
    let outcome = state
        .db(move |c| data::set_rsvp(c, event_id, guest_id, &response, now))
        .await?;
    Ok(match outcome {
        data::RsvpOutcome::Saved if form.from == "event" => back_to_event_page(event_id, ""),
        data::RsvpOutcome::Saved => back_to_list(event_id),
        data::RsvpOutcome::NotInvited => not_found().await,
        data::RsvpOutcome::EventOver => (
            StatusCode::CONFLICT,
            Html("<h1>That event is already over</h1><p><a href=\"/events\">Back to your events</a></p>"),
        )
            .into_response(),
    })
}

#[derive(Deserialize)]
struct CommentForm {
    content: String,
    /// An HTML checkbox: present (as "on") when ticked, absent otherwise.
    #[serde(default)]
    private: Option<String>,
}

async fn add_comment(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<CommentForm>,
) -> Result<Response, WebError> {
    // Same CSRF story as RSVPs: the SameSite=Lax cookie isn't sent cross-site.
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar).await);
    };
    let content = form.content.trim().to_string();
    if content.is_empty() {
        return Ok((StatusCode::BAD_REQUEST, "comments can't be empty").into_response());
    }
    if content.chars().count() > MAX_COMMENT_CHARS {
        return Ok((
            StatusCode::BAD_REQUEST,
            format!("comments can be at most {MAX_COMMENT_CHARS} characters"),
        )
            .into_response());
    }
    let private = form.private.is_some();
    let guest_id = guest.id;
    let now = Timestamp::now();
    let added = state
        .db(move |c| data::add_comment(c, event_id, guest_id, &content, private, now))
        .await?;
    if !added {
        return Ok(not_found().await);
    }
    Ok(back_to_event_page(event_id, "#comments"))
}

async fn not_found() -> Response {
    let body = tokio::fs::read_to_string(NOT_FOUND_PAGE)
        .await
        .unwrap_or_else(|_| "<h1>Not found</h1>".into());
    (StatusCode::NOT_FOUND, Html(body)).into_response()
}

/// Internal errors are logged and shown to guests as a generic page, so
/// database or template details never leak.
pub struct WebError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for WebError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        tracing::error!("request failed: {:#}", self.0);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html("<h1>Something went wrong</h1><p>Please try again in a bit.</p>"),
        )
            .into_response()
    }
}
