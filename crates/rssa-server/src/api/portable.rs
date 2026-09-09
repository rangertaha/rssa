//! Export and import over HTTP.
//!
//! # Neither streams yet, and only one of them is meant to
//!
//! Export is sent as a stream BODY, but the bytes are collected first: the
//! store's readers are async and the serialising callback is not, so the whole
//! selection is built in memory before anything is written. That is stated here
//! rather than in a comment twenty lines down, because this header said the
//! opposite for long enough that the client's timeout was never revisited —
//! `EXPORT_TIMEOUT` in `rssa-client` exists because of it.
//!
//! When objects land in an export this becomes a channel and a `StreamBody`,
//! which is why the store's side already streams. Until then, an export is
//! bounded by what fits in RAM.
//!
//! Import reads a whole body deliberately: it is bounded by what the caller
//! chose to send, and an import that half-applied would be worse than one that
//! was refused.
//!
//! Both sit **inside** the bearer middleware, unlike the WebSub callbacks.
//! There is no third party who needs to reach them, and an export is a complete
//! copy of what this installation crawls.

use crate::api::{ApiError, ApiResult, AppState};
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::stream;
use rssa_core::portable::{ImportReport, Record, Selection};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct ExportQuery {
    /// Include the extracted objects. Off by default: the definition is the
    /// small, readable, shareable thing, and objects can be millions of rows.
    #[serde(default)]
    objects: bool,
    /// Include the edges between objects. Implies `objects`.
    #[serde(default)]
    links: bool,
}

/// `GET /api/v1/export` — JSON Lines, in dependency order.
pub async fn export(
    State(state): State<AppState>,
    Query(query): Query<ExportQuery>,
) -> ApiResult<Response> {
    let selection = Selection {
        catalog: true,
        crawl: true,
        objects: query.objects,
        links: query.links,
    }
    .closed();

    // Collected rather than streamed straight from the store, because the
    // callback is synchronous and the store's readers are async. The definition
    // is small; when objects land here this becomes a channel and a
    // `StreamBody`, which is why the store's side already streams.
    let mut lines: Vec<u8> = Vec::new();
    state
        .engine
        .store
        .export(selection, |record: Record| {
            serde_json::to_writer(&mut lines, &record)
                .map_err(|e| rssa_core::Error::store(format!("serialising an export: {e}")))?;
            lines.push(b'\n');
            Ok(())
        })
        .await?;

    let body =
        axum::body::Body::from_stream(stream::once(async move { Ok::<_, std::io::Error>(lines) }));

    Ok((
        [
            ("content-type", "application/x-ndjson"),
            // A browser or curl -O gets a sensible filename rather than
            // "export".
            (
                "content-disposition",
                "attachment; filename=\"rssa-export.jsonl\"",
            ),
        ],
        body,
    )
        .into_response())
}

/// `POST /api/v1/import` — a JSON Lines body.
///
/// Returns what changed rather than a bare 200: "imported 2,000 sites" and
/// "imported 2,000 sites, every one of which already existed" are different
/// outcomes and only one means anything happened.
pub async fn import(State(state): State<AppState>, body: String) -> ApiResult<Json<ImportReport>> {
    let mut records = Vec::new();
    for (n, line) in body.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let record: Record = serde_json::from_str(line).map_err(|e| {
            // The line number matters: a 40,000-line file with one bad record
            // is a file someone has to find the bad record in.
            ApiError::bad_request(format!("line {}: {e}", n + 1))
        })?;
        records.push(record);
    }

    Ok(Json(state.engine.store.import(records).await?))
}
