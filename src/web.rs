//! The guest-facing site. A guest's only credential is the random token in
//! their invite link; visiting the link stores it in an HttpOnly cookie.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::{
    Json, Router,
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
use jiff::{SignedDuration, Timestamp, ToSpan, ZonedDateTime, civil::DateTime, tz::TimeZone};
use minijinja::value::Serde;
use serde::{Deserialize, Serialize};
use tower_http::services::ServeDir;

use crate::{data, state::AppState};

const GUEST_COOKIE: &str = "party_guest";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/i/{token}", get(accept_invite).post(switch_to_link))
        .route("/events", get(events))
        .route("/events/past", get(past_events))
        .route("/events/new", get(new_event_form).post(create_event))
        .route("/events/{id}/edit", get(edit_event_form).post(edit_event))
        .route("/events/{id}/cancel", post(cancel_event))
        .route(
            "/events/{id}/restore",
            get(restore_page).post(restore_event),
        )
        .route("/me", get(me_page))
        .route("/me/rotate", post(me_rotate))
        .route("/me/signout", post(me_signout))
        .route("/me/rotate-feed", post(me_rotate_feed))
        .route("/me/rotate-calendar", post(me_rotate_calendar))
        .route("/me/notifications", post(me_notifications))
        .route("/me/push", post(push_subscribe))
        .route("/me/push/delete", post(push_unsubscribe))
        .route("/sw.js", get(service_worker))
        .route("/me/ask-to-host", post(me_ask_to_host))
        .route("/me/name", post(me_rename))
        .route("/me/email", post(me_email))
        .route(
            "/email/confirm/{token}",
            get(email_confirm_page).post(email_confirm),
        )
        .route("/sign-in", post(sign_in_request))
        .route("/sign-in/password", post(password_sign_in))
        .route("/me/password", post(me_password))
        .route("/sign-in/{token}", get(sign_in_page).post(sign_in))
        .route("/events/{id}", get(event_page))
        .route("/events/{id}/rsvp", get(rsvp_page).post(rsvp))
        .route(
            "/events/{id}/comments",
            get(comments_page).post(add_comment),
        )
        .route(
            "/events/{id}/comments/{comment}/edit",
            get(edit_comment_page).post(edit_comment),
        )
        .route(
            "/events/{id}/comments/{comment}/delete",
            post(delete_comment),
        )
        .route(
            "/events/{id}/comments/{comment}/restore",
            post(restore_comment),
        )
        .route("/events/{id}/announcements", get(announcements_page))
        .route("/events/{id}/bring", get(bring_page).post(bring_add))
        .route("/events/{id}/bring/{item}", post(bring_change))
        .route("/events/{id}/guests.csv", get(guest_list_csv))
        .route("/events/{id}/invite", get(invite_page).post(host_invite))
        .route("/events/{id}/invite-from", post(host_invite_from))
        .route("/events/{id}/ask", get(ask_page))
        .route("/events/{id}/ask-invite", post(ask_invite))
        .route(
            "/events/{id}/requests/{request}/invite",
            post(invite_requested),
        )
        .route(
            "/events/{id}/requests/{request}/decline",
            post(decline_requested),
        )
        .route("/passkeys/register/start", post(passkey_register_start))
        .route("/passkeys/register/finish", post(passkey_register_finish))
        .route("/passkeys/login/start", post(passkey_login_start))
        .route("/passkeys/login/finish", post(passkey_login_finish))
        .route("/me/passkeys/{id}/delete", post(passkey_delete))
        .route("/feed/{token}", get(feed))
        .route("/calendar/{file}", get(calendar))
        // Only stylesheets are served from disk, so nothing else in
        // `public/` is exposed by accident.
        .nest_service("/css", ServeDir::new("public/css"))
        .nest_service("/js", ServeDir::new("public/js"))
        .fallback(|| async { ErrorPage::not_found() })
        // Room for a novel in a comment (axum's default is 2 MB; form
        // encoding can triple non-ASCII text).
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .method_not_allowed_fallback(|| async { ErrorPage::not_found() })
        .layer(middleware::map_response_with_state(
            state.clone(),
            render_error_pages,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            upgrade_legacy_cookie,
        ))
        .with_state(state)
}

/// Looks up the guest from their cookie. `None` means no cookie or a token
/// that no longer exists (e.g. the link was rotated).
async fn current_guest(state: &AppState, jar: &CookieJar) -> Result<Option<data::Guest>, WebError> {
    let Some(token) = jar.get(GUEST_COOKIE).map(|c| c.value().to_string()) else {
        return Ok(None);
    };
    Ok(state.db(move |c| data::guest_by_session(c, &token)).await?)
}

/// Browsers signed in before sessions existed hold the guest's link in
/// their cookie. This swaps it for a session (while that link still works),
/// so the request carries the session and the browser keeps it.
async fn upgrade_legacy_cookie(
    State(state): State<AppState>,
    jar: CookieJar,
    mut req: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let Some(value) = jar.get(GUEST_COOKIE).map(|c| c.value().to_string()) else {
        return next.run(req).await;
    };
    let link_days = state.link_days;
    match state
        .db(move |c| data::upgrade_legacy_cookie(c, &value, link_days))
        .await
    {
        Ok(Some(session)) => {
            if let Ok(v) = HeaderValue::from_str(&format!("{GUEST_COOKIE}={session}")) {
                req.headers_mut().insert(header::COOKIE, v);
            }
            let resp = next.run(req).await;
            (jar.add(session_cookie(&state, session)), resp).into_response()
        }
        Ok(None) => next.run(req).await,
        Err(e) => {
            tracing::error!("checking for an old sign-in cookie: {e:#}");
            next.run(req).await
        }
    }
}

/// Not found, plus forget any stale guest cookie.
/// Where to go after signing in, remembered while someone signs in from a
/// page they opened signed out (a party link in an email, say).
const NEXT_COOKIE: &str = "party_next";

/// `next` if it's a path on this site: no other hosts, no schemes.
fn safe_next(next: &str) -> Option<&str> {
    (next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && next.len() <= 200
        && !next.chars().any(|c| c.is_control()))
    .then_some(next)
}

/// A page that needs signing in, opened by a browser that isn't: the
/// sign-in page, which brings them back here afterwards. It says the same
/// for any address, so it doesn't tell anyone whether a party exists.
fn sign_in_first(state: &AppState, jar: CookieJar, here: &str) -> Result<Response, WebError> {
    let jar = jar.add(
        Cookie::build((NEXT_COOKIE, here.to_string()))
            .path("/")
            .http_only(true)
            .same_site(SameSite::Lax)
            .secure(state.secure_cookies())
            .build(), // until the browser closes
    );
    signed_out(state, jar, Some("sign-in-first"), None)
}

fn unknown_guest(jar: CookieJar) -> Response {
    (
        jar.remove(Cookie::build(GUEST_COOKIE).path("/")),
        ErrorPage::not_found(),
    )
        .into_response()
}

/// The page everyone sees at `/`, `/events` and `/me` when this browser isn't
/// signed in: how to get in, instead of the 404 (which those pages don't
/// need, since they exist for everyone). Event pages and links still get the
/// 404, which never says whether they exist.
///
/// `notice` is "signed-out" (just signed out) or "sent" (asked for a sign-in
/// email).
fn signed_out(
    state: &AppState,
    jar: CookieJar,
    notice: Option<&str>,
    error: Option<String>,
) -> Result<Response, WebError> {
    signed_out_page(state, jar, notice, error, None)
}

/// `signed_out`, with `password_error` for the password form.
fn signed_out_page(
    state: &AppState,
    jar: CookieJar,
    notice: Option<&str>,
    error: Option<String>,
    password_error: Option<String>,
) -> Result<Response, WebError> {
    let next = jar
        .get(NEXT_COOKIE)
        .and_then(|c| safe_next(c.value()))
        .map(str::to_string);
    let mut resp = render(
        state,
        "signed_out.html",
        minijinja::context! {
            notice => notice,
            error => error,
            password_error => password_error,
            next => next,
            email_sign_in => state.mailer.is_some(),
            passkeys_on => state.passkeys.is_some(),
            valid_for => data::SIGN_IN_VALID_TEXT,
        },
    )?;
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok((jar.remove(Cookie::build(GUEST_COOKIE).path("/")), resp).into_response())
}

#[derive(Deserialize, Default)]
struct HomeQuery {
    #[serde(rename = "signed-out")]
    signed_out: Option<String>,
    sent: Option<String>,
}

async fn home(
    State(state): State<AppState>,
    jar: CookieJar,
    Query(q): Query<HomeQuery>,
) -> Result<Response, WebError> {
    match current_guest(&state, &jar).await? {
        Some(_) => Ok(Redirect::to("/events").into_response()),
        None => {
            let notice = if q.sent.is_some() {
                Some("sent")
            } else {
                q.signed_out.as_ref().map(|_| "signed-out")
            };
            signed_out(&state, jar, notice, None)
        }
    }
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
    // Links get passed around (a group chat, a forwarded email). Signed in
    // as someone else, opening one asks before switching people.
    if let Some(current) = current_guest(&state, &jar).await? {
        if current.id == guest.id {
            let to = next_page(&jar, None);
            return Ok(Redirect::to(&to).into_response());
        }
        return Ok(private_page(render(
            &state,
            "switch_guest.html",
            minijinja::context! { link_name => guest.name, current_name => current.name },
        )?));
    }
    open_link(state, jar, guest).await
}

/// "Continue as …" on the page above: signs this browser out of whoever it
/// was and in with the link.
async fn switch_to_link(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    let Some(guest) = state.db(move |c| data::guest_by_token(c, &token)).await? else {
        return Ok(unknown_guest(jar));
    };
    if let Some(session) = jar.get(GUEST_COOKIE).map(|c| c.value().to_string()) {
        state.db(move |c| data::end_session(c, &session)).await?;
    }
    tracing::info!("a browser switched to guest {} by their link", guest.id);
    open_link(state, jar, guest).await
}

/// Signs a browser in with a guest's private link: claiming it if it's the
/// first link a host saw, refusing it if it's gone unused too long.
async fn open_link(
    state: AppState,
    jar: CookieJar,
    guest: data::Guest,
) -> Result<Response, WebError> {
    // A host saw this guest's first link, so it works once: the guest gets
    // a token the host never saw, and is shown it to save.
    if guest.needs_claim() {
        let guest_id = guest.id;
        let claimed = state.db(move |c| data::claim_link(c, guest_id)).await?;
        let Some(claimed) = claimed else {
            // Claimed a moment ago by another request: the old link is spent.
            return Ok(unknown_guest(jar));
        };
        tracing::info!("guest {} claimed their link", claimed.id);
        return signed_in(&state, jar, claimed.id, "/me?welcome=1").await;
    }
    let (guest_id, link_days) = (guest.id, state.link_days);
    if !state
        .db(move |c| data::link_works(c, guest_id, link_days))
        .await?
    {
        // A real link, just old: say so, and offer email sign-in.
        return signed_out(&state, jar, Some("expired"), None);
    }
    state.db(move |c| data::link_used(c, guest_id)).await?;
    let to = next_page(&jar, None);
    signed_in(&state, jar, guest.id, &to).await
}

/// The client's address: the peer, or behind a reverse proxy on this machine
/// the last `X-Forwarded-For` entry (the one our proxy added). None when
/// the server wasn't started with connection info (tests).
struct ClientIp(Option<IpAddr>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        let forwarded = || -> Option<IpAddr> {
            parts
                .headers
                .get("x-forwarded-for")?
                .to_str()
                .ok()?
                .rsplit(',')
                .next()?
                .trim()
                .parse()
                .ok()
        };
        Ok(ClientIp(match peer {
            Some(ip) if !ip.is_loopback() => Some(ip),
            _ => forwarded().or(peer),
        }))
    }
}

#[derive(Deserialize)]
struct SignInForm {
    #[serde(default)]
    email: String,
    /// The page they were trying to see, to come back to.
    #[serde(default)]
    next: String,
}

#[derive(Deserialize, Default)]
struct NextQuery {
    #[serde(default)]
    next: String,
}

/// "Email me a sign-in link" on the signed-out page (only with email on).
/// The answer is the same whether or not the address is a guest's, and the
/// email goes out in the background so the timing doesn't say either.
async fn sign_in_request(
    State(state): State<AppState>,
    jar: CookieJar,
    ClientIp(ip): ClientIp,
    Form(form): Form<SignInForm>,
) -> Result<Response, WebError> {
    let Some(mailer) = state.mailer.clone() else {
        return Ok(ErrorPage::not_found().into_response());
    };
    if !state.sign_in_allowed(ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))) {
        let mut resp = signed_out(
            &state,
            jar,
            None,
            Some(
                "Lots of sign-in emails have been asked for from here. Try again in a few minutes."
                    .into(),
            ),
        )?;
        *resp.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        return Ok(resp);
    }
    let email = form.email;
    let back = safe_next(&form.next)
        .map(|n| format!("?next={}", urlencoding_path(n)))
        .unwrap_or_default();
    if let Some((guest, token)) = state.db(move |c| data::request_sign_in(c, &email)).await?
        && let Some(to) = guest.email.clone()
    {
        let site = state.site_name();
        let subject = format!("Sign in to {site}");
        let body = format!(
            "Hi {name},\n\n\
             Here's your link to sign in to {site}. It works once, within {valid}:\n\n\
             {url}/sign-in/{token}{back}\n\n\
             If you didn't ask for this, you can ignore this email. Nobody can sign in as you without the link.\n",
            name = guest.name,
            valid = data::SIGN_IN_VALID_TEXT,
            url = state.public_url,
        );
        let guest_id = guest.id;
        tracing::info!("sending guest {guest_id} a sign-in link");
        tokio::spawn(async move {
            if let Err(e) = mailer.send(&to, &subject, body).await {
                tracing::error!("couldn't send guest {guest_id} a sign-in link: {e:#}");
            }
        });
    }
    Ok(Redirect::to("/?sent=1").into_response())
}

/// The page behind an emailed sign-in link. Like email confirmations, opening
/// it only shows a button, so mail scanners following links don't use it up.
async fn sign_in_page(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    // The button posts back to this address, `?next=` and all.
    let ctx = match state.db(move |c| data::sign_in_link(c, &token)).await? {
        Some(guest) => minijinja::context! { state => "confirm", name => guest.name },
        None => minijinja::context! { state => "invalid", valid_for => data::SIGN_IN_VALID_TEXT },
    };
    Ok(private_page(render(&state, "sign_in.html", ctx)?))
}

async fn sign_in(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(token): Path<String>,
    Query(q): Query<NextQuery>,
) -> Result<Response, WebError> {
    match state.db(move |c| data::use_sign_in_link(c, &token)).await? {
        Some((guest, claimed)) => {
            tracing::info!("guest {} signed in by email", guest.id);
            let to = if claimed {
                "/me?welcome=1".to_string()
            } else {
                next_page(&jar, Some(&q.next))
            };
            signed_in(&state, jar, guest.id, &to).await
        }
        None => {
            let ctx =
                minijinja::context! { state => "invalid", valid_for => data::SIGN_IN_VALID_TEXT };
            Ok(private_page(render(&state, "sign_in.html", ctx)?))
        }
    }
}

/// The sign-in cookie for a session. "Permanent" as far as the browser
/// goes (they cap it around 400 days); the server ends a session that's
/// idle for `data::SESSION_IDLE`, or when the guest gets a new link.
fn session_cookie(state: &AppState, session: String) -> Cookie<'static> {
    Cookie::build((GUEST_COOKIE, session))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.secure_cookies())
        .permanent()
        .build()
}

/// Where to land after signing in: the page they were trying to see (from
/// the sign-in link, or remembered in this browser), else the party list.
fn next_page(jar: &CookieJar, from_link: Option<&str>) -> String {
    from_link
        .and_then(safe_next)
        .or_else(|| jar.get(NEXT_COOKIE).and_then(|c| safe_next(c.value())))
        .unwrap_or("/events")
        .to_string()
}

/// Percent-encodes a path for use as a query value.
fn urlencoding_path(p: &str) -> String {
    p.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Signs this browser in as the guest (a new session) and redirects to `to`.
async fn signed_in(
    state: &AppState,
    jar: CookieJar,
    guest_id: i64,
    to: &str,
) -> Result<Response, WebError> {
    let session = state.db(move |c| data::create_session(c, guest_id)).await?;
    let jar = jar.remove(Cookie::build(NEXT_COOKIE).path("/"));
    // Redirecting drops the link from the address bar; no-referrer keeps it
    // out of Referer headers sent to the CSS CDN.
    Ok((
        jar.add(session_cookie(state, session)),
        [(header::REFERRER_POLICY, "no-referrer")],
        Redirect::to(to),
    )
        .into_response())
}

// ---- passkeys ----------------------------------------------------------------
//
// The page's script (public/js/passkeys.js) runs each ceremony: it asks for
// a challenge (`start`), has the browser make or use a passkey, and sends
// the result back (`finish`). These are JSON-only: a cross-site form can't
// send JSON, and SameSite=Lax keeps the cookie off cross-site requests, so
// that's the CSRF story. See passkey.rs for the checks.

/// A passkey request the site can't go on with, as JSON for the script.
fn passkey_error(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

fn passkeys_off() -> Response {
    passkey_error(
        StatusCode::NOT_FOUND,
        "Passkeys aren't turned on for this site.",
    )
}

fn too_busy() -> Response {
    passkey_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Too many people are doing this at once. Try again in a few minutes.",
    )
}

/// How long the browser gives the guest to answer their device.
const PASSKEY_TIMEOUT_MS: u64 = 300_000;

/// Starts adding a passkey for the signed-in guest.
async fn passkey_register_start(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<Response, WebError> {
    let Some(rp) = state.passkeys.clone() else {
        return Ok(passkeys_off());
    };
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(passkey_error(
            StatusCode::UNAUTHORIZED,
            "You're not signed in here anymore. Reload the page.",
        ));
    };
    let guest_id = guest.id;
    let found = state
        .db(move |c| {
            Ok((
                data::new_passkey_challenge(c, Some(guest_id))?,
                data::passkey_handle(c, guest_id)?,
                data::passkey_credentials(c, guest_id)?,
            ))
        })
        .await?;
    let (Some((id, challenge)), handle, existing) = found else {
        return Ok(too_busy());
    };
    let algorithms: Vec<_> = crate::passkey::ALGORITHMS
        .iter()
        .map(|alg| serde_json::json!({ "type": "public-key", "alg": alg }))
        .collect();
    let exclude: Vec<_> = existing
        .iter()
        .map(|id| serde_json::json!({ "type": "public-key", "id": id }))
        .collect();
    Ok(Json(serde_json::json!({
        "challengeId": id,
        "publicKey": {
            "challenge": crate::passkey::b64url(&challenge),
            "rp": { "id": rp.id, "name": rp.name },
            "user": {
                "id": handle,
                "name": guest.email.clone().unwrap_or_else(|| guest.name.clone()),
                "displayName": guest.name,
            },
            "pubKeyCredParams": algorithms,
            "timeout": PASSKEY_TIMEOUT_MS,
            "attestation": "none",
            "authenticatorSelection": { "residentKey": "required", "requireResidentKey": true, "userVerification": "required" },
            "excludeCredentials": exclude,
        },
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PasskeyRegistration {
    challenge_id: String,
    /// The credential ID, base64url (rawId).
    id: String,
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    attestation_object: String,
    /// What to call it on /me ("iPhone"); optional.
    #[serde(default)]
    name: String,
}

/// Finishes adding a passkey.
async fn passkey_register_finish(
    State(state): State<AppState>,
    jar: CookieJar,
    Json(body): Json<PasskeyRegistration>,
) -> Result<Response, WebError> {
    let Some(rp) = state.passkeys.clone() else {
        return Ok(passkeys_off());
    };
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(passkey_error(
            StatusCode::UNAUTHORIZED,
            "You're not signed in here anymore. Reload the page.",
        ));
    };
    let guest_id = guest.id;
    let challenge_id = body.challenge_id.clone();
    let taken = state
        .db(move |c| data::take_passkey_challenge(c, &challenge_id))
        .await?;
    // Only a challenge this guest started can add a passkey to their account.
    let Some((_, challenge)) = taken.filter(|(by, _)| *by == Some(guest_id)) else {
        return Ok(passkey_error(
            StatusCode::BAD_REQUEST,
            "That took too long, or was already used. Try again.",
        ));
    };
    let (Some(client), Some(object)) = (
        crate::passkey::from_b64url(&body.client_data_json),
        crate::passkey::from_b64url(&body.attestation_object),
    ) else {
        return Ok(passkey_error(
            StatusCode::BAD_REQUEST,
            "Your browser sent something the site couldn't read.",
        ));
    };
    let key = match crate::passkey::verify_registration(&rp, &challenge, &client, &object) {
        Ok(key)
            if crate::passkey::from_b64url(&body.id).as_deref() == Some(&key.credential_id[..]) =>
        {
            key
        }
        Ok(_) => {
            return Ok(passkey_error(
                StatusCode::BAD_REQUEST,
                "Your browser sent something the site couldn't read.",
            ));
        }
        Err(why) => {
            tracing::info!("guest {guest_id}'s passkey refused: {why}");
            return Ok(passkey_error(
                StatusCode::BAD_REQUEST,
                "That passkey couldn't be checked, so it wasn't saved. Try again?",
            ));
        }
    };
    let name: String = Some(body.name.trim())
        .filter(|n| !n.is_empty())
        .unwrap_or("Passkey")
        .to_string();
    let added = state
        .db(move |c| data::add_passkey(c, guest_id, &key, &name))
        .await?;
    Ok(match added {
        data::AddPasskey::Added => {
            tracing::info!("guest {guest_id} added a passkey");
            Json(serde_json::json!({ "redirect": "/me?passkey=added#passkeys" })).into_response()
        }
        data::AddPasskey::Duplicate => passkey_error(
            StatusCode::CONFLICT,
            "This device's passkey is already saved.",
        ),
        data::AddPasskey::TooMany => passkey_error(
            StatusCode::CONFLICT,
            &format!(
                "You have {} passkeys already. Remove one first.",
                data::PASSKEYS_MAX
            ),
        ),
    })
}

/// Starts signing in with a passkey. Anyone can; the passkey says who.
async fn passkey_login_start(State(state): State<AppState>) -> Result<Response, WebError> {
    let Some(rp) = state.passkeys.clone() else {
        return Ok(passkeys_off());
    };
    let Some((id, challenge)) = state.db(|c| data::new_passkey_challenge(c, None)).await? else {
        return Ok(too_busy());
    };
    Ok(Json(serde_json::json!({
        "challengeId": id,
        "publicKey": {
            "challenge": crate::passkey::b64url(&challenge),
            "rpId": rp.id,
            "timeout": PASSKEY_TIMEOUT_MS,
            "userVerification": "required",
            "allowCredentials": [],
        },
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PasskeySignIn {
    challenge_id: String,
    id: String,
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    authenticator_data: String,
    signature: String,
    /// Where they were headed (the sign-in page's `next`).
    #[serde(default)]
    next: String,
}

/// Finishes signing in with a passkey: a new session, like a link's.
async fn passkey_login_finish(
    State(state): State<AppState>,
    jar: CookieJar,
    Json(body): Json<PasskeySignIn>,
) -> Result<Response, WebError> {
    let Some(rp) = state.passkeys.clone() else {
        return Ok(passkeys_off());
    };
    let refused = || {
        passkey_error(
            StatusCode::BAD_REQUEST,
            "That passkey didn't work here. Sign in with your link or by email instead.",
        )
    };
    let (Some(credential), Some(client), Some(auth), Some(sig)) = (
        crate::passkey::from_b64url(&body.id),
        crate::passkey::from_b64url(&body.client_data_json),
        crate::passkey::from_b64url(&body.authenticator_data),
        crate::passkey::from_b64url(&body.signature),
    ) else {
        return Ok(refused());
    };
    let challenge_id = body.challenge_id.clone();
    let lookup = credential.clone();
    let (taken, stored) = state
        .db(move |c| {
            Ok((
                data::take_passkey_challenge(c, &challenge_id)?,
                data::passkey_by_credential(c, &lookup)?,
            ))
        })
        .await?;
    let Some((None, challenge)) = taken else {
        return Ok(passkey_error(
            StatusCode::BAD_REQUEST,
            "That took too long, or was already used. Try again.",
        ));
    };
    let Some(stored) = stored else {
        // A passkey the site doesn't have: removed, or from before a new link.
        return Ok(passkey_error(
            StatusCode::BAD_REQUEST,
            "This site doesn't know that passkey anymore (it may have been removed). Sign in with your link or by email, then add it again.",
        ));
    };
    let count = match crate::passkey::verify_assertion(
        &rp,
        &challenge,
        &client,
        &auth,
        &sig,
        &stored.public_key,
        stored.sign_count,
    ) {
        Ok(count) => count,
        Err(why) => {
            tracing::warn!(
                "passkey sign-in for guest {} refused: {why}",
                stored.guest_id
            );
            return Ok(refused());
        }
    };
    let (passkey_id, guest_id) = (stored.id, stored.guest_id);
    let session = state
        .db(move |c| {
            data::passkey_used(c, passkey_id, count)?;
            data::create_session(c, guest_id)
        })
        .await?;
    tracing::info!("guest {guest_id} signed in with a passkey");
    let to = next_page(&jar, Some(&body.next));
    let jar = jar
        .remove(Cookie::build(NEXT_COOKIE).path("/"))
        .add(session_cookie(&state, session));
    Ok((jar, Json(serde_json::json!({ "redirect": to }))).into_response())
}

/// Removes one of the guest's passkeys.
async fn passkey_delete(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    state
        .db(move |c| data::delete_passkey(c, guest_id, id))
        .await?;
    Ok(Redirect::to("/me?passkey=removed#passkeys").into_response())
}

/// A passkey on /me.
#[derive(Serialize)]
struct PasskeyView {
    id: i64,
    name: String,
    /// "Mar 3, 2027".
    added: String,
    /// "Mar 9, 2027", or empty if never.
    used: String,
}

// ---- the guest's own link and name -------------------------------------------

#[derive(Deserialize, Default)]
struct MeQuery {
    welcome: Option<String>,
    rotated: Option<String>,
    #[serde(rename = "feed-rotated")]
    feed_rotated: Option<String>,
    #[serde(rename = "calendar-rotated")]
    calendar_rotated: Option<String>,
    renamed: Option<String>,
    email: Option<String>,
    #[serde(rename = "email-sent")]
    email_sent: Option<String>,
    asked: Option<String>,
    notifications: Option<String>,
    passkey: Option<String>,
    password: Option<String>,
}

async fn me_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Query(q): Query<MeQuery>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return signed_out(&state, jar, None, None);
    };
    let notice = if q.welcome.is_some() {
        Some("welcome")
    } else if q.rotated.is_some() {
        Some("rotated")
    } else if q.feed_rotated.is_some() {
        Some("feed-rotated")
    } else if q.calendar_rotated.is_some() {
        Some("calendar-rotated")
    } else if q.renamed.is_some() {
        Some("renamed")
    } else if q.email.is_some() {
        Some("email")
    } else if q.email_sent.is_some() {
        Some("email-sent")
    } else if q.asked.is_some() {
        Some("asked")
    } else if q.notifications.is_some() {
        Some("notifications")
    } else if q.passkey.as_deref() == Some("added") {
        Some("passkey-added")
    } else if q.passkey.as_deref() == Some("removed") {
        Some("passkey-removed")
    } else if q.password.as_deref() == Some("set") {
        Some("password-set")
    } else if q.password.as_deref() == Some("removed") {
        Some("password-removed")
    } else {
        None
    };
    render_me(&state, &guest, notice, None).await
}

async fn render_me(
    state: &AppState,
    guest: &data::Guest,
    notice: Option<&str>,
    error: Option<String>,
) -> Result<Response, WebError> {
    let failed = error.is_some();
    // "Ask to host parties": only when the admin has turned it on, for guests
    // who can't host yet. `asked` is the day they asked, if they're waiting.
    let guest_id = guest.id;
    let ask_enabled = state.host_requests;
    let link_days = state.link_days;
    let (asked, notifications, push_prefs, push_browsers, link_expires, passkeys, has_password) =
        state
            .db(move |c| {
                Ok((
                    data::host_request(c, guest_id)?,
                    data::email_prefs(c, guest_id)?,
                    data::push_prefs(c, guest_id)?,
                    data::push_browsers(c, guest_id)?,
                    data::link_expires(c, guest_id, link_days)?,
                    data::passkeys_for(c, guest_id)?,
                    data::has_password(c, guest_id)?,
                ))
            })
            .await?;
    let day = |t: Timestamp| {
        t.to_zoned_datetime(state.tz.clone())
            .strftime("%b %-d, %Y")
            .to_string()
    };
    let passkeys: Vec<PasskeyView> = passkeys
        .into_iter()
        .map(|p| PasskeyView {
            id: p.id,
            name: p.name,
            added: day(p.created_at),
            used: p.last_used_at.map(day).unwrap_or_default(),
        })
        .collect();
    let link_expired = link_expires.is_some_and(|at| at <= crate::clock::now());
    let link_expires = link_expires.map(|at| {
        at.to_zoned_datetime(state.tz.clone())
            .strftime("%B %-d")
            .to_string()
    });
    let tz = state.tz.clone();
    let asked = asked
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
        .map(|z| {
            z.timestamp()
                .to_zoned_datetime(tz)
                .strftime("%B %-d")
                .to_string()
        });
    let mut resp = render(
        state,
        "me.html",
        minijinja::context! {
            guest => Serde(guest),
            link => state.invite_link(&guest.token),
            feed_url => state.feed_link(&guest.feed_token),
            calendar_url => state.calendar_link(&guest.calendar_token),
            notice => notice,
            error => error,
            rotate_minutes => data::SELF_ROTATE_EVERY.as_mins(),
            max_name => MAX_NAME_CHARS,
            email_confirms => state.mailer.is_some(),
            ask_to_host => ask_enabled && !guest.can_create_events,
            notifications => Serde(notifications),
            push_key => state.push.as_ref().map(|v| v.public_key()),
            push_prefs => Serde(push_prefs),
            push_browsers => push_browsers,
            link_days => link_days,
            link_expires => link_expires,
            link_expired => link_expired,
            asked_to_host => asked,
            passkeys_on => state.passkeys.is_some(),
            passkeys => Serde(passkeys),
            has_password => has_password,
            password_min => crate::password::MIN_CHARS,
        },
    )?;
    if failed {
        *resp.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    // The page shows the guest's login link.
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(resp)
}

#[derive(Deserialize)]
struct PasswordSignInForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    next: String,
}

/// Signing in with an email and the password set on `/me`.
async fn password_sign_in(
    State(state): State<AppState>,
    jar: CookieJar,
    ClientIp(ip): ClientIp,
    Form(form): Form<PasswordSignInForm>,
) -> Result<Response, WebError> {
    let refuse = |state: &AppState, jar, why: &str, status| -> Result<Response, WebError> {
        let mut resp = signed_out_page(state, jar, None, None, Some(why.into()))?;
        *resp.status_mut() = status;
        Ok(resp)
    };
    if !state.password_try_allowed(ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))) {
        return refuse(
            &state,
            jar,
            "Lots of passwords have been tried from here. Wait 15 minutes, or sign in another way.",
            StatusCode::TOO_MANY_REQUESTS,
        );
    }
    if form.password.chars().count() > crate::password::MAX_CHARS {
        return refuse(
            &state,
            jar,
            "That email and password don't match.",
            StatusCode::UNAUTHORIZED,
        );
    }
    let now = crate::clock::now();
    let email = form.email.clone();
    let login = state
        .db(move |c| data::password_login(c, &email, now))
        .await?;
    let (password, stored) = (
        form.password.clone(),
        login.as_ref().and_then(|l| l.hash.clone()),
    );
    let ok =
        tokio::task::spawn_blocking(move || crate::password::verify(&password, stored.as_deref()))
            .await
            .unwrap_or(false);
    let Some(login) = login.filter(|l| l.hash.is_some()) else {
        return refuse(
            &state,
            jar,
            "That email and password don't match.",
            StatusCode::UNAUTHORIZED,
        );
    };
    let guest_id = login.guest_id;
    if login.locked {
        tracing::warn!("password sign-in for guest {guest_id} refused: locked after wrong tries");
        return refuse(
            &state,
            jar,
            "That account has had too many wrong passwords, so its password won't work for 15 minutes. Sign in by email or with your link instead.",
            StatusCode::TOO_MANY_REQUESTS,
        );
    }
    if !ok {
        state
            .db(move |c| data::password_failed(c, guest_id, now))
            .await?;
        tracing::info!("wrong password for guest {guest_id}");
        return refuse(
            &state,
            jar,
            "That email and password don't match.",
            StatusCode::UNAUTHORIZED,
        );
    }
    let session = state
        .db(move |c| {
            data::password_worked(c, guest_id)?;
            data::create_session(c, guest_id)
        })
        .await?;
    tracing::info!("guest {guest_id} signed in with a password");
    let to = next_page(&jar, Some(&form.next));
    let jar = jar
        .remove(Cookie::build(NEXT_COOKIE).path("/"))
        .add(session_cookie(&state, session));
    Ok((jar, Redirect::to(&to)).into_response())
}

#[derive(Deserialize)]
struct PasswordForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    confirm: String,
    /// "Remove my password".
    remove: Option<String>,
}

/// Setting, changing or removing your password. Being signed in is enough,
/// as for everything else on `/me`: someone who forgot theirs signs in by
/// email or link and sets a new one.
async fn me_password(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    if form.remove.is_some() {
        state
            .db(move |c| data::set_password(c, guest_id, None))
            .await?;
        tracing::info!("guest {guest_id} removed their password");
        return Ok(Redirect::to("/me?password=removed#password").into_response());
    }
    if guest.email.is_none() {
        return render_me(
            &state,
            &guest,
            None,
            Some("Add your email address first: you sign in with it and your password.".into()),
        )
        .await;
    }
    if let Some(problem) = crate::password::problem(&form.password, &form.confirm) {
        return render_me(&state, &guest, None, Some(problem)).await;
    }
    let password = form.password;
    let hash = tokio::task::spawn_blocking(move || crate::password::hash(&password))
        .await
        .map_err(|e| anyhow::anyhow!("hashing thread: {e}"))??;
    state
        .db(move |c| data::set_password(c, guest_id, Some(&hash)))
        .await?;
    tracing::info!("guest {guest_id} set a password");
    Ok(Redirect::to("/me?password=set#password").into_response())
}

/// A new link for the guest: the old one and other devices' cookies stop
/// working. Their feed and calendar addresses stay (see `me_rotate_feed`).
async fn me_rotate(State(state): State<AppState>, jar: CookieJar) -> Result<Response, WebError> {
    rotate(state, jar, data::Rotate::Link).await
}

/// New feed and calendar addresses for the guest; the old ones stop working.
/// Their link and sign-ins stay.
async fn me_rotate_feed(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<Response, WebError> {
    rotate(state, jar, data::Rotate::Feed).await
}

/// A new calendar address; the feed's and the sign-in link stay.
async fn me_rotate_calendar(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<Response, WebError> {
    rotate(state, jar, data::Rotate::Calendar).await
}

async fn rotate(state: AppState, jar: CookieJar, what: data::Rotate) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    match state
        .db(move |c| data::self_rotate(c, guest_id, what))
        .await?
    {
        None => Ok(unknown_guest(jar)),
        Some(data::SelfRotate::Done(new)) => match what {
            data::Rotate::Link => {
                tracing::info!("guest {guest_id} made themselves a new link");
                signed_in(&state, jar, new.id, "/me?rotated=1").await
            }
            data::Rotate::Feed => {
                tracing::info!("guest {guest_id} made themselves a new feed address");
                Ok(Redirect::to("/me?feed-rotated=1#subscriptions").into_response())
            }
            data::Rotate::Calendar => {
                tracing::info!("guest {guest_id} made themselves a new calendar address");
                Ok(Redirect::to("/me?calendar-rotated=1#subscriptions").into_response())
            }
        },
        Some(data::SelfRotate::TooSoon(wait)) => {
            let mins = (wait.as_secs() + 59) / 60;
            let when = if mins <= 1 {
                "a minute".to_string()
            } else {
                format!("{mins} minutes")
            };
            let what = match what {
                data::Rotate::Link => "a new link",
                data::Rotate::Feed => "a new feed address",
                data::Rotate::Calendar => "a new calendar address",
            };
            render_me(
                &state,
                &guest,
                None,
                Some(format!(
                    "You made {what} just now. You can do it again in {when}."
                )),
            )
            .await
        }
    }
}

/// The notification choices on /me: a checkbox per kind for email and for
/// browsers. Each column is only saved when it was on the page (`email`,
/// `push`): one that wasn't keeps what it had.
#[derive(Deserialize)]
struct NotificationsForm {
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    push: Option<String>,
    /// The email checkboxes: present when ticked.
    #[serde(default)]
    invites: Option<String>,
    #[serde(default)]
    announcements: Option<String>,
    #[serde(default)]
    changes: Option<String>,
    #[serde(default)]
    reminders: Option<String>,
    #[serde(default)]
    requests: Option<String>,
    #[serde(default)]
    replies: Option<String>,
    /// "off", "daily" or "weekly".
    #[serde(default)]
    digest: Option<String>,
    /// The browser checkboxes.
    #[serde(default)]
    push_invites: Option<String>,
    #[serde(default)]
    push_announcements: Option<String>,
    #[serde(default)]
    push_changes: Option<String>,
    #[serde(default)]
    push_reminders: Option<String>,
    #[serde(default)]
    push_requests: Option<String>,
    #[serde(default)]
    push_replies: Option<String>,
}

/// The email and browser-notification choices on /me.
async fn me_notifications(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<NotificationsForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let email = (form.email.is_some() && state.mailer.is_some()).then(|| data::EmailPrefs {
        invites: form.invites.is_some(),
        announcements: form.announcements.is_some(),
        changes: form.changes.is_some(),
        reminders: form.reminders.is_some(),
        requests: form.requests.is_some(),
        replies: form.replies.is_some(),
        digest: form.digest.unwrap_or_else(|| "off".into()),
    });
    let push = (form.push.is_some() && state.push.is_some()).then(|| data::PushPrefs {
        invites: form.push_invites.is_some(),
        announcements: form.push_announcements.is_some(),
        changes: form.push_changes.is_some(),
        reminders: form.push_reminders.is_some(),
        requests: form.push_requests.is_some(),
        replies: form.push_replies.is_some(),
    });
    state
        .db(move |c| {
            if let Some(p) = email {
                data::set_email_prefs(c, guest_id, &p)?;
            }
            if let Some(p) = push {
                data::set_push_prefs(c, guest_id, &p)?;
            }
            Ok(())
        })
        .await?;
    Ok(Redirect::to("/me?notifications=1#notifications").into_response())
}

/// A browser's push subscription, as `PushSubscription.toJSON()` gives it.
#[derive(Deserialize)]
struct PushSubscriptionJson {
    endpoint: String,
    #[serde(default)]
    keys: PushKeys,
}

#[derive(Deserialize, Default)]
struct PushKeys {
    #[serde(default)]
    p256dh: String,
    #[serde(default)]
    auth: String,
}

fn push_error(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// Turns notifications on in this browser: keeps its subscription, tied to
/// this browser's session. Sent again on every visit to /me, so a browser
/// that signed out and back in is tied to its new session.
async fn push_subscribe(
    State(state): State<AppState>,
    jar: CookieJar,
    Json(body): Json<PushSubscriptionJson>,
) -> Result<Response, WebError> {
    if state.push.is_none() {
        return Ok(push_error(
            StatusCode::NOT_FOUND,
            "Notifications are off on this site.",
        ));
    }
    let Some(session) = jar.get(GUEST_COOKIE).map(|c| c.value().to_string()) else {
        return Ok(push_error(
            StatusCode::UNAUTHORIZED,
            "You're not signed in here anymore. Reload the page.",
        ));
    };
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(push_error(
            StatusCode::UNAUTHORIZED,
            "You're not signed in here anymore. Reload the page.",
        ));
    };
    let sub = crate::push::Subscription {
        endpoint: body.endpoint,
        p256dh: body.keys.p256dh,
        auth: body.keys.auth,
    };
    if let Err(why) = sub.validate() {
        tracing::info!(
            "guest {}'s browser sent a bad subscription: {why:#}",
            guest.id
        );
        return Ok(push_error(
            StatusCode::BAD_REQUEST,
            "Your browser sent something the site couldn't use.",
        ));
    }
    let guest_id = guest.id;
    let browsers = state
        .db(move |c| {
            data::save_push_subscription(c, guest_id, &session, &sub, crate::clock::now())?;
            data::push_browsers(c, guest_id)
        })
        .await?;
    Ok(Json(serde_json::json!({ "ok": true, "browsers": browsers })).into_response())
}

#[derive(Deserialize)]
struct PushEndpoint {
    /// The subscription to forget. None: whatever this browser had, as when
    /// it finds it has none anymore (blocked in its settings).
    #[serde(default)]
    endpoint: Option<String>,
}

/// Turns notifications off in this browser, or tidies up after a browser
/// whose notifications were blocked or reset in its settings.
async fn push_unsubscribe(
    State(state): State<AppState>,
    jar: CookieJar,
    Json(body): Json<PushEndpoint>,
) -> Result<Response, WebError> {
    let session = jar.get(GUEST_COOKIE).map(|c| c.value().to_string());
    let (Some(session), Some(guest)) = (session, current_guest(&state, &jar).await?) else {
        return Ok(push_error(
            StatusCode::UNAUTHORIZED,
            "You're not signed in here anymore. Reload the page.",
        ));
    };
    let guest_id = guest.id;
    let browsers = state
        .db(move |c| {
            match &body.endpoint {
                Some(endpoint) => data::delete_push_subscription(c, endpoint, Some(guest_id))?,
                None => data::delete_session_push_subscriptions(c, &session)?,
            }
            data::push_browsers(c, guest_id)
        })
        .await?;
    Ok(Json(serde_json::json!({ "ok": true, "browsers": browsers })).into_response())
}

/// The service worker that shows notifications. At the site's root, so it
/// can open any page when one is tapped.
async fn service_worker() -> Result<Response, WebError> {
    let js = tokio::fs::read_to_string("public/js/sw.js")
        .await
        .map_err(anyhow::Error::from)?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        js,
    )
        .into_response())
}

/// Forgets the guest in this browser only. Other devices stay signed in;
/// a new link (`/me/rotate`) is how to sign out everywhere.
async fn me_signout(State(state): State<AppState>, jar: CookieJar) -> Result<Response, WebError> {
    if let Some(session) = jar.get(GUEST_COOKIE).map(|c| c.value().to_string()) {
        state.db(move |c| data::end_session(c, &session)).await?;
    }
    Ok((
        jar.remove(Cookie::build(GUEST_COOKIE).path("/")),
        Redirect::to("/?signed-out=1"),
    )
        .into_response())
}

/// A guest asking the admin to let them plan parties. Only when the admin
/// has turned requests on, and one at a time: asking again before an answer
/// changes nothing.
async fn me_ask_to_host(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    if !state.host_requests {
        return Ok(ErrorPage::not_found().into_response());
    }
    let guest_id = guest.id;
    let outcome = state
        .db(move |c| {
            let outcome = data::ask_to_host(c, guest_id)?;
            let admin = data::default_host(c)?;
            Ok(outcome.map(|o| (o, admin)))
        })
        .await?;
    match outcome {
        None => Ok(ErrorPage::not_found().into_response()),
        Some((data::AskToHost::AlreadyHost, _)) => Ok(Redirect::to("/events/new").into_response()),
        Some((data::AskToHost::AlreadyAsked(_), _)) => Ok(Redirect::to("/me#host").into_response()),
        Some((data::AskToHost::Asked(guest), admin)) => {
            tracing::info!("guest {guest_id} asked to host parties");
            if let (Some(mailer), Some(admin)) = (state.mailer.clone(), admin)
                && let Some(to) = admin.email.as_deref().filter(|_| admin.id != guest.id)
            {
                let site = state.site_name();
                let body = format!(
                    "{name} asked to plan their own parties on {site}.\n\n\
                     To say yes:  party-time guest allow-events {id}\n\
                     To say no:   party-time guest deny-host {id}\n\n\
                     Everyone waiting: party-time guest requests\n",
                    name = guest.name,
                    id = guest.id,
                );
                if let Err(e) = mailer
                    .send(to, &format!("{} asked to host on {site}", guest.name), body)
                    .await
                {
                    tracing::error!(
                        "couldn't email the admin about guest {guest_id}'s request: {e:#}"
                    );
                }
            }
            Ok(Redirect::to("/me?asked=1#host").into_response())
        }
    }
}

#[derive(Deserialize)]
struct NameForm {
    #[serde(default)]
    name: String,
}

/// Guests choosing what hosts and other guests call them.
async fn me_rename(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<NameForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let name = form.name.trim().to_string();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return render_me(
            &state,
            &guest,
            None,
            Some(format!("Your name needs 1 to {MAX_NAME_CHARS} characters.")),
        )
        .await;
    }
    let guest_id = guest.id;
    match state
        .db(move |c| data::update_guest(c, guest_id, Some(&name), None))
        .await?
    {
        data::UpdateGuest::Updated(_) => Ok(Redirect::to("/me?renamed=1").into_response()),
        data::UpdateGuest::NotFound => Ok(unknown_guest(jar)),
        data::UpdateGuest::EmailTaken(_) => unreachable!("the email didn't change"),
    }
}

#[derive(Deserialize)]
struct EmailForm {
    #[serde(default)]
    email: String,
}

/// Hosts invite people already on the site by email, and the admin uses
/// emails for mail merges; neither page shows them to others. Each address
/// belongs to one guest.
///
/// With outgoing email off, a change takes effect at once and a taken
/// address is refused. With it on, the new address must confirm by email
/// first, and the reply is the same whether or not the address is taken
/// (its owner gets a heads-up instead), so the form can't be used to find
/// out who's on the site.
async fn me_email(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<EmailForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let email = match data::normalize_email(&form.email) {
        Ok(e) => e,
        Err(msg) => return render_me(&state, &guest, None, Some(msg.into())).await,
    };
    let guest_id = guest.id;
    let (Some(mailer), Some(new_email)) = (state.mailer.clone(), email.clone()) else {
        // Email off, or removing the address: no confirmation needed.
        return match state.db(move |c| data::update_guest(c, guest_id, None, Some(email.as_deref()))).await? {
            data::UpdateGuest::Updated(_) => Ok(Redirect::to("/me?email=1").into_response()),
            data::UpdateGuest::NotFound => Ok(unknown_guest(jar)),
            data::UpdateGuest::EmailTaken(_) => render_me(
                &state,
                &guest,
                None,
                Some("That email address belongs to another guest. If they're you too, ask whoever runs this site to combine them.".into()),
            )
            .await,
        };
    };
    if guest.email.as_deref() == Some(new_email.as_str()) {
        return Ok(Redirect::to("/me?email=1").into_response());
    }
    let addr = new_email.clone();
    let site = state.site_name();
    let (subject, body) = match state
        .db(move |c| data::request_email_change(c, guest_id, &addr))
        .await?
    {
        data::RequestEmailChange::NotFound => return Ok(unknown_guest(jar)),
        data::RequestEmailChange::TooSoon(wait) => {
            let secs = wait.as_secs().max(1);
            let when = if secs <= 60 {
                "a minute".to_string()
            } else {
                format!("{} minutes", (secs + 59) / 60)
            };
            return render_me(
                &state,
                &guest,
                None,
                Some(format!(
                    "You asked for a change a moment ago. Try again in {when}."
                )),
            )
            .await;
        }
        data::RequestEmailChange::Pending { token } => (
            format!("Confirm your email for {site}"),
            format!(
                "Hi {name},\n\n\
                 To make this your email address on {site}, open this link within {hours} hours and press Confirm:\n\n\
                 {url}/email/confirm/{token}\n\n\
                 If you didn't ask for this, ignore this email; nothing changes.\n",
                name = guest.name,
                hours = data::EMAIL_CHANGE_VALID.as_hours(),
                url = state.public_url,
            ),
        ),
        data::RequestEmailChange::Taken => (
            format!("Someone tried to use your email on {site}"),
            format!(
                "Hi,\n\n\
                 Someone signed in to {site} tried to add this email address to their guest profile, but it \
                 already belongs to you there. Nothing has changed.\n\n\
                 If that was you, on another device or under another name, ask whoever runs {site} to combine \
                 your guests. Otherwise you can ignore this email.\n"
            ),
        ),
    };
    if let Err(e) = mailer.send(&new_email, &subject, body).await {
        tracing::error!("couldn't send email for guest {guest_id}: {e:#}");
        return render_me(
            &state,
            &guest,
            None,
            Some("We couldn't send email just now. Try again later.".into()),
        )
        .await;
    }
    Ok(Redirect::to("/me?email-sent=1").into_response())
}

/// The page behind a confirmation link. Opening the link only shows a
/// button: mail scanners follow links, and mustn't confirm on someone's
/// behalf.
async fn email_confirm_page(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    let pending = state
        .db(move |c| data::pending_email_change(c, &token))
        .await?;
    let ctx = match pending {
        Some((guest, email)) => {
            minijinja::context! { state => "confirm", name => guest.name, email => email }
        }
        None => minijinja::context! { state => "invalid" },
    };
    Ok(private_page(render(&state, "email_confirm.html", ctx)?))
}

async fn email_confirm(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    let ctx = match state
        .db(move |c| data::confirm_email_change(c, &token))
        .await?
    {
        data::ConfirmEmailChange::Done(guest) => {
            tracing::info!("guest {} confirmed a new email address", guest.id);
            minijinja::context! { state => "done", name => guest.name, email => guest.email }
        }
        data::ConfirmEmailChange::Invalid => minijinja::context! { state => "invalid" },
        data::ConfirmEmailChange::Taken => minijinja::context! { state => "taken" },
    };
    Ok(private_page(render(&state, "email_confirm.html", ctx)?))
}

/// Pages whose address is a secret: not cached, not sent on as a referrer.
fn private_page(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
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
    /// The same, split for large type: "Saturday, May 16" (with the year
    /// when it isn't this year) and "5:00 PM – 9:00 PM".
    day: String,
    time: String,
    location: String,
    response: Option<String>,
    counts: data::RsvpCounts,
    /// How many people each guest may bring, and who this guest is bringing.
    plus_one_limit: i64,
    plus_ones: i64,
    plus_one_names: String,
    /// Their note to the hosts.
    host_note: String,
    /// They kept their answer off the list other guests see.
    rsvp_private: bool,
    /// On the list: comments by others since they last opened the party,
    /// and whether its time or place changed since then.
    unseen_comments: i64,
    changed_since_seen: bool,
    over: bool,
    #[serde(skip)]
    over_at: DateTime,
    /// The guest can still answer: not cancelled, and not over for longer
    /// than the RSVP grace period.
    rsvp_open: bool,
    /// "Alice and Bob", "Alice, Bob and You" and so on.
    hosts: String,
    /// The guest viewing the page hosts this event.
    is_host: bool,
    cancelled: bool,
    /// What changed lately: a cancellation, or a new time or place.
    banner: Option<Banner>,
    /// The guest's RSVP for this event was just saved: say what landed.
    just_saved: bool,
    /// When the host wants answers by ("Thursday, July 1 at 12:00 PM"),
    /// and whether that's passed.
    rsvp_by: Option<String>,
    rsvp_by_passed: bool,
}

/// `?saved=ID` after an RSVP: which event's answer to confirm.
#[derive(Deserialize, Default)]
struct SavedQuery {
    saved: Option<i64>,
    /// Replying to this comment: the comment form becomes a reply to it.
    reply: Option<i64>,
    /// The comment they just posted, marked as posted.
    posted: Option<i64>,
    /// The comment they just edited, marked as saved.
    edited: Option<i64>,
    /// The comment they just deleted, with a button to undo it.
    deleted: Option<i64>,
    /// The comment they just brought back.
    restored: Option<i64>,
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
    fn for_event(
        event: &data::Event,
        changes: &[data::EventChange],
        over: bool,
        tz: &TimeZone,
    ) -> Option<Banner> {
        let mine = changes.iter().filter(|c| c.event_id == event.id);
        let status = mine.clone().find(|c| c.kind != data::ChangeKind::Edited);
        // Oldest first, so the first one to touch a field holds its original value.
        let moves: Vec<&data::EventChange> = mine
            .filter(|c| c.kind == data::ChangeKind::Edited)
            .collect();
        let moved = moves.last().copied();
        let changed = |c: &data::EventChange| {
            c.changed_at
                .to_zoned_datetime(tz.clone())
                .strftime("%b %-d")
                .to_string()
        };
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
            (Some(s), Some(m)) => {
                if (s.changed_at, s.id) > (m.changed_at, m.id) {
                    s
                } else {
                    m
                }
            }
            (Some(s), None) => s,
            (None, Some(m)) => m,
            (None, None) => return None,
        };
        if latest.kind == data::ChangeKind::Restored {
            return Some(Banner {
                kind: "restored",
                headline: "Back on".into(),
                detail: format!(
                    "It was cancelled, but it's happening: {}.",
                    describe_when(event.starts_at, event.ends_at)
                ),
                note: latest.note.clone(),
                changed: changed(latest),
            });
        }
        // Compare with the original plan, across every move so far.
        let orig_start = moves
            .iter()
            .find_map(|c| c.before.starts_at)
            .unwrap_or(event.starts_at);
        let orig_end = moves
            .iter()
            .find(|c| c.before.ends_changed)
            .map_or(event.ends_at, |c| c.before.ends_at);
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
            let now_at = if event.location.is_empty() {
                "no location given".to_string()
            } else {
                format!("at {}", event.location)
            };
            let was = if old.is_empty() {
                "no location".to_string()
            } else {
                old.clone()
            };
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
            note: moves
                .iter()
                .rev()
                .map(|c| c.note.clone())
                .find(|n| !n.is_empty())
                .unwrap_or_default(),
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
        state: &AppState,
    ) -> Self {
        let e = invite.event;
        let over = e.over_at() <= now;
        Self {
            banner: Banner::for_event(&e, changes, over, &state.tz),
            rsvp_open: !e.cancelled && now < state.rsvps_close_at(e.over_at()),
            cancelled: e.cancelled,
            is_host: invite.is_host,
            hosts: describe_hosts(&e.hosts, viewer_name, invite.is_host),
            over,
            over_at: e.over_at(),
            starts: describe_when(e.starts_at, None),
            when: describe_when(e.starts_at, e.ends_at),
            day: describe_day(e.starts_at, now),
            time: describe_time(e.starts_at, e.ends_at, now),
            id: e.id,
            title: e.title,
            plus_one_limit: e.plus_one_limit,
            location: e.location,
            response: invite.response,
            counts: invite.counts,
            plus_ones: invite.plus_ones,
            plus_one_names: invite.plus_one_names,
            host_note: invite.host_note,
            rsvp_private: invite.rsvp_private,
            unseen_comments: 0,
            changed_since_seen: false,
            just_saved: false,
            rsvp_by: e.rsvp_by.map(|d| describe_when(d, None)),
            rsvp_by_passed: e.rsvp_by.is_some_and(|d| d <= now),
        }
    }
}

/// A comment as the templates see it.
#[derive(Serialize)]
struct CommentView {
    id: i64,
    /// A reply, shown under the comment that starts its thread.
    reply: bool,
    /// The comment that starts its thread (its own id, if it does).
    thread: i64,
    /// For private comments: who besides the hosts can see it ("you", or
    /// the name of whoever started the thread).
    private_with: String,
    author: String,
    /// Written by the guest viewing the page.
    mine: bool,
    submitted: String,
    content: String,
    private: bool,
    /// A host's announcement.
    announcement: bool,
    /// Written by someone else since the guest last opened the page.
    new: bool,
    /// "Mar 3 at 2:05 PM" if its author edited it.
    edited: String,
    /// Deleted by its author: shown to them (to undo), and to others only
    /// as "Message deleted", for replies that aren't deleted.
    deleted: bool,
    /// Deleted, and others see "Message deleted" in its place (it has
    /// replies), rather than nothing.
    others_see_placeholder: bool,
    /// For an announcement: the one before it, if any.
    previous_announcement: Option<i64>,
}

fn invite_views(
    invites: Vec<data::GuestInvite>,
    viewer_name: &str,
    now: DateTime,
    changes: &[data::EventChange],
    state: &AppState,
) -> Vec<InviteView> {
    invites
        .into_iter()
        .map(|i| InviteView::new(i, viewer_name, now, changes, state))
        .collect()
}

/// The banner-worthy changes for a page of invitations.
fn changes_for(
    c: &duckdb::Connection,
    invites: &[data::GuestInvite],
) -> anyhow::Result<Vec<data::EventChange>> {
    let ids: Vec<i64> = invites.iter().map(|i| i.event.id).collect();
    data::banner_changes(c, &ids)
}

/// Lists hosts in plain English, with the viewer (if hosting) as "you" at
/// the end: "Alice", "Alice and Bob", "Alice, Bob and you".
pub(crate) fn describe_hosts(hosts: &[String], viewer_name: &str, viewer_is_host: bool) -> String {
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
    fn new(
        c: data::Comment,
        viewer_id: i64,
        tz: &TimeZone,
        since: Option<Timestamp>,
        starters: &HashMap<i64, (i64, String)>,
    ) -> Self {
        let (starter, starter_name) = c
            .parent_id
            .and_then(|p| starters.get(&p).cloned())
            .unwrap_or_else(|| (c.guest_id, c.author.clone()));
        let edited = c
            .edited_at
            .map(|t| {
                t.to_zoned_datetime(tz.clone())
                    .strftime("%b %-d at %-I:%M %p")
                    .to_string()
            })
            .unwrap_or_default();
        Self {
            id: c.id,
            edited,
            reply: c.parent_id.is_some(),
            thread: c.parent_id.unwrap_or(c.id),
            private_with: if starter == viewer_id {
                "you".to_string()
            } else {
                starter_name
            },
            new: c.guest_id != viewer_id && !c.deleted && since.is_some_and(|s| c.created_at > s),
            announcement: c.announcement,
            deleted: c.deleted,
            others_see_placeholder: false,
            previous_announcement: None,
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
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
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
pub(crate) fn describe_when(start: DateTime, end: Option<DateTime>) -> String {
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

/// "Saturday, May 16", or "Saturday, May 16, 2027" when it isn't this year.
fn describe_day(day: DateTime, now: DateTime) -> String {
    if day.year() == now.year() {
        day.strftime("%A, %B %-d").to_string()
    } else {
        day.strftime("%A, %B %-d, %Y").to_string()
    }
}

/// "5:00 PM", "5:00 PM – 9:00 PM", or with an end on another day
/// "8:00 PM – Sunday, May 17, 2:00 AM".
fn describe_time(start: DateTime, end: Option<DateTime>, now: DateTime) -> String {
    const TIME: &str = "%-I:%M %p";
    let mut s = start.strftime(TIME).to_string();
    match end {
        Some(end) if end.date() == start.date() => s += &format!(" – {}", end.strftime(TIME)),
        Some(end) => s += &format!(" – {}, {}", describe_day(end, now), end.strftime(TIME)),
        None => {}
    }
    s
}

/// The boundary between "recent" and "past": anything over before this is
/// lazy-loaded.
fn recent_cutoff(now: &ZonedDateTime) -> anyhow::Result<DateTime> {
    Ok(now.checked_sub(RECENT_DAYS.days())?.datetime())
}

async fn events(
    State(state): State<AppState>,
    jar: CookieJar,
    Query(q): Query<SavedQuery>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return signed_out(&state, jar, None, None);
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
            let ids: Vec<i64> = recent.iter().map(|i| i.event.id).collect();
            let unseen = data::unseen(c, guest_id, &ids)?;
            Ok((recent, has_past, (changes, unseen)))
        })
        .await?;
    let (changes, unseen) = changes;
    // Upcoming events go first, soonest first. Events that ended this week
    // start the "past" section, newest first, so they line up with the
    // lazily loaded older ones that follow.
    let (mut ended, upcoming): (Vec<_>, Vec<_>) =
        invite_views(recent, &guest.name, now.datetime(), &changes, &state)
            .into_iter()
            .map(|mut i| {
                i.just_saved = q.saved == Some(i.id);
                if let Some(&(comments, changed)) = unseen.get(&i.id) {
                    i.unseen_comments = comments;
                    i.changed_since_seen = changed;
                }
                i
            })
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
            calendar_url => state.calendar_link(&guest.calendar_token),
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
async fn feed(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    let found = state
        .db(move |c| {
            let Some(guest) = data::guest_by_feed_token(c, &token)? else {
                return Ok(None);
            };
            let invites = data::feed_invitations(c, guest.id, FEED_ENTRIES)?;
            let comments = data::feed_comments(c, guest.id, FEED_ENTRIES)?;
            let changes = data::feed_changes(c, guest.id, FEED_ENTRIES)?;
            let requests = data::feed_invite_requests(c, guest.id, FEED_ENTRIES as usize)?;
            Ok(Some((guest, invites, comments, changes, requests)))
        })
        .await?;
    let Some((guest, invites, comments, changes, requests)) = found else {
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
        let who = c.author.clone();
        let private = if c.private { " (private)" } else { "" };
        entries.push(FeedEntry {
            id: format!("{tag}:comment:{}", c.id),
            title: if c.announcement {
                format!("{who} announced, for {}", fc.event_title)
            } else {
                format!("{who} commented on {}{private}", fc.event_title)
            },
            // An edit makes it new to feed readers again.
            updated: c.edited_at.unwrap_or(c.created_at).to_string(),
            sort_key: c.created_at,
            link: format!("{base}/events/{}#comment-{}", c.event_id, c.id),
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
    for (r, title) in requests {
        let email = r
            .email
            .as_deref()
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        entries.push(FeedEntry {
            id: format!("{tag}:invite-request:{}", r.id),
            title: format!(
                "{} asked you to invite {} to {title}",
                r.requested_by_name, r.name
            ),
            updated: r.created_at.to_string(),
            sort_key: r.created_at,
            link: format!("{base}/events/{}/invite#requests", r.event_id),
            author: r.requested_by_name.clone(),
            summary: Some(format!(
                "{} would like {}{email} invited. Invite or decline them on the party's page.",
                r.requested_by_name, r.name
            )),
            content: None,
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.sort_key));
    entries.truncate(FEED_ENTRIES as usize);
    let updated = entries
        .first()
        .map(|e| e.sort_key)
        .unwrap_or_else(crate::clock::now);

    let xml = state
        .templates
        .get_template("feed.xml")?
        .render(minijinja::context! {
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
pub(crate) fn describe_change(change: &data::EventChange, event: &data::Event) -> (String, String) {
    let note = if change.note.is_empty() {
        String::new()
    } else {
        format!(" \u{201c}{}\u{201d}", change.note)
    };
    match change.kind {
        data::ChangeKind::Cancelled => (
            format!("Cancelled: {}", event.title),
            format!("This party is off.{note}"),
        ),
        data::ChangeKind::Restored => (
            format!("Back on: {}", event.title),
            format!(
                "It's happening after all: {}.{note}",
                describe_when(event.starts_at, event.ends_at)
            ),
        ),
        data::ChangeKind::Edited => {
            let b = &change.before;
            let mut what = Vec::new();
            if b.starts_at.is_some() || b.ends_changed {
                let old_end = if b.ends_changed {
                    b.ends_at
                } else {
                    event.ends_at
                };
                what.push(format!(
                    "Was {}.",
                    describe_when(b.starts_at.unwrap_or(event.starts_at), old_end)
                ));
            }
            if let Some(old) = &b.location {
                what.push(if old.is_empty() {
                    "No location before.".to_string()
                } else {
                    format!("Was at {old}.")
                });
            }
            if let Some(old) = &b.title {
                what.push(format!("Renamed from {old}."));
            }
            if b.description_changed {
                what.push("The description changed.".to_string());
            }
            let headline = match (
                b.starts_at.is_some() || b.ends_changed,
                b.location.is_some(),
            ) {
                (true, true) => "New time and place",
                (true, false) => "New time",
                (false, true) => "New place",
                _ => "Updated",
            };
            let mut now = describe_when(event.starts_at, event.ends_at);
            if !event.location.is_empty() {
                now += &format!(" at {}", event.location);
            }
            (
                format!("{headline}: {}", event.title),
                format!("Now {now}. {}{note}", what.join(" ")),
            )
        }
    }
}

/// The guest's calendar subscription: every party they're invited to or
/// hosting, as iCalendar. Keyed by the read-only feed token (calendar apps
/// can't send the cookie either); the URL ends in `.ics`, which some apps
/// insist on. Event links carry no token.
async fn calendar(
    State(state): State<AppState>,
    Path(file): Path<String>,
) -> Result<Response, WebError> {
    let Some(token) = file.strip_suffix(".ics") else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let token = token.to_string();
    let found = state
        .db(move |c| {
            let Some(guest) = data::guest_by_calendar_token(c, &token)? else {
                return Ok(None);
            };
            let invites = data::calendar_invitations(c, guest.id)?;
            let ids: Vec<i64> = invites.iter().map(|i| i.event.id).collect();
            let announcements = data::announcements(c, &ids)?;
            Ok(Some((guest, (invites, announcements))))
        })
        .await?;
    let Some((guest, (invites, announcements))) = found else {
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
            last_modified: i
                .last_change
                .or(i.invited_at)
                .unwrap_or_else(crate::clock::now),
            url: format!("{base}/events/{}", i.event.id),
            plus_ones: i.plus_ones,
            plus_one_names: &i.plus_one_names,
            announcements: announcements
                .iter()
                .filter(|a| a.event_id == i.event.id)
                .map(|a| {
                    let day = a
                        .created_at
                        .to_zoned_datetime(state.tz.clone())
                        .strftime("%b %-d");
                    format!("{}, {day}: {}", a.author, a.content.replace('\n', " "))
                })
                .collect(),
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
        return sign_in_first(&state, jar, "/events/past");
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
            invites => Serde(invite_views(page.invites, &guest.name, now.datetime(), &changes, &state)),
            next_offset => next_offset,
        },
    )
}

/// One event's page: the details, the rendered description and the
/// comments this guest may see. Only for invited guests.
/// The party's forms, each on its own page (`event_form.html`), so the
/// party's page has just the comment form. Hosts' pages 404 for guests and
/// the guest's "ask" page for hosts, like a party they aren't invited to.
async fn event_subpage(
    state: AppState,
    jar: CookieJar,
    event_id: i64,
    page: &'static str,
    notice: Option<&'static str>,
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
            let allowed = match page {
                "invite" | "restore" => invite.is_host,
                "ask" => !invite.is_host,
                _ => true,
            };
            if !allowed {
                return Ok(None);
            }
            let changes = data::banner_changes(c, &[event_id])?;
            let bring = if page == "bring" {
                data::bring_items(c, event_id)?
            } else {
                Vec::new()
            };
            let (requests, hosted) = match page {
                "invite" => (
                    data::pending_invite_requests(c, event_id)?,
                    data::hosted_parties(c, guest_id, event_id)?,
                ),
                _ => (Vec::new(), Vec::new()),
            };
            Ok(Some((invite, changes, bring, requests, hosted)))
        })
        .await?;
    let Some((invite, changes, bring, requests, hosted)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let is_host = invite.is_host;
    let heading = match page {
        "rsvp" => "Your RSVP",
        "bring" => "Who's bringing what",
        "invite" => "Invite people",
        "ask" => "Ask the host to invite someone",
        _ => "Put the party back on",
    };
    let hosted: Vec<_> = hosted
        .into_iter()
        .map(|h| minijinja::context! { id => h.id, title => h.title, when => h.starts_at.strftime("%b %-d, %Y").to_string(), to_invite => h.to_invite })
        .collect();
    let now = state.now();
    render(
        &state,
        "event_form.html",
        minijinja::context! {
            page => page,
            heading => heading,
            notice => notice,
            emailing => state.mailer.is_some(),
            guest => Serde(&guest),
            invite => Serde(InviteView::new(invite, &guest.name, now.datetime(), &changes, &state)),
            bring => Serde(bring.into_iter().map(|b| BringView::new(b, guest_id, is_host)).collect::<Vec<_>>()),
            requests => Serde(requests.iter().map(|r| RequestView::new(r, &state.tz)).collect::<Vec<_>>()),
            hosted => hosted,
            max_name => MAX_NAME_CHARS,
        },
    )
}

async fn rsvp_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    event_subpage(state, jar, event_id, "rsvp", None).await
}
#[derive(Deserialize, Default)]
struct BringQuery {
    /// What they just did: "added", "claim", "unclaim" or "remove".
    done: Option<String>,
}

async fn bring_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Query(q): Query<BringQuery>,
) -> Result<Response, WebError> {
    let notice = match q.done.as_deref() {
        Some("added") => Some("✓ Added to the list."),
        Some("claim") => Some("✓ Saved: you're bringing it."),
        Some("unclaim") => Some("✓ Saved: it's back on the list as still needed."),
        Some("remove") => Some("✓ Removed from the list."),
        _ => None,
    };
    event_subpage(state, jar, event_id, "bring", notice).await
}
async fn invite_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    event_subpage(state, jar, event_id, "invite", None).await
}
async fn ask_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    event_subpage(state, jar, event_id, "ask", None).await
}
async fn restore_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    event_subpage(state, jar, event_id, "restore", None).await
}

async fn event_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Query(q): Query<SavedQuery>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return sign_in_first(&state, jar, &format!("/events/{event_id}"));
    };
    let guest_id = guest.id;
    let found = state
        .db(move |c| {
            let Some(invite) = data::guest_invitation(c, guest_id, event_id)? else {
                return Ok(None);
            };
            let comments = data::comments_visible_to(c, guest_id, &[event_id])?;
            let since = data::mark_seen(c, guest_id, event_id, crate::clock::now())?;
            let bring = (
                data::bring_items(c, event_id)?,
                if invite.is_host {
                    data::hosted_parties(c, guest_id, event_id)?
                } else {
                    Vec::new()
                },
            );
            // Hosts see who's invited and how they all answered; guests see
            // who's going, except those who kept their answer private.
            let rsvps = data::rsvps_for_event(c, event_id)?;
            let going = data::Going::from_rsvps(&rsvps, guest_id);
            let guest_list = if invite.is_host { rsvps } else { Vec::new() };
            let changes = data::banner_changes(c, &[event_id])?;
            let secret = data::event_secret(c, event_id)?;
            // Hosts answer requests; guests see the ones they made.
            let requests = if invite.is_host {
                data::pending_invite_requests(c, event_id)?
            } else {
                data::my_invite_requests(c, event_id, guest_id)?
            };
            Ok(Some((
                invite,
                comments,
                (guest_list, going, secret),
                changes,
                requests,
                since,
                bring,
            )))
        })
        .await?;
    let Some((
        invite,
        comments,
        (guest_list, going, secret),
        changes,
        requests,
        since,
        (bring, hosted),
    )) = found
    else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let hosted: Vec<_> = hosted
        .into_iter()
        .map(|h| minijinja::context! { id => h.id, title => h.title, when => h.starts_at.strftime("%b %-d, %Y").to_string(), to_invite => h.to_invite })
        .collect();
    let now = state.now();
    let limit = invite.event.plus_one_limit;
    // The secret code: hosts always see it; guests until the party ends.
    // With none set, the page says whether that's on purpose: the host
    // ticked "No code needed", or (to the host only) that guests can't tell.
    let until = invite.event.secret_until();
    let open = !invite.event.cancelled && now.datetime() < until;
    let door_note = match (&*secret.code, secret.none_needed) {
        ("", true) if open => Some("none_needed"),
        ("", false) if open && invite.is_host => Some("unset"),
        _ => None,
    };
    let secret = (!secret.code.is_empty() && !invite.event.cancelled).then(|| {
        minijinja::context! {
            shown => invite.is_host || now.datetime() < until,
            code => if invite.is_host || now.datetime() < until { secret.code.clone() } else { String::new() },
            until => describe_when(until, None),
            no_end => invite.event.ends_at.is_none(),
        }
    });
    let description_html = render_markdown(&invite.event.description);
    let is_host = invite.is_host;
    // A deleted comment is gone, unless replies that aren't deleted still
    // hang off it: then it keeps the thread's place, without its words.
    // Its author still sees it, words and all, to undo it.
    let mut comments = comments;
    let live_replies: std::collections::HashSet<i64> = comments
        .iter()
        .filter(|c| !c.deleted)
        .filter_map(|c| c.parent_id)
        .collect();
    let shown_replies: std::collections::HashSet<i64> = comments
        .iter()
        .filter(|c| !c.deleted || c.guest_id == guest_id)
        .filter_map(|c| c.parent_id)
        .collect();
    comments.retain(|c| {
        !c.deleted
            || c.guest_id == guest_id
            || (c.parent_id.is_none() && shown_replies.contains(&c.id))
    });
    for c in comments.iter_mut().filter(|c| c.deleted) {
        if c.guest_id != guest_id {
            c.content.clear();
        }
        c.announcement = false;
    }
    let whats_new = since.map(|since| {
        WhatsNew::new(
            since,
            guest_id,
            &comments,
            &changes,
            &guest_list,
            &bring,
            &state.tz,
        )
    });
    // Newest thread first, each followed by its replies oldest first, so a
    // conversation reads top to bottom.
    let starters: HashMap<i64, (i64, String)> = comments
        .iter()
        .filter(|c| c.parent_id.is_none())
        .map(|c| (c.id, (c.guest_id, c.author.clone())))
        .collect();
    let mut threaded: Vec<data::Comment> = Vec::with_capacity(comments.len());
    let (roots, mut replies): (Vec<_>, Vec<_>) =
        comments.into_iter().partition(|c| c.parent_id.is_none());
    for root in roots.into_iter().rev() {
        let id = root.id;
        threaded.push(root);
        let (mine, rest): (Vec<_>, Vec<_>) =
            replies.into_iter().partition(|r| r.parent_id == Some(id));
        threaded.extend(mine);
        replies = rest;
    }
    let comments: Vec<CommentView> = threaded
        .into_iter()
        .map(|c| {
            let placeholder = c.deleted && c.parent_id.is_none() && live_replies.contains(&c.id);
            let mut v = CommentView::new(c, guest_id, &state.tz, since, &starters);
            v.others_see_placeholder = placeholder;
            v
        })
        .collect();
    // Announcements sit among the comments, each linking to the one before
    // it; the top of the page jumps to the latest, or lists them all.
    let mut comments = comments;
    let mut announced: Vec<i64> = comments
        .iter()
        .filter(|c| c.announcement)
        .map(|c| c.id)
        .collect();
    announced.sort_unstable();
    for c in comments.iter_mut().filter(|c| c.announcement) {
        c.previous_announcement = announced.iter().rev().find(|&&a| a < c.id).copied();
    }
    let announcements = minijinja::context! {
        count => announced.len(),
        latest => announced.last(),
    };
    // "Read them" goes straight to the first new comment down the page,
    // not to the comment form above them all.
    let first_new = comments.iter().find(|c| c.new).map(|c| c.id);
    // A long page shows its newest threads (and everything new since they
    // last looked); older threads fold away at the bottom, whole.
    let mut shown = comments
        .iter()
        .rposition(|c| c.new)
        .map_or(0, |last| last + 1)
        .max(COMMENTS_SHOWN);
    while shown < comments.len() && comments[shown].reply {
        shown += 1;
    }
    let folded = if comments.len() > COMMENTS_FOLD_OVER {
        comments.len().saturating_sub(shown)
    } else {
        0
    };
    let shown = comments.len() - folded;
    // "Reply" on a comment: a box to answer its thread opens under it.
    let replying_to = q.reply.and_then(|id| {
        let c = comments.iter().find(|c| c.id == id)?;
        let root = if c.reply {
            comments[..comments.iter().position(|x| x.id == id)?]
                .iter()
                .rev()
                .find(|x| !x.reply)?
        } else {
            c
        };
        Some(minijinja::context! {
            id => root.id,
            author => if root.mine { "you".to_string() } else { root.author.clone() },
            excerpt => root.content.clone(),
            private => root.private,
            private_with => root.private_with.clone(),
        })
    });
    let bring: Vec<BringView> = bring
        .into_iter()
        .map(|b| BringView::new(b, guest_id, is_host))
        .collect();
    render(
        &state,
        "event.html",
        minijinja::context! {
            guest => Serde(&guest),
            invite => Serde(InviteView { just_saved: q.saved == Some(event_id), ..InviteView::new(invite, &guest.name, now.datetime(), &changes, &state) }),
            description_html => minijinja::Value::from_safe_string(description_html),
            announcements => announcements,
            deleted => q.deleted,
            restored => q.restored,
            folded => folded,
            shown => shown,
            comments => Serde(&comments),
            replying_to => replying_to,
            posted => q.posted,
            edited => q.edited,
            whats_new => Serde(whats_new),
            first_new => first_new,
            bring => Serde(bring),
            hosted => hosted,
            guest_list => Serde(GuestListView::new(&guest_list, guest_id, &state.tz, limit)),
            going => Serde(going),
            secret => secret,
            door_note => door_note,
            requests => Serde(requests.iter().map(|r| RequestView::new(r, &state.tz)).collect::<Vec<_>>()),
            max_name => MAX_NAME_CHARS,
        },
    )
}

/// A request to invite someone, as the event page shows it.
#[derive(Serialize)]
struct RequestView {
    id: i64,
    by: String,
    name: String,
    email: String,
    /// "Jul 2".
    asked: String,
    /// "", "invited" or "declined".
    outcome: String,
}

impl RequestView {
    fn new(r: &data::InviteRequest, tz: &TimeZone) -> Self {
        Self {
            id: r.id,
            by: r.requested_by_name.clone(),
            name: r.name.clone(),
            email: r.email.clone().unwrap_or_default(),
            asked: r
                .created_at
                .to_zoned_datetime(tz.clone())
                .strftime("%b %-d")
                .to_string(),
            outcome: r.outcome.clone().unwrap_or_default(),
        }
    }
}

/// Threads longer than this fold their older comments away, leaving the
/// newest `COMMENTS_SHOWN` (or everything new since the guest last looked).
const COMMENTS_FOLD_OVER: usize = 8;
const COMMENTS_SHOWN: usize = 5;

/// "Since you last looked": what happened on the party since the guest last
/// opened its page.
#[derive(Serialize)]
struct WhatsNew {
    /// "Mar 3 at 6:05 PM".
    since: String,
    /// "the time changed", "Ben and Ana answered", "3 new comments", ...
    parts: Vec<String>,
    comments: usize,
}

impl WhatsNew {
    fn new(
        since: Timestamp,
        viewer: i64,
        comments: &[data::Comment],
        changes: &[data::EventChange],
        guest_list: &[data::Rsvp],
        bring: &[data::BringItem],
        tz: &TimeZone,
    ) -> Option<Self> {
        let mut what = Vec::new();
        for ch in changes.iter().filter(|c| c.changed_at > since) {
            let items: Vec<&str> = match ch.kind {
                data::ChangeKind::Cancelled => vec!["it was called off"],
                data::ChangeKind::Restored => vec!["it's back on"],
                data::ChangeKind::Edited => {
                    let mut v = Vec::new();
                    if ch.before.starts_at.is_some() || ch.before.ends_changed {
                        v.push("the time changed");
                    }
                    if ch.before.location.is_some() {
                        v.push("the place changed");
                    }
                    v
                }
            };
            for i in items {
                if !what.iter().any(|w: &String| w == i) {
                    what.push(i.to_string());
                }
            }
        }
        let answered: Vec<String> = guest_list
            .iter()
            .filter(|r| {
                r.guest.id != viewer
                    && r.response.is_some()
                    && r.responded_at.is_some_and(|t| t > since)
            })
            .map(|r| r.guest.name.clone())
            .collect();
        if !answered.is_empty() {
            what.push(format!("{} answered", describe_hosts(&answered, "", false)));
        }
        let brought = bring
            .iter()
            .filter(|b| b.added_by != viewer && b.created_at > since)
            .count();
        if brought > 0 {
            what.push(format!(
                "{} added to the bring list",
                count_of(brought, "thing")
            ));
        }
        let comments = comments
            .iter()
            .filter(|c| c.guest_id != viewer && !c.deleted && c.created_at > since)
            .count();
        if comments > 0 {
            what.push(count_of(comments, "new comment"));
        }
        (!what.is_empty()).then(|| Self {
            since: since
                .to_zoned_datetime(tz.clone())
                .strftime("%b %-d at %-I:%M %p")
                .to_string(),
            parts: what,
            comments,
        })
    }
}

/// "1 thing", "3 things".
fn count_of(n: usize, unit: &str) -> String {
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

/// A bring-list item as the party page shows it.
#[derive(Serialize)]
struct BringView {
    id: i64,
    what: String,
    /// Who's bringing it; empty if nobody yet.
    bringer: String,
    mine: bool,
    /// The viewer may take it off the list.
    removable: bool,
}

impl BringView {
    fn new(b: data::BringItem, viewer: i64, is_host: bool) -> Self {
        Self {
            id: b.id,
            mine: b.bringer == Some(viewer),
            removable: is_host || b.added_by == viewer,
            bringer: b.bringer_name.unwrap_or_default(),
            what: b.what,
        }
    }
}

#[derive(Deserialize)]
struct BringAddForm {
    #[serde(default)]
    what: String,
    /// Checkbox: they're bringing it themselves.
    #[serde(default)]
    bringing: Option<String>,
}

/// Adds something to a party's bring list.
async fn bring_add(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<BringAddForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    // Back to the list's own page, to add or claim more.
    let back = format!("/events/{event_id}/bring");
    let what = form.what.trim().to_string();
    if what.is_empty() {
        return Ok(ErrorPage::bad_request("Say what to bring.", back).into_response());
    }
    let (guest_id, bringing, now) = (guest.id, form.bringing.is_some(), crate::clock::now());
    let ok = state
        .db(move |c| {
            data::bring(
                c,
                event_id,
                guest_id,
                data::BringAction::Add {
                    what: &what,
                    bringing,
                },
                now,
            )
        })
        .await?;
    if !ok {
        let message = format!(
            "That couldn't be added: the party may be cancelled, or its list is full ({} things).",
            data::MAX_BRING_ITEMS
        );
        return Ok(ErrorPage::bad_request(message, back).into_response());
    }
    Ok(Redirect::to(&format!("{back}?done=added")).into_response())
}

#[derive(Deserialize)]
struct BringChangeForm {
    /// "claim", "unclaim" or "remove".
    #[serde(default)]
    action: String,
}

/// "I'll bring it", "Not anymore" or "Remove" on a bring-list item.
async fn bring_change(
    State(state): State<AppState>,
    jar: CookieJar,
    Path((event_id, item)): Path<(i64, i64)>,
    Form(form): Form<BringChangeForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    // Back to the list's own page, to add or claim more.
    let back = format!("/events/{event_id}/bring");
    let action = match form.action.as_str() {
        "claim" => data::BringAction::Claim(item),
        "unclaim" => data::BringAction::Unclaim(item),
        "remove" => data::BringAction::Remove(item),
        _ => return Ok(ErrorPage::bad_request("Pick what to do with it.", back).into_response()),
    };
    let (guest_id, now) = (guest.id, crate::clock::now());
    let ok = state
        .db(move |c| data::bring(c, event_id, guest_id, action, now))
        .await?;
    if !ok {
        return Ok(ErrorPage::bad_request(
            "That didn't change anything: someone may have said they'd bring it first, or it's gone.",
            back,
        )
        .into_response());
    }
    Ok(Redirect::to(&format!("{back}?done={}", form.action)).into_response())
}

#[derive(Deserialize)]
struct AskInviteForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: String,
}

/// A guest asking the hosts to invite someone: their own invitation, not a
/// plus-one. The hosts hear about it by email (when it's on) and in their
/// feed, and answer on the event page.
async fn ask_invite(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<AskInviteForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let back = format!("/events/{event_id}#ask");
    let name = form.name.trim().to_string();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Ok(ErrorPage::bad_request(
            format!("Give their name (up to {MAX_NAME_CHARS} characters)."),
            back,
        )
        .into_response());
    }
    let email = Some(form.email.trim().to_string()).filter(|e| !e.is_empty());
    if email.as_deref().is_some_and(|e| {
        !e.contains('@') || e.chars().count() > 254 || e.contains(char::is_whitespace)
    }) {
        return Ok(ErrorPage::bad_request(
            "That email address doesn't look right. It's optional, so you can leave it out.",
            back,
        )
        .into_response());
    }
    let guest_id = guest.id;
    let now = state.now().datetime();
    let (req_name, req_email) = (name.clone(), email.clone());
    let outcome = state
        .db(move |c| {
            let outcome =
                data::request_invite(c, event_id, guest_id, &req_name, req_email.as_deref(), now)?;
            let title = data::get_event(c, event_id)?
                .map(|e| e.title)
                .unwrap_or_default();
            Ok((outcome, title))
        })
        .await?;
    let (hosts, title) = match outcome {
        (data::RequestInvite::Requested(_, hosts), title) => (hosts, title),
        (data::RequestInvite::NotInvited, _) => return Ok(ErrorPage::not_found().into_response()),
        (data::RequestInvite::Closed, _) => {
            return Ok(ErrorPage::bad_request(
                "This party is over or cancelled, so there's nobody to invite.",
                back,
            )
            .into_response());
        }
        (data::RequestInvite::TooMany, _) => {
            let msg = format!(
                "You have {} requests waiting on the host already. Once they answer, you can ask for more.",
                data::MAX_PENDING_INVITE_REQUESTS
            );
            return Ok(ErrorPage::bad_request(msg, back).into_response());
        }
        (data::RequestInvite::AlreadyInvited(who), _) => {
            return Ok(ErrorPage::bad_request(
                format!("{who} is already invited, with that email address."),
                back,
            )
            .into_response());
        }
    };
    tracing::info!("guest {guest_id} asked the hosts of event {event_id} to invite someone");
    if let Some(mailer) = state.mailer.clone() {
        let site = state.site_name();
        let email_note = email
            .as_deref()
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        for host in hosts.iter().filter(|h| h.id != guest_id) {
            let Some(to) = host.email.clone() else {
                continue;
            };
            let subject = format!("{} asked you to invite {name} to {title}", guest.name);
            let body = format!(
                "Hi {host},\n\n{who} would like you to invite {name}{email_note} to {title}.\n\n\
                 Invite them or decline them here:\n{url}/events/{event_id}/invite#requests\n\n\
                 -- {site}\n",
                host = host.name,
                who = guest.name,
                url = state.public_url,
            );
            let mailer = mailer.clone();
            tokio::spawn(async move {
                if let Err(e) = mailer.send(&to, &subject, body).await {
                    tracing::error!(
                        "couldn't tell a host about an invite request on event {event_id}: {e:#}"
                    );
                }
            });
        }
    }
    Ok(back_to_event_page(event_id, "#ask"))
}

#[derive(Deserialize)]
struct InviteRequestedForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: String,
}

/// A host saying yes to a request: invites the person the usual way (a new
/// guest gets a link the host sends them), then marks the request done.
async fn invite_requested(
    State(state): State<AppState>,
    jar: CookieJar,
    Path((event_id, request_id)): Path<(i64, i64)>,
    Form(form): Form<InviteRequestedForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let invite = state
        .db(move |c| data::guest_invitation(c, guest_id, event_id))
        .await?;
    let Some(invite) = invite.filter(|i| i.is_host) else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let title = invite.event.title.clone();
    let line = format!("{} <{}>", form.name.trim(), form.email.trim());
    let rows = match parse_invite_lines(&line) {
        Ok(rows) if rows.len() == 1 => rows,
        _ => {
            let msg = "To invite someone, the site needs their email address. Add it below and press Invite.";
            return invite_result(
                &state,
                event_id,
                &title,
                &line,
                "",
                Some(msg.into()),
                Vec::new(),
            );
        }
    };
    let (now, resend) = (state.now().datetime(), state.mailer.is_some());
    let outcome = state
        .db(move |c| {
            let outcome = data::host_invite(c, event_id, guest_id, &rows, now, resend)?;
            let request = match &outcome {
                data::HostInviteOutcome::Done(_) => {
                    data::resolve_invite_request(c, event_id, request_id, "invited")?
                }
                _ => None,
            };
            Ok((outcome, request))
        })
        .await?;
    let (outcome, request) = outcome;
    match outcome {
        data::HostInviteOutcome::Done(done) => {
            tracing::info!(
                "guest {guest_id} invited someone a guest asked for, to event {event_id}"
            );
            send_invitations(&state, event_id, &done, &guest.name, None);
            if let Some(request) = request {
                crate::notify::request_invited(&state, request, guest.name.clone());
            }
            invite_result(&state, event_id, &title, "", "", None, done)
        }
        data::HostInviteOutcome::NotHost => Ok(ErrorPage::not_found().into_response()),
        data::HostInviteOutcome::Closed => {
            let msg = "This party is over or cancelled, so there's nothing to invite people to.";
            invite_result(
                &state,
                event_id,
                &title,
                &line,
                "",
                Some(msg.into()),
                Vec::new(),
            )
        }
        data::HostInviteOutcome::Rejected(msg) => {
            invite_result(&state, event_id, &title, &line, "", Some(msg), Vec::new())
        }
    }
}

/// A host saying no to a request.
async fn decline_requested(
    State(state): State<AppState>,
    jar: CookieJar,
    Path((event_id, request_id)): Path<(i64, i64)>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let done = state
        .db(move |c| {
            Ok(match data::guest_invitation(c, guest_id, event_id)? {
                Some(i) if i.is_host => Some(
                    data::resolve_invite_request(c, event_id, request_id, "declined")?.is_some(),
                ),
                _ => None,
            })
        })
        .await?;
    match done {
        None => Ok(ErrorPage::not_found().into_response()),
        Some(_) => Ok(Redirect::to(&format!("/events/{event_id}/invite#requests")).into_response()),
    }
}

/// The host's view of who's invited, grouped by answer.
#[derive(Serialize)]
struct GuestListView {
    rows: Vec<GuestListRow>,
    no_reply: usize,
    /// Going: invitees who said yes, plus who they're bringing.
    going: i64,
    plus_ones: i64,
}

#[derive(Serialize)]
struct GuestListRow {
    name: String,
    /// "yes", "maybe", "no" or "" for no reply.
    response: String,
    is_host: bool,
    is_you: bool,
    responded: String,
    plus_ones: i64,
    plus_one_names: String,
    /// Their note to the hosts.
    note: String,
    /// They asked that other guests not see their answer.
    private: bool,
    /// Bringing more than the event now allows (its limit was lowered).
    over_limit: bool,
}

impl GuestListView {
    fn new(
        rows: &[data::Rsvp],
        viewer_id: i64,
        tz: &jiff::tz::TimeZone,
        plus_one_limit: i64,
    ) -> Self {
        let yes = |r: &&data::Rsvp| r.response.as_deref() == Some("yes");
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
            going: rows.iter().filter(yes).count() as i64,
            plus_ones: rows.iter().filter(yes).map(|r| r.plus_ones).sum(),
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
                        .map(|t| {
                            t.to_zoned_datetime(tz.clone())
                                .strftime("%b %-d")
                                .to_string()
                        })
                        .unwrap_or_default(),
                    plus_ones: r.plus_ones,
                    plus_one_names: r.plus_one_names.clone(),
                    note: r.host_note.clone(),
                    private: r.private,
                    over_limit: r.plus_ones > plus_one_limit,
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
                Some(invite) if invite.is_host => {
                    Some((invite.event, data::rsvps_for_event(c, event_id)?))
                }
                _ => None,
            })
        })
        .await?;
    let Some((event, rows)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let body =
        crate::guest_csv::event_guest_list(&rows, &state.tz, crate::guest_csv::Audience::Host);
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
    /// How many people they're bringing (with "yes"); empty for none.
    #[serde(default)]
    plus_ones: String,
    #[serde(default)]
    plus_one_names: String,
    /// A note to the hosts; absent (the list's form) leaves it as it is.
    #[serde(default)]
    host_note: Option<String>,
    /// "Keep my answer private": present when ticked.
    #[serde(default)]
    private: Option<String>,
    /// Which page the form was on: "event" for the event's own page,
    /// anything else for the list.
    #[serde(default)]
    from: String,
}

/// Back to the event's card on the list, so the browser scrolls to it.
/// After an RSVP: back where they answered, saying what was saved.
fn rsvp_saved(event_id: i64, on_event_page: bool) -> Response {
    if on_event_page {
        Redirect::to(&format!("/events/{event_id}?saved={event_id}")).into_response()
    } else {
        Redirect::to(&format!("/events?saved={event_id}#event-{event_id}")).into_response()
    }
}

// ---- hosts inviting people by email ---------------------------------------

const MAX_INVITES_AT_ONCE: usize = 50;
const MAX_NAME_CHARS: usize = 4096;

#[derive(Deserialize)]
struct InviteForm {
    #[serde(default)]
    people: String,
    /// Optional: a note from the host, in the invitation emails.
    #[serde(default)]
    message: String,
}

/// One line of the result page.
#[derive(Serialize)]
struct InviteResultRow {
    name: String,
    email: String,
    /// Only for guests created just now, whose link the host must send.
    link: Option<String>,
}

/// A host invites people to their party by email. People already on the
/// site are matched by email; new emails become new guests, and the host
/// gets their link to send, since the site doesn't send email itself.
/// Existing guests' links are never shown: they're logins to every party
/// that guest is invited to.
async fn host_invite(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<InviteForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let invite = state
        .db(move |c| data::guest_invitation(c, guest_id, event_id))
        .await?;
    let Some(invite) = invite.filter(|i| i.is_host) else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let title = invite.event.title.clone();
    let rows = match parse_invite_lines(&form.people) {
        Ok(rows) => rows,
        Err(message) => {
            return invite_result(
                &state,
                event_id,
                &title,
                &form.people,
                &form.message,
                Some(message),
                Vec::new(),
            );
        }
    };
    let (now, resend) = (state.now().datetime(), state.mailer.is_some());
    let outcome = state
        .db(move |c| data::host_invite(c, event_id, guest_id, &rows, now, resend))
        .await?;
    let done = match outcome {
        data::HostInviteOutcome::Done(done) => done,
        data::HostInviteOutcome::NotHost => return Ok(ErrorPage::not_found().into_response()),
        data::HostInviteOutcome::Closed => {
            let msg = "This party is over or cancelled, so there's nothing to invite people to.";
            return invite_result(
                &state,
                event_id,
                &title,
                &form.people,
                &form.message,
                Some(msg.into()),
                Vec::new(),
            );
        }
        data::HostInviteOutcome::Rejected(msg) => {
            return invite_result(
                &state,
                event_id,
                &title,
                &form.people,
                &form.message,
                Some(msg),
                Vec::new(),
            );
        }
    };
    tracing::info!(
        "guest {guest_id} invited {} people to event {event_id}",
        done.len()
    );
    send_invitations(&state, event_id, &done, &guest.name, note(&form.message));
    invite_result(&state, event_id, &title, "", "", None, done)
}

/// Emails the invitation to those just invited, and again to those a host
/// invited again who hadn't answered (`data::RESEND_AFTER`).
fn send_invitations(
    state: &AppState,
    event_id: i64,
    done: &[data::HostInvited],
    host: &str,
    note: Option<String>,
) {
    let ids = |f: fn(&data::HostInvited) -> bool| {
        done.iter().filter(|d| f(d)).map(|d| d.guest.id).collect()
    };
    let (newly, again): (Vec<i64>, Vec<i64>) = (ids(|d| !d.already_invited), ids(|d| d.resent));
    crate::notify::invited(state, event_id, newly, Some(host.to_string()), note.clone());
    crate::notify::invited_again(state, event_id, again, Some(host.to_string()), note);
}

/// A host's optional note for invitation emails: None when blank.
fn note(message: &str) -> Option<String> {
    Some(message.trim().to_string()).filter(|m| !m.is_empty())
}

#[derive(Deserialize)]
struct InviteFromForm {
    #[serde(default)]
    from_event: i64,
    /// Checkbox: only the people who said yes.
    #[serde(default)]
    only_yes: Option<String>,
    /// Optional: a note from the host, in the invitation emails.
    #[serde(default)]
    message: String,
}

/// "Invite the guests from another party you hosted."
async fn host_invite_from(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<InviteFromForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let invite = state
        .db(move |c| data::guest_invitation(c, guest_id, event_id))
        .await?;
    let Some(invite) = invite.filter(|i| i.is_host) else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let title = invite.event.title.clone();
    let (from, only_yes, now, resend) = (
        form.from_event,
        form.only_yes.is_some(),
        state.now().datetime(),
        state.mailer.is_some(),
    );
    let outcome = state
        .db(move |c| data::host_invite_from(c, event_id, guest_id, from, only_yes, now, resend))
        .await?;
    let done = match outcome {
        data::HostInviteOutcome::Done(done) => done,
        data::HostInviteOutcome::NotHost => {
            let msg = "Pick one of the parties you hosted.";
            return invite_result(
                &state,
                event_id,
                &title,
                "",
                "",
                Some(msg.into()),
                Vec::new(),
            );
        }
        data::HostInviteOutcome::Closed => {
            let msg = "This party is over or cancelled, so there's nothing to invite people to.";
            return invite_result(
                &state,
                event_id,
                &title,
                "",
                "",
                Some(msg.into()),
                Vec::new(),
            );
        }
        data::HostInviteOutcome::Rejected(msg) => {
            return invite_result(&state, event_id, &title, "", "", Some(msg), Vec::new());
        }
    };
    tracing::info!(
        "guest {guest_id} invited {} people to event {event_id} from event {from}",
        done.len()
    );
    send_invitations(&state, event_id, &done, &guest.name, note(&form.message));
    invite_result(&state, event_id, &title, "", "", None, done)
}

fn invite_result(
    state: &AppState,
    event_id: i64,
    title: &str,
    people: &str,
    message: &str,
    error: Option<String>,
    done: Vec<data::HostInvited>,
) -> Result<Response, WebError> {
    let row = |d: &data::HostInvited, link: bool| InviteResultRow {
        name: d.guest.name.clone(),
        email: d.guest.email.clone().unwrap_or_default(),
        link: link.then(|| state.invite_link(&d.guest.token)),
    };
    let created: Vec<_> = done
        .iter()
        .filter(|d| d.created)
        .map(|d| row(d, true))
        .collect();
    let invited: Vec<_> = done
        .iter()
        .filter(|d| !d.created && !d.already_invited)
        .map(|d| row(d, false))
        .collect();
    let resent: Vec<_> = done
        .iter()
        .filter(|d| d.resent)
        .map(|d| row(d, false))
        .collect();
    let already: Vec<_> = done
        .iter()
        .filter(|d| d.already_invited && !d.resent)
        .map(|d| row(d, false))
        .collect();
    let failed = error.is_some();
    let mut resp = render(
        state,
        "invite_result.html",
        minijinja::context! {
            event_id => event_id,
            title => title,
            people => people,
            message => message,
            error => error,
            created => Serde(created),
            invited => Serde(invited),
            already => Serde(already),
            resent => Serde(resent),
            resend_after => data::RESEND_AFTER_TEXT,
            max_invites => MAX_INVITES_AT_ONCE,
            // Invitations go out by email: say so, so hosts don't send their own.
            emailing => state.mailer.is_some(),
        },
    )?;
    if failed {
        *resp.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(resp)
}

/// Reads the "Invite people" box: one person per line, as
/// `Name <email>`, `Name, email` (either order) or just `email`.
fn parse_invite_lines(text: &str) -> Result<Vec<data::HostInviteRow>, String> {
    let mut rows: Vec<data::HostInviteRow> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let l = raw.trim();
        if l.is_empty() {
            continue;
        }
        let (name, email) = if let Some((name, rest)) = l.rsplit_once('<')
            && let Some(email) = rest.trim().strip_suffix('>')
        {
            (Some(name), email)
        } else if let Some((a, b)) = l.split_once(',') {
            if b.contains('@') {
                (Some(a), b)
            } else {
                (Some(b), a)
            }
        } else {
            (None, l)
        };
        let email = email.trim();
        if !looks_like_email(email) {
            return Err(format!(
                "Line {line}: \"{l}\" doesn't have a valid email address."
            ));
        }
        let name = name
            .map(|n| n.trim().trim_matches('"').trim().to_string())
            .filter(|n| !n.is_empty());
        if name
            .as_ref()
            .is_some_and(|n| n.chars().count() > MAX_NAME_CHARS)
        {
            return Err(format!(
                "Line {line}: keep names under {MAX_NAME_CHARS} characters."
            ));
        }
        if rows.iter().any(|r| r.email.eq_ignore_ascii_case(email)) {
            continue;
        }
        rows.push(data::HostInviteRow {
            line,
            name,
            email: email.to_string(),
        });
    }
    if rows.is_empty() {
        return Err("Add at least one person: a name and email on each line.".into());
    }
    if rows.len() > MAX_INVITES_AT_ONCE {
        return Err(format!(
            "Invite up to {MAX_INVITES_AT_ONCE} people at a time."
        ));
    }
    Ok(rows)
}

fn looks_like_email(s: &str) -> bool {
    let Some((local, domain)) = s.rsplit_once('@') else {
        return false;
    };
    s.len() <= 254
        && !local.is_empty()
        && !s
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | ',' | '"'))
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

// ---- guests planning their own parties ---------------------------------------

const MAX_TITLE_CHARS: usize = 4096;

/// What the "Plan a party" form sends (and gets back to fix a mistake).
#[derive(Debug, Default, Deserialize, Serialize)]
struct NewEventForm {
    #[serde(default)]
    title: String,
    /// From `<input type="datetime-local">`: "2027-07-03T18:00".
    #[serde(default)]
    starts: String,
    /// Optional, same format; empty for none.
    #[serde(default)]
    ends: String,
    #[serde(default)]
    location: String,
    #[serde(default)]
    description: String,
    /// How many people each guest can bring; empty for the default.
    #[serde(default)]
    plus_ones: String,
    /// Optional "RSVP by", datetime-local like `starts`.
    #[serde(default)]
    rsvp_by: String,
    /// "Yes, that's the date": set when they confirm a party far ahead.
    #[serde(default)]
    far_ok: String,
    /// Editing only: a message for guests, shown with what changed.
    #[serde(default)]
    note: String,
    /// A door or gate code, shown to guests on the party's page only.
    #[serde(default)]
    secret_code: String,
    /// The "No code needed" checkbox: "on" when ticked.
    #[serde(default)]
    no_code: String,
}

async fn new_event_form(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return sign_in_first(&state, jar, "/events/new");
    };
    if !guest.can_create_events {
        return Ok(ErrorPage::cannot_create_events(state.host_requests).into_response());
    }
    render_new_event(&state, &guest, &NewEventForm::default(), None)
}

fn render_new_event(
    state: &AppState,
    guest: &data::Guest,
    form: &NewEventForm,
    error: Option<String>,
) -> Result<Response, WebError> {
    render_event_form(state, guest, form, error, None)
}

/// The "Plan a party" form, or with `editing` the same form for changing
/// that party (plus a note for guests, and cancelling it).
fn render_event_form(
    state: &AppState,
    guest: &data::Guest,
    form: &NewEventForm,
    error: Option<String>,
    editing: Option<&data::Event>,
) -> Result<Response, WebError> {
    let now = state.now().datetime();
    let failed = error.is_some();
    let failed_far = error
        .as_deref()
        .is_some_and(|e| e.contains("Yes, that's the date"));
    let mut resp = render(
        state,
        "new_event.html",
        minijinja::context! {
            guest => Serde(guest),
            form => Serde(form),
            error => error,
            // The earliest start the date picker offers.
            min_start => now.strftime("%Y-%m-%dT%H:%M").to_string(),
            max_title => MAX_TITLE_CHARS,
            default_plus_ones => data::DEFAULT_PLUS_ONES,
            max_plus_ones => data::MAX_PLUS_ONES,
            editing => editing.map(Serde),
            // The form failed only because the date is far off: offer the tick box.
            ask_far => failed_far,
        },
    )?;
    if failed {
        *resp.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(resp)
}

/// The event, if this guest hosts it.
async fn hosted_event(
    state: &AppState,
    guest_id: i64,
    event_id: i64,
) -> Result<Option<data::Event>, WebError> {
    let invite = state
        .db(move |c| data::guest_invitation(c, guest_id, event_id))
        .await?;
    Ok(invite.filter(|i| i.is_host).map(|i| i.event))
}

fn form_for(event: &data::Event) -> NewEventForm {
    let at = |d: DateTime| d.strftime("%Y-%m-%dT%H:%M").to_string();
    NewEventForm {
        title: event.title.clone(),
        starts: at(event.starts_at),
        ends: event.ends_at.map(at).unwrap_or_default(),
        location: event.location.clone(),
        description: event.description.clone(),
        plus_ones: event.plus_one_limit.to_string(),
        rsvp_by: event.rsvp_by.map(at).unwrap_or_default(),
        far_ok: String::new(),
        note: String::new(),
        // Not on `Event`; the edit form's handler fills them in.
        secret_code: String::new(),
        no_code: String::new(),
    }
}

fn party_over(event_id: i64) -> Response {
    ErrorPage::bad_request(
        "This party is over, so it can't be changed now.",
        format!("/events/{event_id}"),
    )
    .into_response()
}

/// A host changing their party on the site, like the admin's `event edit`.
async fn edit_event_form(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return sign_in_first(&state, jar, &format!("/events/{event_id}/edit"));
    };
    let Some(event) = hosted_event(&state, guest.id, event_id).await? else {
        return Ok(ErrorPage::not_found().into_response());
    };
    if event.over_at() <= state.now().datetime() {
        return Ok(party_over(event_id));
    }
    let door = state.db(move |c| data::event_secret(c, event_id)).await?;
    let no_code = if door.none_needed {
        "on".to_string()
    } else {
        String::new()
    };
    render_event_form(
        &state,
        &guest,
        &NewEventForm {
            secret_code: door.code,
            no_code,
            ..form_for(&event)
        },
        None,
        Some(&event),
    )
}

async fn edit_event(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<NewEventForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let Some(event) = hosted_event(&state, guest.id, event_id).await? else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let now = state.now().datetime();
    if event.over_at() <= now {
        return Ok(party_over(event_id));
    }
    let parsed = match validate_event(&form, now, Some(event.starts_at)) {
        Ok(parsed) => parsed,
        Err(message) => {
            return render_event_form(&state, &guest, &form, Some(message), Some(&event));
        }
    };
    let note: String = form.note.trim().to_string();
    let (secret, no_code) = (form.secret_code.clone(), !form.no_code.is_empty());
    let edit = data::EventEdit {
        title: Some(parsed.title),
        starts_at: Some(parsed.starts_at),
        ends_at: parsed.ends_at,
        clear_ends: parsed.ends_at.is_none(),
        location: Some(parsed.location),
        description: Some(parsed.description),
        plus_one_limit: Some(parsed.plus_one_limit),
        rsvp_by: parsed.rsvp_by,
        clear_rsvp_by: parsed.rsvp_by.is_none(),
        note,
    };
    let edited = state
        .db(move |c| {
            let outcome = data::edit_event(c, event_id, &edit)?;
            if matches!(outcome, data::EditOutcome::Edited(..)) {
                // Not a change guests are told about: it's only on the page.
                data::set_event_secret(c, event_id, &secret, no_code)?;
            }
            Ok(outcome)
        })
        .await?;
    match edited {
        data::EditOutcome::Edited(event, change) => {
            if let Some(change) = change {
                tracing::info!("guest {} edited event {event_id}", guest.id);
                crate::notify::changed(&state, event, change, Some(guest.id));
            }
            Ok(back_to_event_page(event_id, ""))
        }
        data::EditOutcome::NoSuchEvent => Ok(ErrorPage::not_found().into_response()),
        data::EditOutcome::Invalid(message) => {
            render_event_form(&state, &guest, &form, Some(message), Some(&event))
        }
    }
}

#[derive(Deserialize)]
struct NoteForm {
    #[serde(default)]
    note: String,
}

async fn cancel_event(
    state: State<AppState>,
    jar: CookieJar,
    path: Path<i64>,
    form: Form<NoteForm>,
) -> Result<Response, WebError> {
    set_cancelled(state, jar, path, form, true).await
}

async fn restore_event(
    state: State<AppState>,
    jar: CookieJar,
    path: Path<i64>,
    form: Form<NoteForm>,
) -> Result<Response, WebError> {
    set_cancelled(state, jar, path, form, false).await
}

/// A host calling their party off, or back on. Guests see the banner and
/// get an email (when it's on), as when the admin does it.
async fn set_cancelled(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(event_id): Path<i64>,
    Form(form): Form<NoteForm>,
    cancel: bool,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let Some(event) = hosted_event(&state, guest.id, event_id).await? else {
        return Ok(ErrorPage::not_found().into_response());
    };
    if event.over_at() <= state.now().datetime() {
        return Ok(party_over(event_id));
    }
    let note: String = form.note.trim().to_string();
    match state
        .db(move |c| data::set_cancelled(c, event_id, cancel, &note))
        .await?
    {
        data::CancelOutcome::Done(event, change) => {
            tracing::info!(
                "guest {} {} event {event_id}",
                guest.id,
                if cancel { "cancelled" } else { "restored" }
            );
            crate::notify::changed(&state, event, change, Some(guest.id));
            Ok(back_to_event_page(event_id, ""))
        }
        data::CancelOutcome::NoSuchEvent => Ok(ErrorPage::not_found().into_response()),
        // Pressed twice, or in two tabs: it's already the way they wanted.
        data::CancelOutcome::AlreadyThatWay(_) => Ok(back_to_event_page(event_id, "")),
    }
}

/// Creates a party for a guest the admin allowed to; they become its host.
async fn create_event(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<NewEventForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    if !guest.can_create_events {
        return Ok(ErrorPage::cannot_create_events(state.host_requests).into_response());
    }
    let parsed = match validate_new_event(&form, state.now().datetime()) {
        Ok(parsed) => parsed,
        Err(message) => return render_new_event(&state, &guest, &form, Some(message)),
    };
    let guest_id = guest.id;
    let (secret, no_code) = (form.secret_code.clone(), !form.no_code.is_empty());
    let outcome = state
        .db(move |c| {
            let created = data::create_event(
                c,
                data::NewEventRow {
                    title: &parsed.title,
                    starts_at: parsed.starts_at,
                    ends_at: parsed.ends_at,
                    location: &parsed.location,
                    description: &parsed.description,
                    plus_one_limit: parsed.plus_one_limit,
                    rsvp_by: parsed.rsvp_by,
                    host_ids: &[guest_id],
                    created_by: Some(guest_id),
                },
            )?;
            if let data::CreateEvent::Created(e) = &created {
                data::set_event_secret(c, e.id, &secret, no_code)?;
            }
            Ok(created)
        })
        .await?;
    match outcome {
        data::CreateEvent::Created(event) => {
            tracing::info!(
                "guest {guest_id} created event {} ({})",
                event.id,
                event.title
            );
            Ok(back_to_event_page(event.id, ""))
        }
        // The host is the guest themselves, who exists.
        data::CreateEvent::NoSuchHost(_) | data::CreateEvent::NoDefaultHost => {
            Ok(ErrorPage::internal().into_response())
        }
    }
}

struct ValidEvent {
    title: String,
    starts_at: DateTime,
    ends_at: Option<DateTime>,
    location: String,
    description: String,
    plus_one_limit: i64,
    rsvp_by: Option<DateTime>,
}

/// A party further ahead than this asks "is that the right date?" once.
const FAR_AHEAD_DAYS: i64 = 183;

/// Checks the form, with messages written for the guest filling it in.
fn validate_new_event(form: &NewEventForm, now: DateTime) -> Result<ValidEvent, String> {
    validate_event(form, now, None)
}

/// `validate_new_event`, for an edit too: `current_start` is the party's
/// start, which may stay as it is even once it has passed.
fn validate_event(
    form: &NewEventForm,
    now: DateTime,
    current_start: Option<DateTime>,
) -> Result<ValidEvent, String> {
    let title = form.title.trim().to_string();
    if title.is_empty() {
        return Err("Give your party a name.".into());
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("Keep the name under {MAX_TITLE_CHARS} characters."));
    }
    let parse = |s: &str| s.trim().parse::<DateTime>();
    let starts_at = parse(&form.starts).map_err(|_| "Pick a date and start time.".to_string())?;
    if starts_at <= now && Some(starts_at) != current_start {
        return Err("The start time has already passed. Pick a time in the future.".into());
    }
    let far = now
        .checked_add(SignedDuration::from_hours(FAR_AHEAD_DAYS * 24))
        .unwrap_or(now);
    if starts_at > far && Some(starts_at) != current_start && form.far_ok.is_empty() {
        return Err(format!(
            "{} is more than six months away. If that's right, tick \"Yes, that's the date\" and save again.",
            starts_at.strftime("%B %-d, %Y")
        ));
    }
    let ends_at = if form.ends.trim().is_empty() {
        None
    } else {
        let end = parse(&form.ends)
            .map_err(|_| "The end time isn't a valid date and time.".to_string())?;
        if end <= starts_at {
            return Err("The party has to end after it starts.".into());
        }
        Some(end)
    };
    let location = form.location.trim().to_string();
    if location.is_empty() {
        return Err(
            "Say where it is, so guests know where to go. Not decided yet? Write \"TBD\".".into(),
        );
    }
    let description = form.description.trim().to_string();
    let plus_one_limit = match form.plus_ones.trim() {
        "" => data::DEFAULT_PLUS_ONES,
        n => n
            .parse::<i64>()
            .ok()
            .filter(|n| (0..=data::MAX_PLUS_ONES).contains(n))
            .ok_or_else(|| {
                format!(
                    "Say how many people each guest can bring, from 0 to {}.",
                    data::MAX_PLUS_ONES
                )
            })?,
    };
    let rsvp_by = if form.rsvp_by.trim().is_empty() {
        None
    } else {
        let by = parse(&form.rsvp_by)
            .map_err(|_| "The RSVP-by time isn't a valid date and time.".to_string())?;
        if by > starts_at {
            return Err(
                "Ask for answers before the party starts, or leave \"RSVP by\" empty.".into(),
            );
        }
        Some(by)
    };
    Ok(ValidEvent {
        title,
        starts_at,
        ends_at,
        location,
        description,
        plus_one_limit,
        rsvp_by,
    })
}

/// "a day", "36 hours", "90 minutes": a grace period in words.
fn describe_duration(d: SignedDuration) -> String {
    let mins = d.as_secs() / 60;
    let plural = |n: i64, unit: &str| {
        if n == 1 {
            format!("1 {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    match mins {
        1440 => "a day".into(),
        m if m % 1440 == 0 => plural(m / 1440, "day"),
        m if m % 60 == 0 => plural(m / 60, "hour"),
        m if m > 0 => plural(m, "minute"),
        _ => plural(d.as_secs(), "second"),
    }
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
    let back = if form.from == "event" {
        format!("/events/{event_id}")
    } else {
        format!("/events#event-{event_id}")
    };
    let plus_ones = match form.plus_ones.trim() {
        "" => 0,
        n => match n.parse::<i64>() {
            Ok(n) if n >= 0 => n,
            _ => {
                return Ok(ErrorPage::bad_request(
                    "Say how many people you're bringing, as a number.",
                    back,
                )
                .into_response());
            }
        },
    };
    let names: String = form.plus_one_names.trim().to_string();
    let note: Option<String> = form.host_note.as_deref().map(|n| n.trim().to_string());
    let guest_id = guest.id;
    let now = state.now().datetime();
    let response = form.response.clone();
    let private = form.private.is_some();
    let grace = state.rsvp_grace;
    let outcome = state
        .db(move |c| {
            let answer = data::RsvpAnswer {
                response: &response,
                plus_ones,
                plus_one_names: &names,
                host_note: note.as_deref(),
                private,
            };
            data::set_rsvp(c, event_id, guest_id, &answer, now, grace)
        })
        .await?;
    Ok(match outcome {
        data::RsvpOutcome::Saved => rsvp_saved(event_id, form.from == "event"),
        data::RsvpOutcome::NotInvited => ErrorPage::not_found().into_response(),
        data::RsvpOutcome::EventOver => {
            ErrorPage::event_over(event_id, state.rsvp_grace).into_response()
        }
        data::RsvpOutcome::Cancelled => ErrorPage::event_cancelled(event_id).into_response(),
        data::RsvpOutcome::TooManyPlusOnes(limit) => {
            let message = match limit {
                0 => "This party is just for the people invited, so you can't bring anyone. You can ask the host to invite someone on the party's page.".to_string(),
                n => format!("You can bring up to {} to this party. For anyone else, ask the host to invite them on the party's page.", data::people(n)),
            };
            ErrorPage::bad_request(message, back).into_response()
        }
    })
}

#[derive(Deserialize)]
struct CommentForm {
    content: String,
    /// An HTML checkbox: present (as "on") when ticked, absent otherwise.
    #[serde(default)]
    private: Option<String>,
    /// Hosts only: mark it out as an announcement and email it to the guests.
    #[serde(default)]
    announce: Option<String>,
    /// A reply: the comment it answers (from `?reply=`); empty for none.
    #[serde(default)]
    parent: String,
}

/// "Edit" on one of your own comments: a page with its words to change.
async fn edit_comment_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Path((event_id, comment_id)): Path<(i64, i64)>,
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
            let Some(comment) =
                data::own_comment(c, comment_id, guest_id)?.filter(|x| x.event_id == event_id)
            else {
                return Ok(None);
            };
            Ok(Some((
                invite,
                data::banner_changes(c, &[event_id])?,
                comment,
            )))
        })
        .await?;
    let Some((invite, changes, comment)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let now = state.now();
    render(
        &state,
        "event_form.html",
        minijinja::context! {
            page => "edit_comment",
            heading => if comment.announcement { "Edit or delete your announcement" } else { "Edit or delete your comment" },
            guest => Serde(&guest),
            invite => Serde(InviteView::new(invite, &guest.name, now.datetime(), &changes, &state)),
            comment => minijinja::context! {
                id => comment.id, content => comment.content, private => comment.private,
                reply => comment.parent_id.is_some(), announcement => comment.announcement,
            },
        },
    )
}

#[derive(Deserialize)]
struct EditCommentForm {
    content: String,
}

async fn edit_comment(
    State(state): State<AppState>,
    jar: CookieJar,
    Path((event_id, comment_id)): Path<(i64, i64)>,
    Form(form): Form<EditCommentForm>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let content = form.content.trim().to_string();
    if content.is_empty() {
        let back = format!("/events/{event_id}/comments/{comment_id}/edit");
        return Ok(ErrorPage::bad_request("A comment can't be empty.", back).into_response());
    }
    let (guest_id, now) = (guest.id, crate::clock::now());
    let done = state
        .db(move |c| {
            // Only on this party, and only their own.
            if !data::own_comment(c, comment_id, guest_id)?.is_some_and(|x| x.event_id == event_id)
            {
                return Ok(false);
            }
            data::edit_comment(c, comment_id, guest_id, &content, now)
        })
        .await?;
    if !done {
        return Ok(ErrorPage::not_found().into_response());
    }
    Ok(back_to_event_page(
        event_id,
        &format!("?edited={comment_id}#comment-{comment_id}"),
    ))
}

/// "Delete" on one of your own comments. It's only marked deleted, so the
/// party page can offer to undo it.
async fn delete_comment(
    State(state): State<AppState>,
    jar: CookieJar,
    Path((event_id, comment_id)): Path<(i64, i64)>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let (guest_id, now) = (guest.id, crate::clock::now());
    let done = state
        .db(move |c| data::delete_comment(c, event_id, comment_id, guest_id, now))
        .await?;
    if !done {
        return Ok(ErrorPage::not_found().into_response());
    }
    tracing::info!("guest {guest_id} deleted comment {comment_id}");
    Ok(back_to_event_page(
        event_id,
        &format!("?deleted={comment_id}#comments"),
    ))
}

/// "Undo" after deleting a comment: it's back as it was.
async fn restore_comment(
    State(state): State<AppState>,
    jar: CookieJar,
    Path((event_id, comment_id)): Path<(i64, i64)>,
) -> Result<Response, WebError> {
    let Some(guest) = current_guest(&state, &jar).await? else {
        return Ok(unknown_guest(jar));
    };
    let guest_id = guest.id;
    let done = state
        .db(move |c| data::restore_comment(c, event_id, comment_id, guest_id))
        .await?;
    if !done {
        return Ok(ErrorPage::not_found().into_response());
    }
    Ok(back_to_event_page(
        event_id,
        &format!("?restored={comment_id}#comment-{comment_id}"),
    ))
}

/// Every announcement on a party, newest first.
async fn announcements_page(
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
            Ok(Some((
                invite,
                data::banner_changes(c, &[event_id])?,
                data::announcements(c, &[event_id])?,
            )))
        })
        .await?;
    let Some((invite, changes, announcements)) = found else {
        return Ok(ErrorPage::not_found().into_response());
    };
    let no_threads = HashMap::new();
    let announcements: Vec<CommentView> = announcements
        .into_iter()
        .rev()
        .map(|c| CommentView::new(c, guest_id, &state.tz, None, &no_threads))
        .collect();
    let now = state.now();
    render(
        &state,
        "event_form.html",
        minijinja::context! {
            page => "announcements",
            heading => "Announcements",
            guest => Serde(&guest),
            invite => Serde(InviteView::new(invite, &guest.name, now.datetime(), &changes, &state)),
            announcements => Serde(announcements),
        },
    )
}

/// Nothing lives at the comments' own address: someone who opens it (a
/// guessed or half-copied URL) gets the party page's comments.
async fn comments_page(Path(event_id): Path<i64>) -> Redirect {
    Redirect::to(&format!("/events/{event_id}#comments"))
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
    let (private, announce) = (form.private.is_some(), form.announce.is_some());
    let parent = form.parent.trim().parse::<i64>().ok();
    let guest_id = guest.id;
    let now = crate::clock::now();
    let text = content.clone();
    let added = state
        .db(move |c| {
            data::add_comment(
                c,
                event_id,
                guest_id,
                data::NewComment {
                    content: &content,
                    private,
                    announce,
                    parent,
                },
                now,
            )
        })
        .await?;
    match added {
        data::CommentAdded::NotInvited => Ok(ErrorPage::not_found().into_response()),
        data::CommentAdded::NoSuchComment => Ok(ErrorPage::bad_request(
            "That comment isn't here anymore, so there's nothing to reply to.",
            back,
        )
        .into_response()),
        // Back to the comment they just posted.
        data::CommentAdded::Added { id, announcement } => {
            if parent.is_some() {
                crate::notify::replied(&state, id, guest.name.clone(), text.clone());
            }
            if announcement {
                crate::notify::announced(&state, event_id, guest_id, guest.name.clone(), text);
            }
            Ok(back_to_event_page(
                event_id,
                &format!("?posted={id}#comment-{id}"),
            ))
        }
    }
}

/// Renders a full page or fragment template to an HTML response.
fn render(state: &AppState, template: &str, ctx: minijinja::Value) -> Result<Response, WebError> {
    let html = state
        .templates
        .get_template(template)?
        .render(with_site(state, ctx))?;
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
        css_first => css.first,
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

    fn cannot_create_events(can_ask: bool) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            template: "error.html",
            title: "You can't plan parties here yet".into(),
            message: if can_ask {
                "You can ask the person who runs this site to let you, on Your link and settings."
                    .into()
            } else {
                "Ask the person who runs this site to let you create parties.".into()
            },
            back: Some(if can_ask {
                ("/me#host".into(), "Ask to host parties".into())
            } else {
                ("/events".into(), "Back to your parties".into())
            }),
        }
    }

    fn event_over(event_id: i64, grace: SignedDuration) -> Self {
        let message = if grace.is_zero() {
            "RSVPs close once an event ends.".to_string()
        } else {
            format!(
                "RSVPs close {} after an event ends.",
                describe_duration(grace)
            )
        };
        Self {
            status: StatusCode::CONFLICT,
            template: "error.html",
            title: "That event is already over".into(),
            message,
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
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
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

#[cfg(test)]
mod new_event_tests {
    use super::*;

    fn form(title: &str, starts: &str, ends: &str) -> NewEventForm {
        NewEventForm {
            title: title.into(),
            starts: starts.into(),
            ends: ends.into(),
            location: "Maya's place".into(),
            ..Default::default()
        }
    }

    #[test]
    fn validates_the_form() {
        let now: DateTime = "2027-01-01T12:00".parse().unwrap();
        let ok = validate_new_event(&form(" Game night ", "2027-02-01T19:00", ""), now).unwrap();
        assert_eq!(ok.title, "Game night");
        assert_eq!(ok.ends_at, None);
        let ok = validate_new_event(
            &form("Game night", "2027-02-01T19:00", "2027-02-01T23:30"),
            now,
        )
        .unwrap();
        assert!(ok.ends_at.is_some());
        assert!(validate_new_event(&form("", "2027-02-01T19:00", ""), now).is_err());
        assert!(validate_new_event(&form("Game night", "", ""), now).is_err());
        assert!(
            validate_new_event(&form("Game night", "2026-12-01T19:00", ""), now).is_err(),
            "in the past"
        );
        assert!(
            validate_new_event(
                &form("Game night", "2027-02-01T19:00", "2027-02-01T18:00"),
                now
            )
            .is_err()
        );
        assert!(
            validate_new_event(
                &form(&"x".repeat(MAX_TITLE_CHARS + 1), "2027-02-01T19:00", ""),
                now
            )
            .is_err()
        );
        let nowhere = NewEventForm {
            location: "  ".into(),
            ..form("Game night", "2027-02-01T19:00", "")
        };
        assert!(
            validate_new_event(&nowhere, now)
                .err()
                .unwrap()
                .contains("TBD"),
            "where is required"
        );
    }

    #[test]
    fn an_edit_may_keep_a_start_that_has_passed() {
        let now: DateTime = "2027-02-06T19:00".parse().unwrap();
        let started = form("Game night", "2027-02-06T18:00", "2027-02-06T23:00");
        assert!(validate_new_event(&started, now).is_err());
        assert!(
            validate_event(&started, now, Some("2027-02-06T18:00".parse().unwrap())).is_ok(),
            "unchanged"
        );
        let moved_back = form("Game night", "2027-02-06T17:00", "2027-02-06T23:00");
        assert!(
            validate_event(&moved_back, now, Some("2027-02-06T18:00".parse().unwrap())).is_err()
        );
    }

    #[test]
    fn says_when_in_large_type() {
        let now: DateTime = "2027-01-01T12:00".parse().unwrap();
        let at = |s: &str| s.parse::<DateTime>().unwrap();
        assert_eq!(
            describe_day(at("2027-05-15T17:00"), now),
            "Saturday, May 15"
        );
        assert_eq!(
            describe_day(at("2028-05-15T17:00"), now),
            "Monday, May 15, 2028",
            "another year says so"
        );
        assert_eq!(describe_time(at("2027-05-15T17:00"), None, now), "5:00 PM");
        assert_eq!(
            describe_time(at("2027-05-15T17:00"), Some(at("2027-05-15T21:00")), now),
            "5:00 PM – 9:00 PM"
        );
        assert_eq!(
            describe_time(at("2027-05-15T20:00"), Some(at("2027-05-16T02:00")), now),
            "8:00 PM – Sunday, May 16, 2:00 AM"
        );
    }
}

#[cfg(test)]
mod invite_tests {
    use super::*;

    #[test]
    fn reads_the_invite_box() {
        let rows = parse_invite_lines(
            "Sam Rivera <Sam@Example.test>\n\n  Lena Novak, lena@example.test\nmei@example.test, Mei Chen\nana@example.test\nsam@example.test\n",
        )
        .unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.line, r.name.as_deref(), r.email.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, Some("Sam Rivera"), "Sam@Example.test"),
                (3, Some("Lena Novak"), "lena@example.test"),
                (4, Some("Mei Chen"), "mei@example.test"),
                (5, None, "ana@example.test"),
            ],
            "the repeat of Sam's email (any case) is dropped"
        );
        assert_eq!(
            parse_invite_lines("\"Ben O.\" <ben@example.test>").unwrap()[0]
                .name
                .as_deref(),
            Some("Ben O.")
        );
    }

    #[test]
    fn rejects_bad_lines() {
        assert!(parse_invite_lines("").is_err());
        assert!(parse_invite_lines("Sam Rivera").is_err());
        assert!(parse_invite_lines("Sam <sam@localhost>").is_err());
        assert!(parse_invite_lines("Sam <sam @example.test>").is_err());
        let many: String = (0..=MAX_INVITES_AT_ONCE)
            .map(|i| format!("g{i}@example.test\n"))
            .collect();
        assert!(parse_invite_lines(&many).is_err());
    }
}

#[cfg(test)]
mod rsvp_grace_tests {
    use super::*;

    #[test]
    fn grace_periods_read_naturally() {
        assert_eq!(describe_duration(SignedDuration::from_hours(24)), "a day");
        assert_eq!(describe_duration(SignedDuration::from_hours(48)), "2 days");
        assert_eq!(
            describe_duration(SignedDuration::from_hours(36)),
            "36 hours"
        );
        assert_eq!(describe_duration(SignedDuration::from_hours(1)), "1 hour");
        assert_eq!(
            describe_duration(SignedDuration::from_mins(90)),
            "90 minutes"
        );
    }

    #[test]
    fn rsvps_close_after_the_grace_period() {
        let over: DateTime = "2027-07-03T23:00".parse().unwrap();
        let close = crate::state::rsvps_close_at(over, SignedDuration::from_hours(24));
        assert_eq!(close, "2027-07-04T23:00".parse().unwrap());
        assert_eq!(
            crate::state::rsvps_close_at(over, SignedDuration::ZERO),
            over
        );
        assert_eq!(
            crate::state::rsvps_close_at(DateTime::MAX, SignedDuration::from_hours(1)),
            DateTime::MAX
        );
    }
}
