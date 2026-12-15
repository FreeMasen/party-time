//! The guest-facing site. A guest's only credential is the random token in
//! their invite link; visiting the link stores it in an HttpOnly cookie.

use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use axum_extra::extract::{
    Form,
    cookie::{Cookie, CookieJar, SameSite},
};
use serde::Deserialize;
use tower_http::services::ServeDir;

use crate::{data, state::AppState};

const GUEST_COOKIE: &str = "party_guest";
const NOT_FOUND_PAGE: &str = "public/not-found.html";
const MAX_NOTE_CHARS: usize = 1000;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/i/{token}", get(accept_invite))
        .route("/events", get(events))
        .route("/events/{id}/rsvp", post(rsvp))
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

async fn events(State(state): State<AppState>, jar: CookieJar) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar).await);
    };
    let guest_id = guest.id;
    let invites = state
        .db(move |c| data::invitations_for_guest(c, guest_id))
        .await?;
    let html = state
        .templates
        .get_template("events.html")?
        .render(minijinja::context! {
            guest => minijinja::value::Serde(&guest),
            invites => minijinja::value::Serde(&invites),
        })?;
    Ok(Html(html).into_response())
}

#[derive(Deserialize)]
struct RsvpForm {
    response: String,
    #[serde(default)]
    note: String,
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
    let note: String = form.note.trim().chars().take(MAX_NOTE_CHARS).collect();
    let guest_id = guest.id;
    let updated = state
        .db(move |c| data::set_rsvp(c, event_id, guest_id, &form.response, &note))
        .await?;
    if !updated {
        return Ok(not_found().await);
    }
    Ok(Redirect::to("/events").into_response())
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
