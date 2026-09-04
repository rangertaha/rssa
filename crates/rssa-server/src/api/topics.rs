//! Topic endpoints — what `rssa topic` calls.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, State};
use axum::Json;
use rssa_core::model::{Topic, TopicId, TopicRule};
use serde::Deserialize;

pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Vec<Topic>>> {
    Ok(Json(state.engine.store.topics().list().await?))
}

pub async fn get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Topic>> {
    Ok(Json(resolve(&state, &id).await?))
}

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    pub name: String,
    #[serde(default)]
    pub rules: Vec<TopicRule>,
}

pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateRequest>,
) -> ApiResult<Json<Topic>> {
    if request.name.trim().is_empty() {
        return Err(ApiError::bad_request("a topic needs a name"));
    }
    let topic = state
        .engine
        .store
        .topics()
        .create(request.name.trim(), request.rules)
        .await?;
    // The `topics` stage reads its rules from the pipeline context, so it has
    // to be told the set changed.
    state.engine.refresh_topics().await?;
    Ok(Json(topic))
}

#[derive(Debug, Deserialize)]
pub struct UpdateRequest {
    pub rules: Option<Vec<TopicRule>>,
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<Topic>> {
    let existing = resolve(&state, &id).await?;
    let Some(rules) = request.rules else {
        return Ok(Json(existing));
    };
    let updated = state
        .engine
        .store
        .topics()
        .set_rules(&existing.id, rules)
        .await?;
    state.engine.refresh_topics().await?;
    Ok(Json(updated))
}

#[derive(Debug, Deserialize)]
pub struct RenameRequest {
    pub name: String,
}

pub async fn rename(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<RenameRequest>,
) -> ApiResult<Json<Topic>> {
    if request.name.trim().is_empty() {
        return Err(ApiError::bad_request("a topic needs a name"));
    }
    let existing = resolve(&state, &id).await?;
    let renamed = state
        .engine
        .store
        .topics()
        .rename(&existing.id, request.name.trim())
        .await?;
    state.engine.refresh_topics().await?;
    Ok(Json(renamed))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let existing = resolve(&state, &id).await?;
    state.engine.store.topics().delete(&existing.id).await?;
    state.engine.refresh_topics().await?;
    Ok(Json(serde_json::json!({ "deleted": true })))
}

/// Accept a topic name, slug, or record id.
async fn resolve(state: &AppState, id: &str) -> ApiResult<Topic> {
    if let Some(topic) = state.engine.store.topics().by_name(id).await? {
        return Ok(topic);
    }
    state
        .engine
        .store
        .topics()
        .get(&TopicId::new(id))
        .await?
        .ok_or_else(|| ApiError::not_found(format!("topic `{id}`")))
}
