//! Item endpoints and search — what `rssa search` and the TUI's item view call.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::Json;
use rssa_core::model::{Item, ItemId};
use rssa_store::repo::ItemFilter;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    pub feed: Option<String>,
    pub topic: Option<String>,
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
) -> ApiResult<Json<Vec<Item>>> {
    // Resolve a feed URL or id, and a topic name or id, so the client can pass
    // whichever it has.
    let source = match &query.feed {
        Some(f) => Some(super::feeds::resolve(&state, f).await?.id),
        None => None,
    };
    let topic = match &query.topic {
        Some(t) => Some(resolve_topic(&state, t).await?),
        None => None,
    };

    let filter = ItemFilter {
        uri: source,
        topic,
        since: query.since,
        unread_only: query.unread,
        starred_only: query.starred,
        limit: query.limit,
        offset: query.offset,
    };

    Ok(Json(state.engine.store.items().list(&filter).await?))
}

pub async fn get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Item>> {
    state
        .engine
        .store
        .items()
        .get(&ItemId::new(&id))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("item `{id}`")))
}

#[derive(Debug, Deserialize)]
pub struct UpdateRequest {
    pub read: Option<bool>,
    pub starred: Option<bool>,
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<Item>> {
    state
        .engine
        .store
        .items()
        .set_flags(&ItemId::new(&id), request.read, request.starred)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("item `{id}`")))
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    /// Space-separated topic names, as `rssa search --topic 'sports politics'`
    /// passes them.
    pub topic: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    #[serde(flatten)]
    pub item: Item,
    pub score: f64,
}

pub async fn search(
    State(state): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Vec<SearchResult>>> {
    if query.q.trim().is_empty() {
        return Err(ApiError::bad_request("a search needs a query"));
    }

    let names: Vec<String> = query
        .topic
        .as_deref()
        .map(|t| t.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();

    // An unknown topic is an error, not an empty filter: silently searching
    // everything would look like the filter worked and matched nothing.
    let topics = if names.is_empty() {
        Vec::new()
    } else {
        state
            .engine
            .store
            .topics()
            .resolve_all(&names)
            .await?
            .into_iter()
            .map(|t| t.id)
            .collect()
    };

    let hits = state
        .engine
        .store
        .items()
        .search(&query.q, &topics, query.limit)
        .await?;
    Ok(Json(
        hits.into_iter()
            .map(|h| SearchResult {
                item: h.item,
                score: h.score,
            })
            .collect(),
    ))
}

/// An item id that exists, so tagging a typo is a 404 rather than a silent
/// no-op on a row that is not there.
async fn resolve_item(state: &AppState, id: &str) -> ApiResult<ItemId> {
    let item = ItemId::new(id);
    match state.engine.store.items().get(&item).await? {
        Some(_) => Ok(item),
        None => Err(ApiError::not_found(format!("item `{id}`"))),
    }
}

/// Put a topic on an item.
///
/// `POST /api/v1/items/{id}/topics/{topic}`. Idempotent, and atomic: the tag is
/// added by one statement rather than read, modified and written back, so two
/// people tagging the same item at once cannot lose one of the tags.
pub async fn tag(
    State(state): State<AppState>,
    Path((id, topic)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    let item = resolve_item(&state, &id).await?;
    let topic = resolve_topic(&state, &topic).await?;
    state.engine.store.items().add_topic(&item, &topic).await?;
    Ok(Json(serde_json::json!({ "tagged": true })))
}

/// Take a topic off an item. Also idempotent.
pub async fn untag(
    State(state): State<AppState>,
    Path((id, topic)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    let item = resolve_item(&state, &id).await?;
    let topic = resolve_topic(&state, &topic).await?;
    state
        .engine
        .store
        .items()
        .remove_topic(&item, &topic)
        .await?;
    Ok(Json(serde_json::json!({ "untagged": true })))
}

async fn resolve_topic(state: &AppState, name: &str) -> ApiResult<rssa_core::model::TopicId> {
    if let Some(topic) = state.engine.store.topics().by_name(name).await? {
        return Ok(topic.id);
    }
    let id = rssa_core::model::TopicId::new(name);
    if state.engine.store.topics().get(&id).await?.is_some() {
        return Ok(id);
    }
    Err(ApiError::not_found(format!("topic `{name}`")))
}
