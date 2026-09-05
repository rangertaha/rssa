//! The HTTP API.
//!
//! Every `rssa` CLI verb and every TUI action is one call here — the clients
//! hold no logic and never touch the database. `GET /api/v1/events` is the live
//! stream the TUI's meters run on.

/// Distinguish "the caller sent null" from "the caller sent nothing".
///
/// A `PATCH` body names only what it wants to change, so a plain
/// `Option<T>` cannot express "clear this field": `None` already means "not
/// sent". `Option<Option<T>>` with this deserializer does — `None` is absent,
/// `Some(None)` is an explicit null, `Some(Some(v))` is a value.
///
/// It lives here because it is needed by more than one resource. Topics had it
/// and feeds did not, so a feed's title could be set but never cleared: sending
/// `null` returned 200 and silently changed nothing, and `""` stored an empty
/// title that `adopt_title` would then refuse to replace, leaving the feed
/// permanently unnamed. Use this for every nullable field a PATCH accepts.
pub(crate) fn some_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    use serde::Deserialize;
    Option::<T>::deserialize(deserializer).map(Some)
}

mod domains;
mod events;
mod feeds;
mod items;
mod plugins;
mod topics;

use crate::engine::Engine;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use serde::Serialize;
use std::sync::Arc;

/// Everything a handler needs.
#[derive(Clone)]
pub struct AppState {
    pub engine: Engine,
}

/// Build the router.
pub fn router(engine: Engine) -> Router {
    // Through `ServerConfig::token`, so the middleware and the validator can
    // never disagree about whether a blank token counts as one.
    let token = engine.config.server.token().map(str::to_owned);
    let state = AppState { engine };

    let api = Router::new()
        .route("/plugins", get(plugins::list))
        .route("/stats", get(stats))
        .route("/events", get(events::stream))
        .route("/domains", get(domains::list).post(domains::create))
        .route(
            "/domains/{id}",
            get(domains::get)
                .patch(domains::update)
                .delete(domains::delete),
        )
        .route("/domains/{id}/scan", post(domains::scan))
        .route("/feeds", get(feeds::list).post(feeds::create))
        .route(
            "/feeds/{id}",
            get(feeds::get).patch(feeds::update).delete(feeds::delete),
        )
        .route("/feeds/{id}/fetch", post(feeds::fetch_now))
        .route("/feeds/{id}/runs", get(feeds::runs))
        .route("/items", get(items::list))
        .route("/items/{id}", get(items::get))
        .route("/items/{id}", patch(items::update))
        .route("/search", get(items::search))
        .route(
            "/items/{id}/topics/{topic}",
            post(items::tag).delete(items::untag),
        )
        .route("/topics", get(topics::list).post(topics::create))
        .route("/topics/{id}", get(topics::get).patch(topics::update))
        .route("/topics/{id}", delete(topics::delete))
        .route("/topics/{id}/rename", post(topics::rename))
        .with_state(state.clone());

    let api = match token {
        Some(token) => api.layer(axum::middleware::from_fn_with_state(
            Arc::new(token),
            require_bearer,
        )),
        None => api,
    };

    // No CORS layer, deliberately.
    //
    // This used to be `CorsLayer::permissive()`, which is
    // `Access-Control-Allow-Origin: *` with any method and any header, applied
    // outside the bearer-token middleware. Nothing rssa ships is a browser —
    // the CLI and the TUI are native HTTP clients, and the same-origin policy
    // does not apply to them — so those headers bought nothing and cost the
    // whole database.
    //
    // The default deployment is loopback with no token, which `Config::validate`
    // treats as safe: a non-loopback listener refuses to start without one. That
    // reasoning holds only because a remote attacker cannot reach 127.0.0.1 —
    // and permissive CORS handed the reach to every web page the user had open.
    // `fetch('http://127.0.0.1:8787/api/v1/items')` from any site read every
    // stored article, and a preflighted `DELETE /api/v1/domains/{id}` removed a
    // site with all its feeds and items.
    //
    // If a browser client is ever wanted, add an explicit allow-list of origins
    // from the config. Do not reintroduce `permissive()`.
    Router::new()
        .route("/healthz", get(health))
        .nest("/api/v1", api)
        .layer(tower_http::trace::TraceLayer::new_for_http())
        // A panicking handler answers 500 rather than dropping the connection.
        //
        // Handlers call plugins — `downloader.health()` behind
        // `GET /api/v1/plugins`, `downloader.accepts()` behind
        // `POST /api/v1/feeds` — and without this a panicking third-party
        // downloader took those endpoints out of service with no response at
        // all, while every other endpoint answered normally. That is the same
        // silent partial failure the engine's `lane::guarded` exists for, and
        // one layer covers every handler there will ever be, which a rule about
        // wrapping each call does not.
        .layer(tower_http::catch_panic::CatchPanicLayer::new())
        .with_state(state)
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

async fn stats(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.engine.metrics().await)
}

/// Reject requests without the configured bearer token.
async fn require_bearer(
    State(token): State<Arc<String>>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    match presented {
        Some(p) if constant_time_eq(p.as_bytes(), token.as_bytes()) => next.run(request).await,
        _ => ApiError::unauthorized().into_response(),
    }
}

/// Compare two secrets without leaking their contents *or their length*.
///
/// The obvious version returns early when the lengths differ, which lets an
/// attacker recover the token's length by timing requests with candidates of
/// increasing size — a useful head start before guessing any content. Hashing
/// both sides to a fixed width first removes length from the comparison
/// entirely, and the digests are then compared in constant time.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let a = blake3::hash(a);
    let b = blake3::hash(b);
    a.as_bytes()
        .iter()
        .zip(b.as_bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// The error body every failing endpoint returns.
#[derive(Debug, Serialize)]
pub struct ApiError {
    pub error: String,
    #[serde(skip)]
    pub status: StatusCode,
}

impl ApiError {
    pub fn unauthorized() -> Self {
        Self {
            error: "missing or invalid bearer token".into(),
            status: StatusCode::UNAUTHORIZED,
        }
    }

    pub fn not_found(what: impl std::fmt::Display) -> Self {
        Self {
            error: format!("{what} not found"),
            status: StatusCode::NOT_FOUND,
        }
    }

    pub fn bad_request(msg: impl std::fmt::Display) -> Self {
        Self {
            error: msg.to_string(),
            status: StatusCode::BAD_REQUEST,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status;
        (status, Json(serde_json::json!({ "error": self.error }))).into_response()
    }
}

/// Map framework errors onto sensible HTTP statuses, so the CLI can report
/// "already tracked" as a user mistake rather than a server fault.
impl From<rssa_core::Error> for ApiError {
    fn from(e: rssa_core::Error) -> Self {
        use rssa_core::Error as E;
        let status = match &e {
            E::NotFound(_) => StatusCode::NOT_FOUND,
            E::Invalid(_) | E::Schedule { .. } | E::UnknownPlugin { .. } => StatusCode::BAD_REQUEST,
            E::Config(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            error: e.to_string(),
            status,
        }
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_comparison_is_still_correct() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn the_comparison_does_the_same_work_whatever_the_length() {
        // The property the doc comment promises: a wrong candidate of the wrong
        // length must not be distinguishable from a wrong candidate of the
        // right length by how much work the comparison does. Both hash to 32
        // bytes and both compare all 32.
        let token = b"a-sufficiently-long-token";
        for candidate in [
            b"x".as_slice(),
            b"xx",
            b"a-sufficiently-long-toke!",
            &[0u8; 4096],
        ] {
            assert!(!constant_time_eq(candidate, token));
        }
    }
}
