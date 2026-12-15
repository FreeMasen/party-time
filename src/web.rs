//! The guest-facing site. A guest's only credential is the random token in
//! their invite link; visiting the link stores it in an HttpOnly cookie.

use axum::{
    Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    middleware,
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
        .route("/events/{id}/guests.csv", get(guest_list_csv))
        .route("/feed/{token}", get(feed))
        .route("/calendar/{file}", get(calendar))
        // Only stylesheets are served from disk, so nothing else in
        // `public/` is exposed by accident.
        .nest_service("/css", ServeDir::new("public/css"))
        .fallback(|| async { ErrorPage::not_found() })
        .method_not_allowed_fallback(|| async { ErrorPage::not_found() })
        .layer(middleware::map_response_with_state(state.clone(), render_error_pages))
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
fn unknown_guest(jar: CookieJar) -> Response {
    (jar.remove(Cookie::build(GUEST_COOKIE).path("/")), ErrorPage::not_found()).into_response()
}

async fn home(State(state): State<AppState>, jar: CookieJar) -> Result<Response, WebError> {
    Ok(match current_guest(&state, &jar).await? {
        Some(_) => Redirect::to("/events").into_response(),
        None => unknown_guest(jar),
    })
}

async fn accept_invite(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    let guest = state.db(move |c| data::guest_by_token(c, &token)).await?;
    let Some(guest) = guest else {
        return Ok(unknown_guest(jar));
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
    cancelled: bool,
    /// What changed lately: a cancellation, or a new time or place.
    banner: Option<Banner>,
}

/// The notice at the top of a changed event.
#[derive(Serialize)]
struct Banner {
    /// "cancelled", "moved" or "restored", for styling.
    kind: &'static str,
    /// "Cancelled", "New time", "New place", "New time and place", "Back on".
    headline: String,
    /// "Now Saturday, July 10 at 6:00 PM (was Saturday, July 3)."
    detail: String,
    /// The admin's note, if they left one.
    note: String,
    /// When it changed: "Jul 2".
    changed: String,
}

impl Banner {
    /// The banner for `event`, from its latest changes (see
    /// `data::banner_changes`). Moves and restores stop showing once the
    /// event is over; a cancellation always shows.
    fn for_event(event: &data::Event, changes: &[data::EventChange], over: bool, tz: &TimeZone) -> Option<Banner> {
        let mine = changes.iter().filter(|c| c.event_id == event.id);
        let status = mine.clone().find(|c| c.kind != data::ChangeKind::Edited);
        // Oldest first, so the first one to touch a field holds its original value.
        let moves: Vec<&data::EventChange> = mine.filter(|c| c.kind == data::ChangeKind::Edited).collect();
        let moved = moves.last().copied();
        let changed = |c: &data::EventChange| c.changed_at.to_zoned_datetime(tz.clone()).strftime("%b %-d").to_string();
        if event.cancelled {
            return Some(Banner {
                kind: "cancelled",
                headline: "Cancelled".into(),
                detail: "This party isn't happening.".into(),
                note: status.map(|c| c.note.clone()).unwrap_or_default(),
                changed: status.map(changed).unwrap_or_default(),
            });
        }
        if over {
            return None;
        }
        // Whichever happened last: being restored, or being moved.
        let latest = match (status, moved) {
            (Some(s), Some(m)) => if (s.changed_at, s.id) > (m.changed_at, m.id) { s } else { m },
            (Some(s), None) => s,
            (None, Some(m)) => m,
            (None, None) => return None,
        };
        if latest.kind == data::ChangeKind::Restored {
            return Some(Banner {
                kind: "restored",
                headline: "Back on".into(),
                detail: format!("It was cancelled, but it's happening: {}.", describe_when(event.starts_at, event.ends_at)),
                note: latest.note.clone(),
                changed: changed(latest),
            });
        }
        // Compare with the original plan, across every move so far.
        let orig_start = moves.iter().find_map(|c| c.before.starts_at).unwrap_or(event.starts_at);
        let orig_end = moves.iter().find(|c| c.before.ends_changed).map_or(event.ends_at, |c| c.before.ends_at);
        let orig_location = moves.iter().find_map(|c| c.before.location.clone());
        let time_changed = orig_start != event.starts_at || orig_end != event.ends_at;
        let orig_location = orig_location.filter(|l| *l != event.location);
        let place_changed = orig_location.is_some();
        if !time_changed && !place_changed {
            // Moved and moved back.
            return None;
        }
        let mut detail = Vec::new();
        if time_changed {
            detail.push(format!(
                "Now {} (was {}).",
                describe_when(event.starts_at, event.ends_at),
                describe_when(orig_start, orig_end)
            ));
        }
        if let Some(old) = &orig_location {
            let now_at = if event.location.is_empty() { "no location given".to_string() } else { format!("at {}", event.location) };
            let was = if old.is_empty() { "no location".to_string() } else { old.clone() };
            detail.push(format!("Now {now_at} (was {was})."));
        }
        Some(Banner {
            kind: "moved",
            headline: match (time_changed, place_changed) {
                (true, true) => "New time and place",
                (true, false) => "New time",
                _ => "New place",
            }
            .into(),
            detail: detail.join(" "),
            // The newest explanation anyone gave for a move.
            note: moves.iter().rev().map(|c| c.note.clone()).find(|n| !n.is_empty()).unwrap_or_default(),
            changed: changed(latest),
        })
    }
}

impl InviteView {
    fn new(
        invite: data::GuestInvite,
        viewer_name: &str,
        now: DateTime,
        changes: &[data::EventChange],
        tz: &TimeZone,
    ) -> Self {
        let e = invite.event;
        let over = e.over_at() <= now;
        Self {
            banner: Banner::for_event(&e, changes, over, tz),
            cancelled: e.cancelled,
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

fn invite_views(
    invites: Vec<data::GuestInvite>,
    viewer_name: &str,
    now: DateTime,
    changes: &[data::EventChange],
    tz: &TimeZone,
) -> Vec<InviteView> {
    invites.into_iter().map(|i| InviteView::new(i, viewer_name, now, changes, tz)).collect()
}

/// The banner-worthy changes for a page of invitations.
fn changes_for(c: &duckdb::Connection, invites: &[data::GuestInvite]) -> anyhow::Result<Vec<data::EventChange>> {
    let ids: Vec<i64> = invites.iter().map(|i| i.event.id).collect();
    data::banner_changes(c, &ids)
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
        return Ok(unknown_guest(jar));
    };
    let now = state.now();
    let cutoff = recent_cutoff(&now)?;
    let guest_id = guest.id;
    let (recent, has_past, changes) = state
        .db(move |c| {
            let recent = data::recent_invitations(c, guest_id, cutoff)?;
            // A zero-size page still reports whether any past events exist.
            let has_past = data::past_invitations(c, guest_id, cutoff, 0, 0)?.has_more;
            let changes = changes_for(c, &recent)?;
            Ok((recent, has_past, changes))
        })
        .await?;
    // Upcoming events go first, soonest first. Events that ended this week
    // start the "past" section, newest first, so they line up with the
    // lazily loaded older ones that follow.
    let (mut ended, upcoming): (Vec<_>, Vec<_>) = invite_views(recent, &guest.name, now.datetime(), &changes, &state.tz)
        .into_iter()
        .partition(|i| i.over);
    ended.sort_by(|a, b| b.over_at.cmp(&a.over_at).then(b.id.cmp(&a.id)));
    render(
        &state,
        "events.html",
        minijinja::context! {
            guest => Serde(&guest),
            upcoming => Serde(upcoming),
            recently_ended => Serde(ended),
            has_older => has_past,
            feed_url => state.feed_link(&guest.feed_token),
            calendar_url => state.calendar_link(&guest.feed_token),
        },
    )
}

/// How many entries a guest's Atom feed holds: the newest invitations and
/// comments combined.
const FEED_ENTRIES: u32 = 50;

/// An Atom `<entry>` as feed.xml sees it. `updated` is RFC 3339.
#[derive(Serialize)]
struct FeedEntry {
    id: String,
    title: String,
    updated: String,
    #[serde(skip)]
    sort_key: Timestamp,
    link: String,
    author: String,
    summary: Option<String>,
    content: Option<String>,
}

/// The guest's Atom feed: their invitations and the comments they can see,
/// newest first. The URL's token is the read-only `feed_token`, since feed
/// readers can't send the guest cookie. Entry links point at event pages
/// *without* any token, so opening one still needs the cookie or invite
/// link.
async fn feed(State(state): State<AppState>, Path(token): Path<String>) -> Result<Response, WebError> {
    let found = state
        .db(move |c| {
            let Some(guest) = data::guest_by_feed_token(c, &token)? else {
                return Ok(None);
            };
            let invites = data::feed_invitations(c, guest.id, FEED_ENTRIES)?;
            let comments = data::feed_comments(c, guest.id, FEED_ENTRIES)?;
            let changes = data::feed_changes(c, guest.id, FEED_ENTRIES)?;
            Ok(Some((guest, invites, comments, changes)))
        })
        .await?;
    let Some((guest, invites, comments, changes)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };

    let base = &state.public_url;
    let tag = tag_prefix(base);
    let mut entries: Vec<FeedEntry> = Vec::with_capacity(invites.len() + comments.len());
    for invite in invites {
        let e = invite.event;
        let hosts = describe_hosts(&e.hosts, &guest.name, invite.is_host);
        let mut summary = describe_when(e.starts_at, e.ends_at);
        if !e.location.is_empty() {
            summary += &format!(" at {}", e.location);
        }
        summary += &format!(". Hosted by {hosts}.");
        if e.cancelled {
            summary = format!("Cancelled. {summary}");
        }
        entries.push(FeedEntry {
            id: format!("{tag}:invite:{}:{}", e.id, guest.id),
            title: if invite.is_host {
                format!("You're hosting: {}", e.title)
            } else {
                format!("You're invited: {}", e.title)
            },
            updated: invite.invited_at.to_string(),
            sort_key: invite.invited_at,
            link: format!("{base}/events/{}", e.id),
            author: e.hosts.join(", "),
            summary: Some(summary),
            content: None,
        });
    }
    for fc in comments {
        let c = fc.comment;
        let who = if c.guest_id == guest.id { "You".to_string() } else { c.author.clone() };
        let private = if c.private { " (private)" } else { "" };
        entries.push(FeedEntry {
            id: format!("{tag}:comment:{}", c.id),
            title: format!("{who} commented on {}{private}", fc.event_title),
            updated: c.created_at.to_string(),
            sort_key: c.created_at,
            link: format!("{base}/events/{}#comments", c.event_id),
            author: c.author,
            summary: None,
            content: Some(c.content),
        });
    }
    for (change, event) in changes {
        let (title, summary) = describe_change(&change, &event);
        entries.push(FeedEntry {
            id: format!("{tag}:change:{}", change.id),
            title,
            updated: change.changed_at.to_string(),
            sort_key: change.changed_at,
            link: format!("{base}/events/{}", event.id),
            author: event.hosts.join(", "),
            summary: Some(summary),
            content: None,
        });
    }
    entries.sort_by(|a, b| b.sort_key.cmp(&a.sort_key));
    entries.truncate(FEED_ENTRIES as usize);
    let updated = entries.first().map(|e| e.sort_key).unwrap_or_else(crate::clock::now);

    let xml = state.templates.get_template("feed.xml")?.render(minijinja::context! {
        id => format!("{tag}:feed:{}", guest.id),
        title => format!("Party Party Party: {}'s invitations", guest.name),
        updated => updated.to_string(),
        self_url => state.feed_link(&guest.feed_token),
        site_url => format!("{base}/events"),
        entries => Serde(entries),
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/atom+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        xml,
    )
        .into_response())
}

/// A feed entry's title and summary for one change to an event. Unlike the
/// banner this describes the change itself, so it reads right even after
/// later edits.
fn describe_change(change: &data::EventChange, event: &data::Event) -> (String, String) {
    let note = if change.note.is_empty() { String::new() } else { format!(" \u{201c}{}\u{201d}", change.note) };
    match change.kind {
        data::ChangeKind::Cancelled => (format!("Cancelled: {}", event.title), format!("This party is off.{note}")),
        data::ChangeKind::Restored => (
            format!("Back on: {}", event.title),
            format!("It's happening after all: {}.{note}", describe_when(event.starts_at, event.ends_at)),
        ),
        data::ChangeKind::Edited => {
            let b = &change.before;
            let mut what = Vec::new();
            if b.starts_at.is_some() || b.ends_changed {
                let old_end = if b.ends_changed { b.ends_at } else { event.ends_at };
                what.push(format!("Was {}.", describe_when(b.starts_at.unwrap_or(event.starts_at), old_end)));
            }
            if let Some(old) = &b.location {
                what.push(if old.is_empty() { "No location before.".to_string() } else { format!("Was at {old}.") });
            }
            if let Some(old) = &b.title {
                what.push(format!("Renamed from {old}."));
            }
            if b.description_changed {
                what.push("The description changed.".to_string());
            }
            let headline = match (b.starts_at.is_some() || b.ends_changed, b.location.is_some()) {
                (true, true) => "New time and place",
                (true, false) => "New time",
                (false, true) => "New place",
                _ => "Updated",
            };
            let mut now = describe_when(event.starts_at, event.ends_at);
            if !event.location.is_empty() {
                now += &format!(" at {}", event.location);
            }
            (format!("{headline}: {}", event.title), format!("Now {now}. {}{note}", what.join(" ")))
        }
    }
}

/// The guest's calendar subscription: every party they're invited to or
/// hosting, as iCalendar. Keyed by the read-only feed token (calendar apps
/// can't send the cookie either); the URL ends in `.ics`, which some apps
/// insist on. Event links carry no token.
async fn calendar(State(state): State<AppState>, Path(file): Path<String>) -> Result<Response, WebError> {
    let Some(token) = file.strip_suffix(".ics") else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let token = token.to_string();
    let found = state
        .db(move |c| {
            let Some(guest) = data::guest_by_feed_token(c, &token)? else {
                return Ok(None);
            };
            let invites = data::calendar_invitations(c, guest.id)?;
            Ok(Some((guest, invites)))
        })
        .await?;
    let Some((guest, invites)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let base = &state.public_url;
    let entries = invites
        .iter()
        .map(|i| crate::ical::CalendarEntry {
            event: &i.event,
            response: i.response.as_deref(),
            is_host: i.is_host,
            hosts: describe_hosts(&i.event.hosts, &guest.name, i.is_host),
            sequence: i.changes,
            last_modified: i.last_change.or(i.invited_at).unwrap_or_else(crate::clock::now),
            url: format!("{base}/events/{}", i.event.id),
        })
        .collect();
    let ics = crate::ical::Calendar {
        name: "Party Party Party",
        uid_domain: &host_name(base),
        tz: &state.tz,
        now: crate::clock::now(),
        entries,
    }
    .render();
    Ok((
        [
            (header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        ics,
    )
        .into_response())
}

/// The host part of the public URL, e.g. "party.example.com".
fn host_name(public_url: &str) -> String {
    public_url
        .split("://")
        .nth(1)
        .unwrap_or(public_url)
        .split(['/', ':'])
        .next()
        .unwrap_or("localhost")
        .to_string()
}

/// The start of this site's Atom IDs: a `tag:` URI (RFC 4151) on the site's
/// host, so IDs stay the same when a guest's feed token is rotated.
fn tag_prefix(public_url: &str) -> String {
    format!("tag:{},2026", host_name(public_url))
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
        return Ok(unknown_guest(jar));
    };
    let now = state.now();
    let cutoff = recent_cutoff(&now)?;
    let guest_id = guest.id;
    let page = state
        .db(move |c| {
            let page = data::past_invitations(c, guest_id, cutoff, q.offset, PAST_PAGE_SIZE)?;
            let changes = changes_for(c, &page.invites)?;
            Ok((page, changes))
        })
        .await?;
    let (page, changes) = page;
    let next_offset = page.has_more.then(|| q.offset + PAST_PAGE_SIZE);
    render(
        &state,
        "past_events.html",
        minijinja::context! {
            invites => Serde(invite_views(page.invites, &guest.name, now.datetime(), &changes, &state.tz)),
            next_offset => next_offset,
        },
    )
}

/// One event's page: the details, the rendered description and the
/// comments this guest may see. Only for invited guests.
async fn event_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let found = state
        .db(move |c| {
            let Some(invite) = data::guest_invitation(c, guest_id, event_id)? else {
                return Ok(None);
            };
            let comments = data::comments_visible_to(c, guest_id, &[event_id])?;
            // Only hosts see who else is invited and how they answered.
            let guest_list = if invite.is_host { data::rsvps_for_event(c, event_id)? } else { Vec::new() };
            let changes = data::banner_changes(c, &[event_id])?;
            Ok(Some((invite, comments, guest_list, changes)))
        })
        .await?;
    let Some((invite, comments, guest_list, changes)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let now = state.now();
    let description_html = render_markdown(&invite.event.description);
    let comments: Vec<CommentView> = comments
        .into_iter()
        .map(|c| CommentView::new(c, guest_id, &state.tz))
        .collect();
    render(
        &state,
        "event.html",
        minijinja::context! {
            guest => Serde(&guest),
            invite => Serde(InviteView::new(invite, &guest.name, now.datetime(), &changes, &state.tz)),
            description_html => minijinja::Value::from_safe_string(description_html),
            comments => Serde(comments),
            guest_list => Serde(GuestListView::new(&guest_list, guest_id, &state.tz)),
        },
    )
}

/// The host's view of who's invited, grouped by answer.
#[derive(Serialize)]
struct GuestListView {
    rows: Vec<GuestListRow>,
    no_reply: usize,
}

#[derive(Serialize)]
struct GuestListRow {
    name: String,
    /// "yes", "maybe", "no" or "" for no reply.
    response: String,
    is_host: bool,
    is_you: bool,
    responded: String,
}

impl GuestListView {
    fn new(rows: &[data::Rsvp], viewer_id: i64, tz: &jiff::tz::TimeZone) -> Self {
        let order = |r: &data::Rsvp| match r.response.as_deref() {
            Some("yes") => 0,
            Some("maybe") => 1,
            None => 2,
            _ => 3,
        };
        let mut sorted: Vec<&data::Rsvp> = rows.iter().collect();
        sorted.sort_by_key(|r| (order(r), !r.is_host, r.guest.name.to_lowercase()));
        GuestListView {
            no_reply: rows.iter().filter(|r| r.response.is_none()).count(),
            rows: sorted
                .into_iter()
                .map(|r| GuestListRow {
                    name: r.guest.name.clone(),
                    response: r.response.clone().unwrap_or_default(),
                    is_host: r.is_host,
                    is_you: r.guest.id == viewer_id,
                    responded: r
                        .responded_at
                        .filter(|_| r.response.is_some())
                        .map(|t| t.to_zoned_datetime(tz.clone()).strftime("%b %-d").to_string())
                        .unwrap_or_default(),
                })
                .collect(),
        }
    }
}

/// The event's guest list as a CSV download, for its hosts only (anyone
/// else gets the same 404 as for an event they aren't invited to).
async fn guest_list_csv(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let found = state
        .db(move |c| {
            Ok(match data::guest_invitation(c, guest_id, event_id)? {
                Some(invite) if invite.is_host => Some((invite.event, data::rsvps_for_event(c, event_id)?)),
                _ => None,
            })
        })
        .await?;
    let Some((event, rows)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let body = crate::guest_csv::event_guest_list(&rows, &state.tz, crate::guest_csv::Audience::Host);
    let mut resp = crate::admin::csv_download(&crate::guest_csv::file_name(&event), body);
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    Ok(resp)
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
        return Ok(unknown_guest(jar));
    };
    if !data::RESPONSES.contains(&form.response.as_str()) {
        let page = ErrorPage::bad_request("Pick yes, no or maybe.", format!("/events/{event_id}"));
        return Ok(page.into_response());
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
        data::RsvpOutcome::NotInvited => ErrorPage::not_found().into_response(),
        data::RsvpOutcome::EventOver => ErrorPage::event_over(event_id).into_response(),
        data::RsvpOutcome::Cancelled => ErrorPage::event_cancelled(event_id).into_response(),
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
        return Ok(unknown_guest(jar));
    };
    let content = form.content.trim().to_string();
    let back = format!("/events/{event_id}#comments");
    if content.is_empty() {
        return Ok(ErrorPage::bad_request("Comments can't be empty.", back).into_response());
    }
    if content.chars().count() > MAX_COMMENT_CHARS {
        let message = format!("Comments can be at most {MAX_COMMENT_CHARS} characters.");
        return Ok(ErrorPage::bad_request(message, back).into_response());
    }
    let private = form.private.is_some();
    let guest_id = guest.id;
    let now = crate::clock::now();
    let added = state
        .db(move |c| data::add_comment(c, event_id, guest_id, &content, private, now))
        .await?;
    if !added {
        return Ok(ErrorPage::not_found().into_response());
    }
    Ok(back_to_event_page(event_id, "#comments"))
}

/// Renders a full page or fragment template to an HTML response.
fn render(state: &AppState, template: &str, ctx: minijinja::Value) -> Result<Response, WebError> {
    let html = state.templates.get_template(template)?.render(with_site(state, ctx))?;
    Ok(Html(html).into_response())
}

/// Adds the values every page needs to a template's context: base.html's
/// stylesheets, and `cls`, the current framework's classes by role (see
/// `css.rs`). The CSS can change at runtime (`party-time css set`), so it's
/// looked up per render rather than set once as a global.
fn with_site(state: &AppState, ctx: minijinja::Value) -> minijinja::Value {
    let css = state.css();
    minijinja::context! {
        css_url => css.url,
        css_extra => css.extra,
        cls => css.classes,
        css_html_attrs => css.html_attrs,
        css_link_attrs => css.link_attrs,
        ..ctx
    }
}

/// An error shown to the guest as a templated page.
///
/// Handlers return this like any other response. It travels as an empty
/// response carrying the page in its extensions, and `render_error_pages`
/// fills in the body on the way out. That keeps handlers (and `WebError`,
/// which has no access to the templates) simple, and keeps any headers set
/// alongside it, such as clearing a stale cookie.
#[derive(Clone)]
pub struct ErrorPage {
    status: StatusCode,
    template: &'static str,
    title: String,
    message: String,
    /// Where the "go back" link points, with its text.
    back: Option<(String, String)>,
}

impl ErrorPage {
    fn not_found() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            template: "not_found.html",
            title: "Sad Trombone".into(),
            message: String::new(),
            back: None,
        }
    }

    fn bad_request(message: impl Into<String>, back_url: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            template: "error.html",
            title: "That didn't work".into(),
            message: message.into(),
            back: Some((back_url, "Go back".into())),
        }
    }

    fn event_over(event_id: i64) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            template: "error.html",
            title: "That event is already over".into(),
            message: "RSVPs close once an event ends.".into(),
            back: Some((format!("/events/{event_id}"), "Back to the event".into())),
        }
    }

    fn event_cancelled(event_id: i64) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            template: "error.html",
            title: "That party was cancelled".into(),
            message: "There's nothing to RSVP to. The event page has the details.".into(),
            back: Some((format!("/events/{event_id}"), "Back to the event".into())),
        }
    }

    fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            template: "error.html",
            title: "Something went wrong".into(),
            message: "Please try again in a bit.".into(),
            back: Some(("/events".into(), "Back to your events".into())),
        }
    }
}

impl IntoResponse for ErrorPage {
    fn into_response(self) -> Response {
        let mut response = self.status.into_response();
        response.extensions_mut().insert(self);
        response
    }
}

/// Middleware: turns an `ErrorPage` response into its rendered template.
async fn render_error_pages(State(state): State<AppState>, mut response: Response) -> Response {
    let Some(page) = response.extensions_mut().remove::<ErrorPage>() else {
        return response;
    };
    let (back_url, back_label) = page.back.unzip();
    let rendered = state.templates.get_template(page.template).and_then(|t| {
        t.render(with_site(
            &state,
            minijinja::context! {
                title => page.title,
                message => page.message,
                back_url => back_url,
                back_label => back_label,
            },
        ))
    });
    let html = rendered.unwrap_or_else(|e| {
        // Don't fail the error page itself; fall back to the bare status.
        tracing::error!("rendering {} failed: {e:#}", page.template);
        format!("<h1>{}</h1>", page.status)
    });
    *response.body_mut() = Body::from(html);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    response
}

/// Internal errors are logged and shown to guests as the generic error
/// page, so database or template details never leak.
pub struct WebError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for WebError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        tracing::error!("request failed: {:#}", self.0);
        ErrorPage::internal().into_response()
    }
}
