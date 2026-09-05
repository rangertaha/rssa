//! Topic endpoints — what `rssa topic` calls.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, State};
use axum::Json;
use rssa_core::model::{Topic, TopicId};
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
    pub description: Option<String>,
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
        .create(request.name.trim(), request.description.as_deref())
        .await?;
    Ok(Json(topic))
}

#[derive(Debug, Deserialize)]
pub struct UpdateRequest {
    /// The new description. `null` clears it; an absent field leaves it alone,
    /// which is the difference `Option<Option<_>>` exists to carry.
    #[serde(default, deserialize_with = "some_option")]
    pub description: Option<Option<String>>,
}

/// Distinguish "the caller sent null" from "the caller sent nothing".
fn some_option<'de, D>(deserializer: D) -> std::result::Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<Topic>> {
    let existing = resolve(&state, &id).await?;
    let Some(description) = request.description else {
        return Ok(Json(existing));
    };
    Ok(Json(
        state
            .engine
            .store
            .topics()
            .set_description(&existing.id, description.as_deref())
            .await?,
    ))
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
    Ok(Json(renamed))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let existing = resolve(&state, &id).await?;
    state.engine.store.topics().delete(&existing.id).await?;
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
