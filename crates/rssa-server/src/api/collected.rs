//! What crawls collected, as the feeds said it — the `event` table.
//!
//! Served at `/api/v1/event` in the singular because `/api/v1/events` is the
//! server-sent event stream, which predates this table and is a different
//! thing: that is what the daemon is doing now, this is what it has gathered.

use super::{ApiResult, AppState};
use axum::extract::{Query, State};
use axum::Json;
use rssa_core::model::Event;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// Only what this feed (URL or id) collected.
    pub feed: Option<String>,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<Event>>> {
    let uri = match &query.feed {
        Some(f) => Some(super::feeds::resolve(&state, f).await?.id),
        None => None,
    };
    Ok(Json(
        state
            .engine
            .store
            .events()
            .list(uri.as_ref(), query.limit, query.offset)
            .await?,
    ))
}
