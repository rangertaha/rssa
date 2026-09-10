//! The review queue and the classifier — what `rssa mapping` and
//! `rssa classifier` call, and what an agent reviews through MCP.
//!
//! A mapping is one value an item carried and what the classifier made of
//! it; see `rssa_core::classify` for the whole idea. These endpoints list the
//! queue, record a verdict, and train and reindex the models. Nothing here
//! decides anything itself.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::Json;
use rssa_core::model::{
    ClassifierStatus, Mapping, MappingDecision, MappingFilter, MappingId, Review, TrainReport,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// `unreviewed`, `valid` or `invalid`. Absent lists every row.
    pub status: Option<String>,
    /// `proposed`, `mapped`, `created` or `none`.
    pub decision: Option<String>,
    pub property: Option<String>,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<Mapping>>> {
    let decision = match &query.decision {
        Some(d) => Some(MappingDecision::parse(d).ok_or_else(|| {
            ApiError::bad_request(format!(
                "decision must be proposed, mapped, created or none, not `{d}`"
            ))
        })?),
        None => None,
    };
    let filter = MappingFilter {
        status: query.status,
        decision,
        property: query.property,
        limit: query.limit,
        offset: query.offset,
    };
    Ok(Json(state.engine.store.mappings().list(&filter).await?))
}

pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Mapping>> {
    state
        .engine
        .store
        .mappings()
        .get(&MappingId::new(&id))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("mapping `{id}`")))
}

/// Record a verdict and apply it. A verdict that cannot be applied — a
/// target the catalog allows no relationship to, an ambiguous one with no
/// relation named — is a 400 and nothing is stored.
pub async fn review(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(review): Json<Review>,
) -> ApiResult<Json<Mapping>> {
    Ok(Json(
        state
            .engine
            .store
            .mappings()
            .review(&MappingId::new(&id), &review)
            .await?,
    ))
}

pub async fn status(State(state): State<AppState>) -> ApiResult<Json<ClassifierStatus>> {
    Ok(Json(state.engine.store.classifiers().status().await?))
}

/// Refit the models on every reviewed row. Fast — a few thousand rows fit in
/// well under a second — so it answers inline.
pub async fn train(State(state): State<AppState>) -> ApiResult<Json<TrainReport>> {
    Ok(Json(state.engine.store.classifiers().train().await?))
}

/// Re-embed everything not in the current embedder's space.
///
/// Answers when it is done. With the built-in hasher that is quick; with a
/// model over HTTP it is one round trip per two hundred objects, and a large
/// archive takes minutes — run it from the CLI, which waits.
pub async fn reindex(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let done = state.engine.store.classifiers().reindex().await?;
    Ok(Json(serde_json::to_value(done).unwrap_or_default()))
}
