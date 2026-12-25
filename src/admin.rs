//! Host-only JSON API. The server binds it to a loopback address and every
//! request must carry the admin token; the `party-time` CLI is its client.

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use axum_extra::{
    TypedHeader,
    headers::{Authorization, authorization::Bearer},
};
use jiff::civil::DateTime;
use serde::{Deserialize, Serialize};

use crate::{data, push, state::AppState};

// ---- request / response bodies, shared with the CLI client ----

#[derive(Debug, Serialize, Deserialize)]
pub struct NewEvent {
    pub title: String,
    pub starts_at: DateTime,
    #[serde(default)]
    pub ends_at: Option<DateTime>,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub description: String,
    /// How many people each guest may bring; `data::DEFAULT_PLUS_ONES` when
    /// left out.
    #[serde(default)]
    pub plus_one_limit: Option<i64>,
    /// When the host would like answers by.
    #[serde(default)]
    pub rsvp_by: Option<DateTime>,
    /// Guest IDs of the hosts; just the default host when empty.
    #[serde(default)]
    pub host_ids: Vec<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostChangeBody {
    pub guest_id: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetCss {
    /// A preset name or a stylesheet URL.
    pub spec: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CssInfo {
    pub current: crate::css::CssChoice,
    /// (name, URL) for every preset.
    pub presets: Vec<(String, String)>,
}

/// Browser notifications, for `party-time push show` and `push new-key`.
#[derive(Debug, Serialize, Deserialize)]
pub struct PushInfo {
    /// Whether guests can turn them on (`PARTY_PUSH`).
    pub on: bool,
    /// Browsers with them on (signed in), and how many guests those are.
    pub browsers: i64,
    pub guests: i64,
    /// After `new-key`: how many subscriptions the old key took with it.
    #[serde(default)]
    pub dropped: Option<usize>,
}

/// Body of `POST /push/test`.
#[derive(Debug, Serialize, Deserialize)]
pub struct PushTest {
    pub guest: i64,
}

/// What happened to each of the guest's browsers.
#[derive(Debug, Serialize, Deserialize)]
pub struct PushTestResult {
    pub name: String,
    pub delivered: usize,
    /// Unsubscribed or expired: forgotten now.
    pub gone: usize,
    /// The push service's refusals, one per browser.
    pub failed: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NewGuest {
    pub name: String,
    pub email: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GuestSummary {
    pub guest: GuestLink,
    pub invitations: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NewInvite {
    pub event_id: i64,
    pub guest_id: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InviteResult {
    pub guest: GuestLink,
    pub already_invited: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GuestLink {
    pub guest_id: i64,
    pub name: String,
    pub email: Option<String>,
    pub link: String,
    /// Their Atom feed (read-only).
    #[serde(default)]
    pub feed: String,
    /// Their calendar subscription (read-only, same token as the feed).
    #[serde(default)]
    pub calendar: String,
    /// They may create parties on the site.
    #[serde(default)]
    pub can_create_events: bool,
    /// The host who added them on the site, if one did.
    #[serde(default)]
    pub added_by: Option<i64>,
    /// A host-added guest who hasn't opened their (one-time) first link yet.
    #[serde(default)]
    pub link_unclaimed: bool,
}

/// Body of `POST /guests/{id}/edit`. Fields left out stay as they are.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GuestEdit {
    pub name: Option<String>,
    pub email: Option<String>,
    #[serde(default)]
    pub clear_email: bool,
}

/// Body of `POST /email/test`.
#[derive(Debug, Serialize, Deserialize)]
pub struct EmailTest {
    pub to: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EmailTestResult {
    /// How it was sent, e.g. "SMTP smtp.example.com:587 (starttls)".
    pub via: String,
}

/// Body of `POST /guests/merge`.
#[derive(Debug, Serialize, Deserialize)]
pub struct MergeRequest {
    /// The guest who remains.
    pub keep: i64,
    /// The guest folded into `keep` and then deleted.
    pub other: i64,
    /// Only report what would happen.
    pub dry_run: bool,
}

/// What a merge did, or would do.
#[derive(Debug, Serialize, Deserialize)]
pub struct MergeResult {
    pub kept: GuestLink,
    pub removed_id: i64,
    pub removed_name: String,
    pub removed_email: Option<String>,
    pub dry_run: bool,
    pub invitations_moved: usize,
    pub invitations_combined: usize,
    pub comments_moved: usize,
    pub events_moved: usize,
    pub guests_added_moved: usize,
    pub invites_sent_moved: usize,
    pub default_host_moved: bool,
    pub email_moved: bool,
}

/// Body of `POST /guests/{id}/event-creation`.
#[derive(Debug, Serialize, Deserialize)]
pub struct EventCreation {
    pub allowed: bool,
}

/// `GET /guests/host-requests`: whether guests may ask to host (set by
/// `init`, PARTY_HOST_REQUESTS), and who's waiting.
#[derive(Debug, Serialize, Deserialize)]
pub struct HostRequests {
    pub enabled: bool,
    pub requests: Vec<HostRequestRow>,
}

/// One row of `GET /guests/host-requests`.
#[derive(Debug, Serialize, Deserialize)]
pub struct HostRequestRow {
    pub guest_id: i64,
    pub name: String,
    pub email: Option<String>,
    /// When they asked, UTC, e.g. `2027-05-03T14:20:00`.
    pub asked_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RsvpRow {
    pub guest: GuestLink,
    pub response: Option<String>,
    pub is_host: bool,
}

/// Body of `POST /events/{id}/cancel` and `/restore`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ChangeNote {
    #[serde(default)]
    pub note: String,
}

/// What an edit, cancel or restore did, and who to tell about it.
#[derive(Debug, Serialize, Deserialize)]
pub struct EventChangeResult {
    pub event: data::Event,
    /// `None` when an edit changed nothing.
    pub change: Option<data::EventChange>,
    /// Guests (not hosts) who said yes or maybe: the people whose plans it
    /// changes. Nobody is notified except through the site and feeds.
    pub to_tell: Vec<String>,
}

/// Body of `POST /guests/import`: rows parsed from a CSV by the CLI.
#[derive(Debug, Serialize, Deserialize)]
pub struct ImportGuests {
    /// Invite everyone to this event too (hosts where `host` is set).
    pub event_id: Option<i64>,
    pub rows: Vec<data::ImportRow>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImportedRow {
    pub line: u64,
    pub guest: GuestLink,
    pub matched: data::Matched,
    pub invited: data::Invited,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CommentRow {
    #[serde(flatten)]
    pub comment: data::Comment,
    /// `created_at` in the server's time zone, ready to print.
    pub submitted: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
}

/// Body of `POST /clock` (sim-clock builds only).
#[cfg(feature = "sim-clock")]
#[derive(Debug, Deserialize)]
pub struct SetClock {
    /// An RFC 3339 instant, e.g. `2027-03-01T18:00:00Z`.
    pub at: String,
}

/// Moves the clock, then sends any reminders that came due: a simulation
/// can jump a day between the reminder loop's checks.
#[cfg(feature = "sim-clock")]
async fn set_clock(State(state): State<AppState>, Json(body): Json<SetClock>) -> Response {
    match body.at.parse::<jiff::Timestamp>() {
        Ok(at) => {
            crate::clock::set(at);
            if state.mailer.is_some()
                && let Err(e) = crate::notify::send_reminders(&state).await
            {
                tracing::error!("reminders: {e:#}");
            }
            Json(serde_json::json!({ "now": crate::clock::now().to_string() })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

// ---- routes ----

pub fn router(state: AppState) -> Router {
    let router = Router::new();
    #[cfg(feature = "sim-clock")]
    let router = router.route("/clock", post(set_clock));
    router
        .route("/events", get(list_events).post(create_event))
        .route("/events/{id}/rsvps", get(rsvps))
        .route("/events/{id}/edit", post(edit_event))
        .route("/events/{id}/door", post(set_door_code))
        .route("/events/{id}/cancel", post(cancel_event))
        .route("/events/{id}/restore", post(restore_event))
        .route("/events/{id}/comments", get(comments))
        .route("/css", get(get_css).post(set_css))
        .route("/push", get(get_push))
        .route("/push/new-key", post(new_push_key))
        .route("/push/test", post(push_test))
        .route("/snapshot", post(snapshot))
        .route("/events/{id}/hosts", post(add_host))
        .route("/events/{id}/hosts/remove", post(remove_host))
        .route("/guests", get(list_guests).post(create_guest))
        .route("/guests.csv", get(guests_csv))
        .route("/guests/import", post(import_guests))
        .route("/events/{id}/guests.csv", get(event_guests_csv))
        .route("/invites", post(invite))
        .route("/guests/{id}/rotate-link", post(rotate_link))
        .route("/guests/{id}/event-creation", post(set_event_creation))
        .route("/guests/host-requests", get(list_host_requests))
        .route("/guests/{id}/deny-host", post(deny_host))
        .route("/guests/{id}/edit", post(edit_guest))
        .route("/guests/merge", post(merge_guests))
        .route("/email/test", post(email_test))
        .layer(middleware::from_fn_with_state(state.clone(), require_admin))
        .with_state(state)
}

async fn require_admin(
    State(state): State<AppState>,
    auth: Option<TypedHeader<Authorization<Bearer>>>,
    req: Request,
    next: Next,
) -> Response {
    match auth {
        Some(TypedHeader(Authorization(bearer)))
            if constant_time_eq(bearer.token().as_bytes(), state.admin_token.as_bytes()) =>
        {
            next.run(req).await
        }
        _ => {
            ApiError::new(StatusCode::UNAUTHORIZED, "missing or wrong admin token").into_response()
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn create_event(
    State(state): State<AppState>,
    Json(new): Json<NewEvent>,
) -> Result<Json<data::Event>, ApiError> {
    let title = new.title.trim().to_string();
    if title.is_empty() {
        return Err(ApiError::bad_request("title can't be empty"));
    }
    if new.ends_at.is_some_and(|end| end <= new.starts_at) {
        return Err(ApiError::bad_request(
            "the end time must be after the start time",
        ));
    }
    let outcome = state
        .db(move |c| {
            data::create_event(
                c,
                data::NewEventRow {
                    title: &title,
                    starts_at: new.starts_at,
                    ends_at: new.ends_at,
                    location: new.location.trim(),
                    description: new.description.trim(),
                    plus_one_limit: new.plus_one_limit.unwrap_or(data::DEFAULT_PLUS_ONES),
                    rsvp_by: new.rsvp_by,
                    host_ids: &new.host_ids,
                    created_by: None,
                },
            )
        })
        .await?;
    match outcome {
        data::CreateEvent::Created(event) => Ok(Json(event)),
        data::CreateEvent::NoSuchHost(id) => Err(ApiError::not_found(format!(
            "no guest with id {id} to host it"
        ))),
        // The server refuses to start before `init`, so this means the
        // settings row was removed out from under it.
        data::CreateEvent::NoDefaultHost => Err(ApiError::new(
            StatusCode::CONFLICT,
            "no default host is set; pass --host or run `party-time init`",
        )),
    }
}

async fn edit_event(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
    Json(edit): Json<data::EventEdit>,
) -> Result<Json<EventChangeResult>, ApiError> {
    let edit = data::EventEdit {
        title: edit.title.map(|t| t.trim().to_string()),
        location: edit.location.map(|l| l.trim().to_string()),
        description: edit.description.map(|d| d.trim().to_string()),
        ..edit
    };
    let outcome = state
        .db(move |c| data::edit_event(c, event_id, &edit))
        .await?;
    match outcome {
        data::EditOutcome::Edited(event, change) => {
            if let Some(change) = &change {
                crate::notify::changed(&state, event.clone(), change.clone(), None);
            }
            let to_tell = if change.as_ref().is_some_and(|c| c.before.moved()) {
                to_tell(&state, event_id).await?
            } else {
                Vec::new()
            };
            Ok(Json(EventChangeResult {
                event,
                change,
                to_tell,
            }))
        }
        data::EditOutcome::NoSuchEvent => {
            Err(ApiError::not_found(format!("no event with id {event_id}")))
        }
        data::EditOutcome::Invalid(msg) => Err(ApiError::bad_request(msg)),
    }
}

/// Sets a party's door code, or says none is needed (an empty code and
/// `none_needed: false` clears both). Returns what's saved.
async fn set_door_code(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
    Json(door): Json<data::DoorCode>,
) -> Result<Json<data::DoorCode>, ApiError> {
    let saved = state
        .db(move |c| {
            if data::get_event(c, event_id)?.is_none() {
                return Ok(None);
            }
            data::set_event_secret(c, event_id, &door.code, door.none_needed)?;
            Ok(Some(data::event_secret(c, event_id)?))
        })
        .await?;
    saved
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no event with id {event_id}")))
}

async fn cancel_event(
    state: State<AppState>,
    path: Path<i64>,
    body: Json<ChangeNote>,
) -> Result<Json<EventChangeResult>, ApiError> {
    set_cancelled(state, path, body, true).await
}

async fn restore_event(
    state: State<AppState>,
    path: Path<i64>,
    body: Json<ChangeNote>,
) -> Result<Json<EventChangeResult>, ApiError> {
    set_cancelled(state, path, body, false).await
}

async fn set_cancelled(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
    Json(body): Json<ChangeNote>,
    cancel: bool,
) -> Result<Json<EventChangeResult>, ApiError> {
    let outcome = state
        .db(move |c| data::set_cancelled(c, event_id, cancel, &body.note))
        .await?;
    match outcome {
        data::CancelOutcome::Done(event, change) => {
            crate::notify::changed(&state, event.clone(), change.clone(), None);
            let to_tell = to_tell(&state, event_id).await?;
            Ok(Json(EventChangeResult {
                event,
                change: Some(change),
                to_tell,
            }))
        }
        data::CancelOutcome::NoSuchEvent => {
            Err(ApiError::not_found(format!("no event with id {event_id}")))
        }
        data::CancelOutcome::AlreadyThatWay(event) => Err(ApiError::new(
            StatusCode::CONFLICT,
            if cancel {
                format!("event {event_id} ({}) is already cancelled", event.title)
            } else {
                format!("event {event_id} ({}) isn't cancelled", event.title)
            },
        )),
    }
}

/// Names of the non-host guests who said yes or maybe.
async fn to_tell(state: &AppState, event_id: i64) -> Result<Vec<String>, ApiError> {
    let rsvps = state
        .db(move |c| data::rsvps_for_event(c, event_id))
        .await?;
    Ok(rsvps
        .into_iter()
        .filter(|r| !r.is_host && matches!(r.response.as_deref(), Some("yes" | "maybe")))
        .map(|r| r.guest.name)
        .collect())
}

async fn list_events(State(state): State<AppState>) -> Result<Json<Vec<data::Event>>, ApiError> {
    Ok(Json(state.db(data::list_events).await?))
}

async fn create_guest(
    State(state): State<AppState>,
    Json(new): Json<NewGuest>,
) -> Result<Json<GuestLink>, ApiError> {
    let name = new.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("name can't be empty"));
    }
    let email = new
        .email
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty());
    match state
        .db(move |c| data::create_guest(c, &name, email.as_deref()))
        .await?
    {
        data::CreateGuest::Created(guest) => Ok(Json(guest_link(&state, guest))),
        data::CreateGuest::EmailTaken(existing) => Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "{} is already guest {} ({}); invite them with --guest {}",
                existing.email.as_deref().unwrap_or_default(),
                existing.id,
                existing.name,
                existing.id
            ),
        )),
    }
}

async fn list_guests(State(state): State<AppState>) -> Result<Json<Vec<GuestSummary>>, ApiError> {
    let guests = state.db(data::list_guests).await?;
    Ok(Json(
        guests
            .into_iter()
            .map(|(g, invitations)| GuestSummary {
                guest: guest_link(&state, g),
                invitations,
            })
            .collect(),
    ))
}

async fn invite(
    State(state): State<AppState>,
    Json(new): Json<NewInvite>,
) -> Result<Json<InviteResult>, ApiError> {
    let NewInvite { event_id, guest_id } = new;
    let (guest, already_invited) = match state
        .db(move |c| data::invite(c, event_id, guest_id))
        .await?
    {
        data::InviteOutcome::Invited(g) => (g, false),
        data::InviteOutcome::AlreadyInvited(g) => (g, true),
        data::InviteOutcome::NoSuchEvent => {
            return Err(ApiError::not_found(format!("no event with id {event_id}")));
        }
        data::InviteOutcome::NoSuchGuest => {
            return Err(ApiError::not_found(format!(
                "no guest with id {guest_id}; create one with `party-time guest add`"
            )));
        }
    };
    if !already_invited {
        crate::notify::invited(&state, event_id, vec![guest.id], None, None);
    }
    Ok(Json(InviteResult {
        guest: guest_link(&state, guest),
        already_invited,
    }))
}

async fn rsvps(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
) -> Result<Json<Vec<RsvpRow>>, ApiError> {
    let found = state
        .db(move |c| {
            Ok(match data::get_event(c, event_id)? {
                Some(_) => Some(data::rsvps_for_event(c, event_id)?),
                None => None,
            })
        })
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no event with id {event_id}")))?;
    Ok(Json(
        found
            .into_iter()
            .map(|r| RsvpRow {
                guest: guest_link(&state, r.guest),
                response: r.response,
                is_host: r.is_host,
            })
            .collect(),
    ))
}

/// Every guest as CSV, with emails and invite links.
async fn guests_csv(State(state): State<AppState>) -> Result<Response, ApiError> {
    let guests = state.db(data::list_guests).await?;
    let link = |g: &data::Guest| state.invite_link(&g.token);
    Ok(csv_download(
        "guests.csv",
        crate::guest_csv::all_guests(&guests, &link),
    ))
}

/// An event's guest list as CSV, with emails and invite links.
async fn event_guests_csv(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
) -> Result<Response, ApiError> {
    let found = state
        .db(move |c| {
            Ok(match data::get_event(c, event_id)? {
                Some(e) => Some((e, data::rsvps_for_event(c, event_id)?)),
                None => None,
            })
        })
        .await?;
    let (event, rows) =
        found.ok_or_else(|| ApiError::not_found(format!("no event with id {event_id}")))?;
    let link = |g: &data::Guest| state.invite_link(&g.token);
    let body = crate::guest_csv::event_guest_list(
        &rows,
        &state.tz,
        crate::guest_csv::Audience::Admin { link: &link },
    );
    Ok(csv_download(&crate::guest_csv::file_name(&event), body))
}

pub fn csv_download(file_name: &str, body: String) -> Response {
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/csv; charset=utf-8".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file_name}\""),
            ),
        ],
        body,
    )
        .into_response()
}

async fn import_guests(
    State(state): State<AppState>,
    Json(body): Json<ImportGuests>,
) -> Result<Json<Vec<ImportedRow>>, ApiError> {
    if body.rows.is_empty() {
        return Err(ApiError::bad_request("no guests to import"));
    }
    let event_id = body.event_id;
    let outcome = state
        .db(move |c| data::import_guests(c, event_id, &body.rows))
        .await?;
    match outcome {
        data::ImportOutcome::Done(rows) => Ok(Json({
            if let Some(event_id) = event_id {
                let invited = rows
                    .iter()
                    .filter(|r| matches!(r.invited, data::Invited::Invited))
                    .map(|r| r.guest.id);
                crate::notify::invited(&state, event_id, invited.collect(), None, None);
            }
            rows.into_iter()
                .map(|r| ImportedRow {
                    line: r.line,
                    guest: guest_link(&state, r.guest),
                    matched: r.matched,
                    invited: r.invited,
                })
                .collect::<Vec<_>>()
        })),
        data::ImportOutcome::NoSuchEvent => Err(ApiError::not_found(format!(
            "no event with id {}",
            event_id.unwrap_or_default()
        ))),
        data::ImportOutcome::Rejected(msg) => Err(ApiError::bad_request(format!(
            "{msg} (nothing was imported)"
        ))),
    }
}

/// Every comment on an event, private ones included.
async fn comments(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
) -> Result<Json<Vec<CommentRow>>, ApiError> {
    let found = state
        .db(move |c| {
            Ok(match data::get_event(c, event_id)? {
                Some(_) => Some(data::comments_for_event(c, event_id)?),
                None => None,
            })
        })
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no event with id {event_id}")))?;
    Ok(Json(
        found
            .into_iter()
            .map(|comment| CommentRow {
                submitted: comment
                    .created_at
                    .to_zoned_datetime(state.tz.clone())
                    .strftime("%Y-%m-%d %H:%M")
                    .to_string(),
                comment,
            })
            .collect(),
    ))
}

/// A `.tar.xz` backup of the database, made while the server keeps running.
async fn snapshot(State(state): State<AppState>) -> Result<Response, ApiError> {
    let snap = state.snapshot().await?;
    tracing::info!("snapshot {} ({} bytes)", snap.file_name, snap.archive.len());
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/x-xz".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", snap.file_name),
            ),
        ],
        snap.archive,
    )
        .into_response())
}

fn css_info(state: &AppState) -> CssInfo {
    CssInfo {
        current: state.css(),
        presets: crate::css::PRESETS
            .iter()
            .map(|p| (p.name.to_string(), p.url.to_string()))
            .collect(),
    }
}

async fn get_css(State(state): State<AppState>) -> Json<CssInfo> {
    Json(css_info(&state))
}

/// Switches the site's CSS framework. Pages pick it up on their next load.
async fn set_css(
    State(state): State<AppState>,
    Json(body): Json<SetCss>,
) -> Result<Json<CssInfo>, ApiError> {
    let choice = crate::css::CssChoice::new(&body.spec)
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    state.set_css(choice).await?;
    Ok(Json(css_info(&state)))
}

async fn push_info(state: &AppState, dropped: Option<usize>) -> anyhow::Result<PushInfo> {
    let (browsers, guests) = state.db(|c| data::push_totals(c)).await?;
    Ok(PushInfo {
        on: state.push_on(),
        browsers,
        guests,
        dropped,
    })
}

async fn get_push(State(state): State<AppState>) -> Result<Json<PushInfo>, ApiError> {
    Ok(Json(push_info(&state, None).await?))
}

/// Replaces the site's key for browser notifications (see
/// `AppState::new_push_key`).
async fn new_push_key(State(state): State<AppState>) -> Result<Json<PushInfo>, ApiError> {
    let dropped = state.new_push_key().await?;
    tracing::info!("new key for browser notifications; dropped {dropped} subscriptions");
    Ok(Json(push_info(&state, Some(dropped)).await?))
}

/// Sends a test notification to every browser a guest has them on in, and
/// waits to say how each went.
async fn push_test(
    State(state): State<AppState>,
    Json(req): Json<PushTest>,
) -> Result<Json<PushTestResult>, ApiError> {
    let Some(vapid) = state.push() else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "browser notifications are off; turn them on with `sudo party-time init` (or PARTY_PUSH in party-time.env) and restart",
        ));
    };
    let id = req.guest;
    let Some(guest) = state.db(move |c| data::get_guest(c, id)).await? else {
        return Err(ApiError::not_found(format!("no guest with id {id}")));
    };
    let subs = state
        .db(move |c| data::push_subscriptions(c, &[id]))
        .await?;
    if subs.is_empty() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "{} has no browser with notifications on (they turn them on in \"Your link and settings\")",
                guest.name
            ),
        ));
    }
    let site = state.site_name();
    let msg = push::Message::new(
        format!("Test from {site}"),
        "If you can see this, browser notifications work.",
        "/me".to_string(),
        "test".to_string(),
    );
    let mut result = PushTestResult {
        name: guest.name,
        delivered: 0,
        gone: 0,
        failed: Vec::new(),
    };
    for (_, sub) in subs {
        let (vapid, msg) = (vapid.clone(), msg.clone());
        let endpoint = sub.endpoint.clone();
        let sent = tokio::task::spawn_blocking(move || push::send(&vapid, &sub, &msg))
            .await
            .map_err(anyhow::Error::from)?;
        match sent {
            Ok(push::Sent::Delivered) => result.delivered += 1,
            Ok(push::Sent::Gone) => {
                result.gone += 1;
                state
                    .db(move |c| data::delete_push_subscription(c, &endpoint, None))
                    .await?;
            }
            Err(e) => result.failed.push(format!("{e:#}")),
        }
    }
    Ok(Json(result))
}

async fn add_host(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
    Json(body): Json<HostChangeBody>,
) -> Result<Json<GuestLink>, ApiError> {
    let guest_id = body.guest_id;
    let change = state
        .db(move |c| data::add_host(c, event_id, guest_id))
        .await?;
    host_change_response(&state, change, event_id, guest_id)
}

async fn remove_host(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
    Json(body): Json<HostChangeBody>,
) -> Result<Json<GuestLink>, ApiError> {
    let guest_id = body.guest_id;
    let change = state
        .db(move |c| data::remove_host(c, event_id, guest_id))
        .await?;
    host_change_response(&state, change, event_id, guest_id)
}

fn host_change_response(
    state: &AppState,
    change: data::HostChange,
    event_id: i64,
    guest_id: i64,
) -> Result<Json<GuestLink>, ApiError> {
    match change {
        data::HostChange::Done(g) => Ok(Json(guest_link(state, g))),
        data::HostChange::NoSuchEvent => {
            Err(ApiError::not_found(format!("no event with id {event_id}")))
        }
        data::HostChange::NoSuchGuest => {
            Err(ApiError::not_found(format!("no guest with id {guest_id}")))
        }
        data::HostChange::LastHost(g) => Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "{} is the only host of event {event_id}; add another host first",
                g.name
            ),
        )),
        data::HostChange::NotAHost(g) => Err(ApiError::bad_request(format!(
            "{} isn't a host of event {event_id}",
            g.name
        ))),
    }
}

/// `POST /guests/{id}/rotate-link[?feed=true]`.
#[derive(Debug, Default, Deserialize)]
struct RotateQuery {
    #[serde(default)]
    feed: bool,
    /// Leave the browsers they're signed in on alone: for sending a fresh
    /// link to someone whose link expired.
    #[serde(default)]
    keep_sessions: bool,
}

/// A new link for the guest; with `?feed=true`, new feed/calendar
/// addresses too (otherwise their subscriptions keep working).
async fn rotate_link(
    State(state): State<AppState>,
    Path(guest_id): Path<i64>,
    Query(q): Query<RotateQuery>,
) -> Result<Json<GuestLink>, ApiError> {
    let guest = state
        .db(move |c| data::rotate_token(c, guest_id, q.feed, q.keep_sessions))
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no guest with id {guest_id}")))?;
    Ok(Json(guest_link(&state, guest)))
}

fn guest_link(state: &AppState, g: data::Guest) -> GuestLink {
    GuestLink {
        link: state.invite_link(&g.token),
        feed: state.feed_link(&g.feed_token),
        calendar: state.calendar_link(&g.calendar_token),
        can_create_events: g.can_create_events,
        added_by: g.added_by,
        link_unclaimed: g.needs_claim(),
        guest_id: g.id,
        name: g.name,
        email: g.email,
    }
}

/// Lets a guest create parties on the site, or stops them.
async fn set_event_creation(
    State(state): State<AppState>,
    Path(guest_id): Path<i64>,
    Json(body): Json<EventCreation>,
) -> Result<Json<GuestLink>, ApiError> {
    let guest = state
        .db(move |c| data::set_can_create_events(c, guest_id, body.allowed))
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no guest with id {guest_id}")))?;
    Ok(Json(guest_link(&state, guest)))
}

/// Guests waiting on an answer to their request to host.
async fn list_host_requests(State(state): State<AppState>) -> Result<Json<HostRequests>, ApiError> {
    let rows = state.db(|c| data::host_requests(c)).await?;
    Ok(Json(HostRequests {
        enabled: state.host_requests,
        requests: rows
            .into_iter()
            .map(|(g, when)| HostRequestRow {
                guest_id: g.id,
                name: g.name,
                email: g.email,
                asked_at: when.to_string(),
            })
            .collect(),
    }))
}

/// Says no to a guest's request to host; they may ask again.
async fn deny_host(
    State(state): State<AppState>,
    Path(guest_id): Path<i64>,
) -> Result<Json<GuestLink>, ApiError> {
    let guest = state
        .db(move |c| data::deny_host(c, guest_id))
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no guest with id {guest_id}")))?;
    Ok(Json(guest_link(&state, guest)))
}

/// Changes a guest's name or email.
async fn edit_guest(
    State(state): State<AppState>,
    Path(guest_id): Path<i64>,
    Json(edit): Json<GuestEdit>,
) -> Result<Json<GuestLink>, ApiError> {
    let name = match edit.name.map(|n| n.trim().to_string()) {
        Some(n) if n.is_empty() => return Err(ApiError::bad_request("name can't be empty")),
        other => other,
    };
    let email = match (edit.email, edit.clear_email) {
        (Some(_), true) => {
            return Err(ApiError::bad_request("give an email or clear it, not both"));
        }
        (None, true) => Some(None),
        (Some(e), false) => match data::normalize_email(&e) {
            Ok(Some(e)) => Some(Some(e)),
            Ok(None) => {
                return Err(ApiError::bad_request(
                    "the email is empty; to remove it, clear it instead",
                ));
            }
            Err(msg) => return Err(ApiError::bad_request(msg)),
        },
        (None, false) => None,
    };
    if name.is_none() && email.is_none() {
        return Err(ApiError::bad_request(
            "nothing to change: give a name or an email",
        ));
    }
    let outcome = state
        .db(move |c| {
            data::update_guest(
                c,
                guest_id,
                name.as_deref(),
                email.as_ref().map(|e| e.as_deref()),
            )
        })
        .await?;
    match outcome {
        data::UpdateGuest::Updated(g) => Ok(Json(guest_link(&state, g))),
        data::UpdateGuest::NotFound => {
            Err(ApiError::not_found(format!("no guest with id {guest_id}")))
        }
        data::UpdateGuest::EmailTaken(other) => Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "{} already belongs to guest {} ({}). If they're the same person, combine them with \
                 `party-time guest merge {guest_id} {}`",
                other.email.as_deref().unwrap_or_default(),
                other.id,
                other.name,
                other.id
            ),
        )),
    }
}

/// Sends a test email with the server's settings.
async fn email_test(
    State(state): State<AppState>,
    Json(req): Json<EmailTest>,
) -> Result<Json<EmailTestResult>, ApiError> {
    let Some(mailer) = state.mailer.clone() else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "outgoing email is off; turn it on with `sudo party-time init` (or PARTY_EMAIL in party-time.env) and restart",
        ));
    };
    let site = state.site_name();
    let body = format!(
        "This is a test from {site}. If you're reading it, outgoing email works.\n\nSent via {}.\n",
        mailer.describe()
    );
    mailer
        .send(&req.to, &format!("Test email from {site}"), body)
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    Ok(Json(EmailTestResult {
        via: mailer.describe().to_string(),
    }))
}

/// Folds one guest into another.
async fn merge_guests(
    State(state): State<AppState>,
    Json(req): Json<MergeRequest>,
) -> Result<Json<MergeResult>, ApiError> {
    let (keep, other, dry_run) = (req.keep, req.other, req.dry_run);
    match state
        .db(move |c| data::merge_guests(c, keep, other, dry_run))
        .await?
    {
        data::MergeGuests::SameGuest => Err(ApiError::bad_request("those are the same guest")),
        data::MergeGuests::NotFound(id) => {
            Err(ApiError::not_found(format!("no guest with id {id}")))
        }
        data::MergeGuests::Merged(m) => {
            if !dry_run {
                tracing::info!(
                    "merged guest {} ({}) into guest {}",
                    m.removed.id,
                    m.removed.name,
                    m.kept.id
                );
            }
            Ok(Json(MergeResult {
                removed_id: m.removed.id,
                removed_name: m.removed.name,
                removed_email: m.removed.email,
                kept: guest_link(&state, m.kept),
                dry_run,
                invitations_moved: m.invitations_moved,
                invitations_combined: m.invitations_combined,
                comments_moved: m.comments_moved,
                events_moved: m.events_moved,
                guests_added_moved: m.guests_added_moved,
                invites_sent_moved: m.invites_sent_moved,
                default_host_moved: m.default_host_moved,
                email_moved: m.email_moved,
            }))
        }
    }
}

// ---- errors ----

/// Errors go back to the CLI verbatim. That's fine because only the host can
/// reach this API.
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("admin request failed: {e:#}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ApiErrorBody {
                error: self.message,
            }),
        )
            .into_response()
    }
}
