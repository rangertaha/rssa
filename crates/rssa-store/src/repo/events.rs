//! Events: what a crawl collected, as the feed said it.
//!
//! One row per story, keyed by the item key — the same key `object.key`
//! carries — so the object an event became is a lookup, not a link that a
//! deletion would have to clear. A second collection of the same story
//! touches `collected` and `updated` and refreshes what the feed said; it
//! never makes a second row.

use crate::dto::{from_dt, from_opt_dt, key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::{Event, NewEvent, UriId};
use rssa_core::Result;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

#[derive(Debug, Clone, SurrealValue)]
pub struct EventRow {
    pub id: RecordId,
    pub uri: RecordId,
    pub url: String,
    pub title: String,
    pub summary: Option<String>,
    pub published: Option<Datetime>,
    pub collected: Datetime,
    pub created: Datetime,
    pub updated: Datetime,
}

impl From<EventRow> for Event {
    fn from(r: EventRow) -> Self {
        Event {
            key: key_of(&r.id),
            uri: UriId::new(key_of(&r.uri)),
            url: r.url,
            title: r.title,
            summary: r.summary,
            published: from_opt_dt(r.published),
            collected: from_dt(r.collected),
            created: from_dt(r.created),
            updated: from_dt(r.updated),
        }
    }
}

pub struct Events<'a> {
    pub(crate) store: &'a Store,
}

impl Events<'_> {
    /// Record what one crawl collected. Idempotent per story: an existing
    /// row is refreshed, and `created` is the schema's to set once.
    pub async fn record(
        &self,
        uri: &UriId,
        events: &[NewEvent],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64> {
        if events.is_empty() {
            return Ok(0);
        }
        let mut sql = String::new();
        for i in 0..events.len() {
            sql.push_str(&format!(
                "UPSERT type::record($tb, $e[{i}].key) SET
                     uri = type::record($utb, $uri), url = $e[{i}].url, title = $e[{i}].title,
                     summary = $e[{i}].summary, published = $e[{i}].published,
                     collected = $now, updated = $now;\n"
            ));
        }
        let specs: Vec<serde_json::Value> = events
            .iter()
            .map(|e| {
                let mut spec = serde_json::Map::new();
                spec.insert("key".into(), e.key.clone().into());
                spec.insert("url".into(), e.url.clone().into());
                spec.insert("title".into(), e.title.clone().into());
                // Absent keys, not nulls: a JSON null arrives as NULL, which
                // an `option` field refuses. See `rules.rs::flatten`.
                if let Some(s) = &e.summary {
                    spec.insert("summary".into(), s.clone().into());
                }
                if let Some(p) = &e.published {
                    spec.insert("published".into(), p.to_rfc3339().into());
                }
                serde_json::Value::Object(spec)
            })
            .collect();
        let mut value = crate::dto::json_to_value(&serde_json::Value::Array(specs));
        // Dates ride as RFC 3339 text in JSON; the column is a datetime.
        if let surrealdb::types::Value::Array(items) = &mut value {
            for item in items.iter_mut() {
                if let surrealdb::types::Value::Object(o) = item {
                    if let Some(surrealdb::types::Value::String(s)) = o.get("published").cloned() {
                        if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&s) {
                            o.insert(
                                "published".to_string(),
                                surrealdb::types::Value::Datetime(Datetime::from(
                                    d.with_timezone(&chrono::Utc),
                                )),
                            );
                        }
                    }
                }
            }
        }
        // One story is one statement, already atomic; several go together.
        let sql = if events.len() > 1 {
            crate::repo::atomic(&sql)
        } else {
            sql
        };
        self.store
            .db()
            .query(sql)
            .bind(("tb", table::EVENT))
            .bind(("utb", table::URI))
            .bind(("uri", uri.0.clone()))
            .bind(("e", value))
            .bind(("now", Datetime::from(now)))
            .await
            .map_err(|e| db_err("recording events", e))?
            .check()
            .map_err(|e| db_err("recording events", e))?;
        Ok(events.len() as u64)
    }

    pub async fn get(&self, key: &str) -> Result<Option<Event>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $key)")
            .bind(("tb", table::EVENT))
            .bind(("key", key.to_string()))
            .await
            .map_err(|e| db_err("fetching an event", e))?;
        let row: Option<EventRow> = res.take(0).map_err(|e| db_err("fetching an event", e))?;
        Ok(row.map(Event::from))
    }

    /// Most recently collected first, optionally one URI's.
    ///
    /// Two statements rather than one with an optional filter folded into an
    /// `OR`: the scoped one walks `event_uri`, the other `event_collected`.
    pub async fn list(
        &self,
        uri: Option<&UriId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Event>> {
        let limit = if limit == 0 { 50 } else { limit };
        let sql = match uri {
            Some(_) => {
                "SELECT * FROM event WHERE uri = type::record($utb, $uri)
                 ORDER BY collected DESC, id DESC LIMIT $limit START $offset"
            }
            None => {
                "SELECT * FROM event
                 ORDER BY collected DESC, id DESC LIMIT $limit START $offset"
            }
        };
        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("utb", table::URI))
            .bind(("uri", uri.map(|u| u.0.clone())))
            .bind(("limit", limit as i64))
            .bind(("offset", offset as i64))
            .await
            .map_err(|e| db_err("listing events", e))?;
        let rows: Vec<EventRow> = res.take(0).map_err(|e| db_err("listing events", e))?;
        Ok(rows.into_iter().map(Event::from).collect())
    }

    /// Delete events collected before `cutoff`, in batches. Called with the
    /// objects' retention window: what arrived is kept as long as what was
    /// made of it.
    pub async fn prune_before(&self, cutoff: chrono::DateTime<chrono::Utc>) -> Result<u64> {
        const BATCH: usize = 1_000;
        let mut removed = 0u64;
        loop {
            let mut res = self
                .store
                .db()
                .query("SELECT VALUE id FROM event WHERE collected < $cutoff LIMIT $limit")
                .bind(("cutoff", Datetime::from(cutoff)))
                .bind(("limit", BATCH as i64))
                .await
                .map_err(|e| db_err("finding events to prune", e))?;
            let doomed: Vec<RecordId> = res
                .take(0)
                .map_err(|e| db_err("finding events to prune", e))?;
            if doomed.is_empty() {
                return Ok(removed);
            }
            let n = doomed.len();
            self.store
                .db()
                .query("DELETE event WHERE id IN $ids")
                .bind(("ids", doomed))
                .await
                .map_err(|e| db_err("pruning events", e))?
                .check()
                .map_err(|e| db_err("pruning events", e))?;
            removed += n as u64;
            if n < BATCH {
                return Ok(removed);
            }
        }
    }
}
