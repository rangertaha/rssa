//! Event endpoints — what `rssa event` calls, and what the TUI lists.
//!
//! An event is addressed by its URL, percent-encoded as one path segment:
//! `GET /api/v1/events/https%3A%2F%2Fexample.com%2Fstory`. The live event
//! stream is `/api/v1/stream`, a different thing: that is what the daemon is
//! doing now, this is what it has collected.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::Json;
use rssa_core::model::Event;
use rssa_store::repo::EventFilter;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// Only what this feed (URL or id) collected.
    pub feed: Option<String>,
    /// Only what this site's feeds collected.
    pub domain: Option<String>,
    /// Only what was collected at or after this moment.
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub unread: bool,
    #[serde(default)]
    pub starred: bool,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_limit() -> usize {
    50
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<Event>>> {
    // A feed URL or id, and a domain host or id, so the client can pass
    // whichever it has.
    let uri = match &query.feed {
        Some(f) => Some(super::feeds::resolve(&state, f).await?.id),
        None => None,
    };
    let domain = match &query.domain {
        Some(d) => Some(super::domains::resolve(&state, d).await?.id),
        None => None,
    };
    let filter = EventFilter {
        uri,
        domain,
        since: query.since,
        unread_only: query.unread,
        starred_only: query.starred,
        limit: query.limit,
        offset: query.offset,
    };
    Ok(Json(state.engine.store.events().list(&filter).await?))
}

pub async fn get(State(state): State<AppState>, Path(url): Path<String>) -> ApiResult<Json<Event>> {
    state
        .engine
        .store
        .events()
        .get(&url)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("event `{url}`")))
}

#[derive(Debug, Deserialize)]
pub struct UpdateRequest {
    pub read: Option<bool>,
    pub starred: Option<bool>,
    /// A person's verdict on the event; `null` leaves it alone.
    pub valid: Option<bool>,
}

pub async fn update(
    State(state): State<AppState>,
    Path(url): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<Event>> {
    state
        .engine
        .store
        .events()
        .set_flags(&url, request.read, request.starred, request.valid)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("event `{url}`")))
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    #[serde(flatten)]
    pub event: Event,
    pub score: f64,
}

pub async fn search(
    State(state): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Vec<SearchResult>>> {
    if query.q.trim().is_empty() {
        return Err(ApiError::bad_request("a search needs a query"));
    }
    let hits = state
        .engine
        .store
        .events()
        .search(&query.q, query.limit)
        .await?;
    Ok(Json(
        hits.into_iter()
            .map(|h| SearchResult {
                event: h.event,
                score: h.score,
            })
            .collect(),
    ))
}
