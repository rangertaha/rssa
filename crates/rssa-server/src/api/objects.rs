//! Object endpoints and search — what `rssa search` and the TUI's object view
//! call.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::Json;
use rssa_core::model::{Object, ObjectId};
use rssa_store::repo::ObjectFilter;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// Which entity type to list. Absent means every kind, which is what a
    /// timeline wants; `?kind=person` is what a type-scoped view wants.
    pub kind: Option<String>,
    pub feed: Option<String>,
    pub topic: Option<String>,
    /// How much of an object `topic` must be, 0 to 1.
    ///
    /// `?topic=politics&min_score=0.4` asks for stories substantially about
    /// politics rather than every story that mentioned it.
    pub min_score: Option<f64>,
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
) -> ApiResult<Json<Vec<Object>>> {
    check_kind(&state, &query.kind)?;

    // Resolve a feed URL or id, and a topic name or id, so the client can pass
    // whichever it has.
    let uri = match &query.feed {
        Some(f) => Some(super::feeds::resolve(&state, f).await?.id),
        None => None,
    };
    let topic = match &query.topic {
        Some(t) => Some(resolve_topic(&state, t).await?),
        None => None,
    };

    let filter = ObjectFilter {
        kind: query.kind.clone(),
        uri,
        topic,
        min_topic_score: query.min_score,
        since: query.since,
        unread_only: query.unread,
        starred_only: query.starred,
        limit: query.limit,
        offset: query.offset,
    };

    Ok(Json(state.engine.store.objects().list(&filter).await?))
}

pub async fn get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Object>> {
    state
        .engine
        .store
        .objects()
        .get(&ObjectId::new(&id))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("object `{id}`")))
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
) -> ApiResult<Json<Object>> {
    state
        .engine
        .store
        .objects()
        .set_flags(&ObjectId::new(&id), request.read, request.starred)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("object `{id}`")))
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    /// Space-separated topic names, as `rssa search --topic 'sports politics'`
    /// passes them.
    pub topic: Option<String>,
    pub kind: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    #[serde(flatten)]
    pub object: Object,
    pub score: f64,
}

pub async fn search(
    State(state): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Vec<SearchResult>>> {
    if query.q.trim().is_empty() {
        return Err(ApiError::bad_request("a search needs a query"));
    }

    check_kind(&state, &query.kind)?;

    // Resolved through `resolve_topic`, the same door `list` uses, so a topic
    // ID works here too — `docs/api.md` promises "a topic by id, name, or
    // slug" for every place one is named, and this one accepted only a name.
    //
    // An unknown topic is an error, not an empty filter: silently searching
    // everything would look like the filter worked and matched nothing.
    let mut topics = Vec::new();
    for name in query
        .topic
        .as_deref()
        .map(str::split_whitespace)
        .into_iter()
        .flatten()
    {
        topics.push(resolve_topic(&state, name).await?);
    }

    let hits = state
        .engine
        .store
        .objects()
        .search(&query.q, query.kind.as_deref(), &topics, query.limit)
        .await?;
    Ok(Json(
        hits.into_iter()
            .map(|h| SearchResult {
                object: h.object,
                score: h.score,
            })
            .collect(),
    ))
}

/// An object id that exists, so tagging a typo is a 404 rather than a silent
/// no-op on a row that is not there.
async fn resolve_object(state: &AppState, id: &str) -> ApiResult<ObjectId> {
    let object = ObjectId::new(id);
    match state.engine.store.objects().get(&object).await? {
        Some(_) => Ok(object),
        None => Err(ApiError::not_found(format!("object `{id}`"))),
    }
}

/// Put a topic on an object.
///
/// `POST /api/v1/objects/{id}/topics/{topic}`. Idempotent, and atomic: the edge
/// is created by one statement under a unique index rather than read, modified
/// and written back, so two people tagging the same object at once cannot lose
/// one of the tags.
pub async fn tag(
    State(state): State<AppState>,
    Path((id, topic)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    let object = resolve_object(&state, &id).await?;
    let topic = resolve_topic(&state, &topic).await?;
    state
        .engine
        .store
        .objects()
        // A person applying a tag means 1.0. That is an answer, not a guess
        // carrying a confidence.
        .add_topic(&object, &topic, false, 1.0)
        .await?;
    Ok(Json(serde_json::json!({ "tagged": true })))
}

/// Take a topic off an object. Also idempotent.
pub async fn untag(
    State(state): State<AppState>,
    Path((id, topic)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    let object = resolve_object(&state, &id).await?;
    let topic = resolve_topic(&state, &topic).await?;
    state
        .engine
        .store
        .objects()
        .remove_topic(&object, &topic)
        .await?;
    Ok(Json(serde_json::json!({ "untagged": true })))
}

/// Refuse a `kind` no entity type declares.
///
/// # Why this is a function and not four lines in each handler
///
/// It WAS four lines in each handler, and only one handler had them. `list`
/// refused an undeclared kind with a 404 and a comment explaining why — "the
/// two look identical to a caller, and one of them is a typo" — while `search`,
/// forty lines below in the same file, passed the same parameter straight to
/// the store. `?kind=persson` therefore answered `200 []`, and an agent
/// narrowing a search by entity type read that as "nothing matched" and stopped.
///
/// The two handlers filter the same resource by the same parameters and must
/// answer the same way about them. Sharing the check is what makes that true by
/// construction rather than by both authors remembering.
fn check_kind(state: &AppState, kind: &Option<String>) -> ApiResult<()> {
    if let Some(kind) = kind {
        if state.engine.store.types().get_type(kind).is_none() {
            return Err(ApiError::not_found(format!("entity type `{kind}`")));
        }
    }
    Ok(())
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
