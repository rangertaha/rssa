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
        source,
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

/// How many items a retag visited and changed.
#[derive(Debug, Serialize)]
pub struct RetagReport {
    pub scanned: u64,
    pub tagged: u64,
    pub topics: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct RetagRequest {
    /// Topics to apply. Empty applies every topic's rules.
    #[serde(default)]
    pub topics: Vec<String>,
}

/// Apply topic rules to items already stored.
///
/// The `topics` pipeline stage tags items as they arrive, so a rule created
/// today does not reach yesterday's items. This walks the stored items and
/// applies the rules to them.
///
/// It deliberately reuses the very same matching code as the pipeline stage, so
/// a retroactive tag and a live one can never disagree about what a rule means.
/// Every topic is evaluated in a single pass over the corpus, rather than one
/// pass per topic.
pub async fn retag(
    State(state): State<AppState>,
    Json(request): Json<RetagRequest>,
) -> ApiResult<Json<RetagReport>> {
    let all = state.engine.store.topics().list().await?;

    let selected: Vec<rssa_core::model::Topic> = if request.topics.is_empty() {
        all
    } else {
        state
            .engine
            .store
            .topics()
            .resolve_all(&request.topics)
            .await?
    };

    if selected.is_empty() {
        return Ok(Json(RetagReport {
            scanned: 0,
            tagged: 0,
            topics: Vec::new(),
        }));
    }

    let matcher = rssa_plugins::stages::topics::Topics::new(
        state
            .engine
            .config
            .stage_config(rssa_plugins::stages::topics::NAME)
            .get()?,
    );

    let mut report = RetagReport {
        scanned: 0,
        tagged: 0,
        topics: selected.iter().map(|t| t.name.clone()).collect(),
    };

    const PAGE: usize = 500;
    // A key cursor, not an offset: the engine keeps storing items while this
    // runs, and an offset would skip one for every row inserted behind it.
    let mut after: Option<rssa_core::model::ItemId> = None;

    loop {
        let page = state
            .engine
            .store
            .items()
            .scan_after(after.as_ref(), PAGE)
            .await?;
        if page.is_empty() {
            break;
        }
        let fetched = page.len();
        after = page.last().and_then(|i| i.id.clone());

        for item in page {
            report.scanned += 1;

            let matched = matcher.matches(&item, &selected);
            // Union rather than replace: a topic applied by hand, or by a rule
            // that has since been edited, must not be silently stripped.
            let mut topics = item.topics.clone();
            let mut changed = false;
            for id in matched {
                if !topics.contains(&id) {
                    topics.push(id);
                    changed = true;
                }
            }

            if changed {
                if let Some(id) = item.id.as_ref() {
                    state.engine.store.items().set_topics(id, &topics).await?;
                    report.tagged += 1;
                }
            }
        }

        if fetched < PAGE || after.is_none() {
            break;
        }
    }

    Ok(Json(report))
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
