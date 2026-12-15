use std::fmt::Display;

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderValue, Uri},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use axum_extra::{
    TypedHeader,
    extract::Form,
    extract::cookie::CookieJar,
    headers::{Authorization, authorization::Bearer},
};
use party::{data::EnrollForm, data::TokenLookup, state::AppState};
use serde::{Deserialize, Serialize};
use tower_http::{
    cors::CorsLayer,
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                format!("{}=debug,tower_http=debug", env!("CARGO_CRATE_NAME")).into()
            }),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();
    let mut env: minijinja::Environment<'static> = minijinja::Environment::new();
    env.set_loader(minijinja::path_loader("public/templates"));
    let serve_dir =
        ServeDir::new("public").not_found_service(ServeFile::new("public/not-found.html"));
    let router = Router::new()
        .route("/auth", get(auth))
        .route("/enroll", post(enroll))
        .route("/events", get(events))
        .fallback_service(serve_dir)
        .method_not_allowed_fallback(not_found)
        .layer(TraceLayer::new_for_http())
        .layer(
            CorsLayer::new()
                .allow_origin("https://freemasen.com".parse::<HeaderValue>().unwrap())
                .allow_private_network(true),
        )
        .with_state(AppState::new(Vec::new(), env, "data.duckdb"));

    let listener = tokio::net::TcpListener::bind("0.0.0.0:6565").await.unwrap();
    axum::serve(listener, router).await.unwrap();
    Ok(())
}

#[axum::debug_handler]
async fn auth(
    state: State<party::state::AppState>,
    jar: CookieJar,
    uri: Uri,
    auth: Option<TypedHeader<Authorization<Bearer>>>,
) -> (CookieJar, Response) {
    let Some(bearer) = auth else {
        return (jar, not_found().await);
    };
    match state.lookup_token(bearer.token().to_string()).await {
        Ok(TokenLookup::Generic) => {
            let dest = format!(
                "{}://{}/enroll.html",
                uri.scheme_str().unwrap_or("https"),
                uri.authority().unwrap()
            );
            (jar, IntoResponse::into_response(Redirect::to(&dest)))
        }
        Ok(TokenLookup::User(user)) => (jar, IntoResponse::into_response(Json(user))),
        Ok(TokenLookup::NotFound) => (jar, not_found().await),
        Err(e) => (jar, ErrorJson::new_response(&e)),
    }
}

#[axum::debug_handler]
async fn enroll(state: State<party::state::AppState>, Form(form): Form<EnrollForm>) -> Response {
    let user = match state.store_new_user(form).await {
        Ok(user) => user,
        Err(e) => return ErrorJson::new_response(&e)
    };
    IntoResponse::into_response(Json(user))
}

async fn events(State(state): State<party::state::AppState>) -> Response {
    let temp = match state.template_env.get_template("events.html") {
        Ok(t) => t,
        Err(e) => {
            return ErrorJson::new_response(&format_args!(
                "failed to find event.html template: {e}"
            ));
        }
    };
    let events = match state.get_events(0).await {
        Ok(events) => events,
        Err(e) => {
            return ErrorJson::new_response(&format_args!(
                "to lookup events: {e}"
            ));
        }
    };
    let r = match temp.render(minijinja::context! {
        events => events,
    }) {
        Ok(t) => t,
        Err(e) => return ErrorJson::new_response(&format_args!(
            "failed to find event.html template: {e}"
        ))
    };
    Response::new(Body::new(r))
}

async fn not_found() -> Response {
    let f = match axum_extra::response::FileStream::from_path("public/not-found.html").await {
        Ok(f) => f,
        Err(e) => {
            return ErrorJson::new_response(&format_args!("error reading not-found.html: {e}"));
        }
    };

    Response::new(Body::from_stream(f.stream))
}

#[derive(Debug, Serialize, Deserialize)]
struct ErrorJson {
    error: String,
}

impl ErrorJson {
    fn new_response(error: &dyn Display) -> Response {
        Json(ErrorJson {
            error: error.to_string(),
        })
        .into_response()
    }
}
