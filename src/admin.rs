//! Host-only JSON API. The server binds it to a loopback address and every
//! request must carry the admin token; the `party-time` CLI is its client.

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use axum_extra::{
    TypedHeader,
    headers::{Authorization, authorization::Bearer},
};
use serde::{Deserialize, Serialize};

use crate::{data, state::AppState};

// ---- request / response bodies, shared with the CLI client ----

#[derive(Debug, Serialize, Deserialize)]
pub struct NewEvent {
    pub title: String,
    pub starts_at: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NewInvite {
    pub event_id: i64,
    pub name: String,
    pub email: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GuestLink {
    pub guest_id: i64,
    pub name: String,
    pub email: Option<String>,
    pub link: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RsvpRow {
    pub guest: GuestLink,
    pub response: Option<String>,
    pub note: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
}

// ---- routes ----

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/events", get(list_events).post(create_event))
        .route("/events/{id}/rsvps", get(rsvps))
        .route("/invites", post(invite))
        .route("/guests/{id}/rotate-link", post(rotate_link))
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
        _ => ApiError::new(StatusCode::UNAUTHORIZED, "missing or wrong admin token").into_response(),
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
    let event = state
        .db(move |c| {
            data::create_event(c, &title, new.starts_at.trim(), new.location.trim(), new.description.trim())
        })
        .await?;
    event
        .map(Json)
        .ok_or_else(|| ApiError::bad_request("couldn't parse the start time; use e.g. \"2027-01-02 19:00\""))
}

async fn list_events(State(state): State<AppState>) -> Result<Json<Vec<data::Event>>, ApiError> {
    Ok(Json(state.db(data::list_events).await?))
}

async fn invite(
    State(state): State<AppState>,
    Json(new): Json<NewInvite>,
) -> Result<Json<GuestLink>, ApiError> {
    let name = new.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("name can't be empty"));
    }
    let email = new
        .email
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty());
    let event_id = new.event_id;
    let guest = state
        .db(move |c| data::invite(c, event_id, &name, email.as_deref()))
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no event with id {event_id}")))?;
    Ok(Json(guest_link(&state, guest)))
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
                note: r.note,
            })
            .collect(),
    ))
}

async fn rotate_link(
    State(state): State<AppState>,
    Path(guest_id): Path<i64>,
) -> Result<Json<GuestLink>, ApiError> {
    let guest = state
        .db(move |c| data::rotate_token(c, guest_id))
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no guest with id {guest_id}")))?;
    Ok(Json(guest_link(&state, guest)))
}

fn guest_link(state: &AppState, g: data::Guest) -> GuestLink {
    GuestLink {
        link: state.invite_link(&g.token),
        guest_id: g.id,
        name: g.name,
        email: g.email,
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
        Self { status, message: message.into() }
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
        (self.status, Json(ApiErrorBody { error: self.message })).into_response()
    }
}
