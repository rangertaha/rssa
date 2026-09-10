//! Events: what crawls collected, as the feeds said it.
//!
//! One row per story, keyed by its canonical URL, so the same story from two
//! polls, or from two feeds, is one event. A second collection refreshes what the feed said
//! and moves `collected`; `modified` moves only when something changed.
//!
//! This is the only table the pipeline writes.

use crate::dto::{from_dt, from_opt_dt, json_to_value, key_of, table, value_to_json};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::{DomainId, Event, UriId};
use rssa_core::{Error, Result};
use std::collections::BTreeMap;
use surrealdb::types::{Datetime, RecordId, SurrealValue, Value};

#[derive(Debug, Clone, SurrealValue)]
pub struct EventRow {
    pub id: RecordId,
    pub uri: RecordId,
    pub domain: RecordId,
    pub url: String,
    pub title: String,
    pub summary: Option<String>,
    pub published: Option<Datetime>,
    pub collected: Datetime,
    pub modified: Option<Datetime>,
    pub extra: Value,
    pub provenance: Vec<String>,
    pub read: bool,
    pub starred: bool,
    pub valid: bool,
}

impl From<EventRow> for Event {
    fn from(r: EventRow) -> Self {
        Event {
            uri: UriId::new(key_of(&r.uri)),
            domain: DomainId::new(key_of(&r.domain)),
            url: r.url,
            title: r.title,
            summary: r.summary,
            published: from_opt_dt(r.published),
            collected: from_dt(r.collected),
            modified: from_opt_dt(r.modified),
            extra: match value_to_json(r.extra) {
                Some(serde_json::Value::Object(m)) => m.into_iter().collect(),
                _ => BTreeMap::new(),
            },
            provenance: r.provenance,
            read: r.read,
            starred: r.starred,
            valid: r.valid,
        }
    }
}

/// What storing a batch did to each event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Created,
    /// Existed and something the feed said changed.
    Modified,
    /// Existed and nothing changed but `collected`.
    Seen,
}

/// Filters for `GET /api/v1/events` and the TUI.
#[derive(Debug, Default, Clone)]
pub struct EventFilter {
    pub uri: Option<UriId>,
    pub domain: Option<DomainId>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub unread_only: bool,
    pub starred_only: bool,
    pub limit: usize,
    pub offset: usize,
}

/// A search result, carrying the BM25 score so the CLI can order and explain.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub event: Event,
    pub score: f64,
}

#[derive(Debug, SurrealValue)]
struct CountRow {
    n: i64,
}

pub struct Events<'a> {
    pub(crate) store: &'a Store,
}

impl Events<'_> {
    /// Store one event: create it, or fold a second contribution into it.
    ///
    /// A story reaches this twice — a later poll, a second feed, or the page
    /// behind a feed entry fetched by another downloader — and each arrival
    /// knows something the last did not: the feed knew the date and the
    /// guid, the page knew the full body. So this MERGES: a fixed field is
    /// replaced only by a non-empty value, `published` and `modified` are
    /// kept unless the newcomer has them, and `extra` is joined key by key
    /// with the newcomer winning. Nothing is ever emptied by an arrival that
    /// simply did not know it.
    ///
    /// `read` and `starred` are the reader's and are never touched here;
    /// `valid` is written, because the pipeline's stages decide it.
    pub async fn store(&self, event: &Event) -> Result<Stored> {
        let before = self.get(&event.url).await?;
        let mut merged = event.clone();
        let existed = before.is_some();
        if let Some(b) = before {
            if merged.title.trim().is_empty() {
                merged.title = b.title;
            }
            if merged
                .summary
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                merged.summary = b.summary;
            }
            merged.published = merged.published.or(b.published);
            merged.modified = merged.modified.or(b.modified);
            let mut extra = b.extra;
            for (k, v) in &merged.extra {
                extra.insert(k.clone(), v.clone());
            }
            merged.extra = extra;
            // In the order they first saw it: what the store already knew
            // comes first, the newcomer's additions after.
            let mut provenance = b.provenance;
            for p in &merged.provenance {
                if !provenance.contains(p) {
                    provenance.push(p.clone());
                }
            }
            merged.provenance = provenance;
            merged.read = b.read;
            merged.starred = b.starred;
        }
        let changed = match self.get(&event.url).await? {
            Some(b) => {
                b.title != merged.title
                    || b.summary != merged.summary
                    || b.extra != merged.extra
                    || b.published != merged.published
                    || b.modified != merged.modified
            }
            None => true,
        };
        let extra = json_to_value(&serde_json::Value::Object(
            merged
                .extra
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ));
        self.store
            .db()
            .query(
                "UPSERT type::record($tb, $url) SET
                     uri = type::record($utb, $uri), domain = type::record($dtb, $domain),
                     url = $url, title = $title, summary = $summary, published = $published,
                     modified = $modified, extra = $extra, provenance = $provenance,
                     valid = $valid, collected = $collected",
            )
            .bind(("tb", table::EVENT))
            .bind(("utb", table::URI))
            .bind(("uri", merged.uri.0.clone()))
            .bind(("dtb", table::DOMAIN))
            .bind(("domain", merged.domain.0.clone()))
            .bind(("url", merged.url.clone()))
            .bind(("title", merged.title.clone()))
            .bind(("summary", merged.summary.clone()))
            .bind(("published", merged.published.map(Datetime::from)))
            .bind(("modified", merged.modified.map(Datetime::from)))
            .bind(("extra", extra))
            .bind(("provenance", merged.provenance.clone()))
            .bind(("valid", merged.valid))
            .bind(("collected", Datetime::from(merged.collected)))
            .await
            .map_err(|e| db_err("storing an event", e))?
            .check()
            .map_err(|e| db_err("storing an event", e))?;
        Ok(if !existed {
            Stored::Created
        } else if changed {
            Stored::Modified
        } else {
            Stored::Seen
        })
    }

    /// Which of these URLs are already stored — one query per batch, so the
    /// assembly can drop what this installation has before the pipeline runs.
    pub async fn stored_by(&self, urls: &[String]) -> Result<Vec<String>> {
        if urls.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<RecordId> = urls
            .iter()
            .map(|k| RecordId::new(table::EVENT, k.as_str()))
            .collect();
        let mut res = self
            .store
            .db()
            .query("SELECT VALUE id FROM $ids WHERE id != NONE")
            .bind(("ids", ids))
            .await
            .map_err(|e| db_err("checking stored events", e))?;
        let found: Vec<RecordId> = res
            .take(0)
            .map_err(|e| db_err("checking stored events", e))?;
        Ok(found.iter().map(key_of).collect())
    }

    /// A story seen again: move `collected` and record which URI saw it.
    pub async fn touch(
        &self,
        uri: &UriId,
        urls: &[String],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        if urls.is_empty() {
            return Ok(());
        }
        let ids: Vec<RecordId> = urls
            .iter()
            .map(|k| RecordId::new(table::EVENT, k.as_str()))
            .collect();
        self.store
            .db()
            .query("UPDATE $ids SET collected = $now, uri = type::record($utb, $uri)")
            .bind(("ids", ids))
            .bind(("now", Datetime::from(now)))
            .bind(("utb", table::URI))
            .bind(("uri", uri.0.clone()))
            .await
            .map_err(|e| db_err("touching events", e))?
            .check()
            .map_err(|e| db_err("touching events", e))?;
        Ok(())
    }

    pub async fn get(&self, url: &str) -> Result<Option<Event>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $url)")
            .bind(("tb", table::EVENT))
            .bind(("url", url.to_string()))
            .await
            .map_err(|e| db_err("fetching an event", e))?;
        let row: Option<EventRow> = res.take(0).map_err(|e| db_err("fetching an event", e))?;
        Ok(row.map(Event::from))
    }

    /// One page, most recently collected first.
    ///
    /// Every filter is a conjunct on an indexed column; an optional filter is
    /// left out of the statement rather than folded into an `OR`, which the
    /// planner cannot serve from an index.
    pub async fn list(&self, filter: &EventFilter) -> Result<Vec<Event>> {
        let mut wheres: Vec<&str> = Vec::new();
        if filter.uri.is_some() {
            wheres.push("uri = type::record($utb, $uri)");
        }
        if filter.domain.is_some() {
            wheres.push("domain = type::record($dtb, $domain)");
        }
        if filter.since.is_some() {
            wheres.push("collected >= $since");
        }
        if filter.unread_only {
            wheres.push("read = false");
        }
        if filter.starred_only {
            wheres.push("starred = true");
        }
        let limit = if filter.limit == 0 { 50 } else { filter.limit };
        let sql = format!(
            "SELECT * FROM event{}
             ORDER BY collected DESC, id DESC LIMIT $limit START $offset",
            if wheres.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", wheres.join(" AND "))
            }
        );
        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("utb", table::URI))
            .bind(("uri", filter.uri.as_ref().map(|u| u.0.clone())))
            .bind(("dtb", table::DOMAIN))
            .bind(("domain", filter.domain.as_ref().map(|d| d.0.clone())))
            .bind(("since", filter.since.map(Datetime::from)))
            .bind(("limit", limit as i64))
            .bind(("offset", filter.offset as i64))
            .await
            .map_err(|e| db_err("listing events", e))?;
        let rows: Vec<EventRow> = res.take(0).map_err(|e| db_err("listing events", e))?;
        Ok(rows.into_iter().map(Event::from).collect())
    }

    /// Full-text search over title and summary, best first.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let mut res = self
            .store
            .db()
            .query(
                "SELECT *, search::score(1) + search::score(2) AS score FROM event
                 WHERE (title @1@ $q OR summary @2@ $q)
                 ORDER BY score DESC, id DESC LIMIT $limit",
            )
            .bind(("q", query.to_string()))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("searching events", e))?;
        // The projected `score` is split off the row by hand and the
        // remainder decoded as an ordinary event.
        let rows: Vec<Value> = res.take(0).map_err(|e| db_err("searching events", e))?;
        let mut hits = Vec::with_capacity(rows.len());
        for row in rows {
            let Value::Object(obj) = row else {
                return Err(Error::store("search returned a non-object row"));
            };
            let mut fields = obj.into_inner();
            let score = fields
                .remove("score")
                .and_then(|v| f64::from_value(v).ok())
                .unwrap_or(0.0);
            let mut rebuilt = surrealdb::types::Object::new();
            for (k, v) in fields {
                rebuilt.insert(k, v);
            }
            let row = EventRow::from_value(Value::Object(rebuilt))
                .map_err(|e| db_err("decoding a search hit", e))?;
            hits.push(SearchHit {
                event: Event::from(row),
                score,
            });
        }
        Ok(hits)
    }

    /// Set the reader's flags. `None` leaves a flag alone, so starring never
    /// marks read.
    pub async fn set_flags(
        &self,
        url: &str,
        read: Option<bool>,
        starred: Option<bool>,
        valid: Option<bool>,
    ) -> Result<Option<Event>> {
        let mut sets = Vec::new();
        if read.is_some() {
            sets.push("read = $read");
        }
        if starred.is_some() {
            sets.push("starred = $starred");
        }
        if valid.is_some() {
            sets.push("valid = $valid");
        }
        if sets.is_empty() {
            return self.get(url).await;
        }
        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $url) SET {} RETURN AFTER",
                sets.join(", ")
            ))
            .bind(("tb", table::EVENT))
            .bind(("url", url.to_string()))
            .bind(("read", read))
            .bind(("starred", starred))
            .bind(("valid", valid))
            .await
            .map_err(|e| db_err("flagging an event", e))?;
        let row: Option<EventRow> = res.take(0).map_err(|e| db_err("flagging an event", e))?;
        Ok(row.map(Event::from))
    }

    pub async fn delete(&self, url: &str) -> Result<()> {
        self.store
            .db()
            .query("DELETE type::record($tb, $url)")
            .bind(("tb", table::EVENT))
            .bind(("url", url.to_string()))
            .await
            .map_err(|e| db_err("deleting an event", e))?
            .check()
            .map_err(|e| db_err("deleting an event", e))?;
        Ok(())
    }

    pub async fn count(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM event GROUP ALL")
            .await
            .map_err(|e| db_err("counting events", e))?;
        let row: Option<CountRow> = res.take(0).map_err(|e| db_err("counting events", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    /// Events collected since a moment — the numerator of the per-minute rate.
    pub async fn count_since(&self, since: chrono::DateTime<chrono::Utc>) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM event WHERE collected >= $since GROUP ALL")
            .bind(("since", Datetime::from(since)))
            .await
            .map_err(|e| db_err("counting events", e))?;
        let row: Option<CountRow> = res.take(0).map_err(|e| db_err("counting events", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    /// Every event, oldest first, paged by id — for an export that streams.
    pub async fn scan_after(&self, after: Option<&str>, limit: usize) -> Result<Vec<Event>> {
        let sql = match after {
            Some(_) => {
                "SELECT * FROM event WHERE id > type::record($tb, $after) ORDER BY id LIMIT $limit"
            }
            None => "SELECT * FROM event ORDER BY id LIMIT $limit",
        };
        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("tb", table::EVENT))
            .bind(("after", after.map(str::to_string)))
            .bind(("limit", limit.max(1) as i64))
            .await
            .map_err(|e| db_err("scanning events", e))?;
        let rows: Vec<EventRow> = res.take(0).map_err(|e| db_err("scanning events", e))?;
        Ok(rows.into_iter().map(Event::from).collect())
    }

    /// Delete events collected before `cutoff`, except starred ones, in
    /// batches. Returns how many went.
    pub async fn prune_before(&self, cutoff: chrono::DateTime<chrono::Utc>) -> Result<u64> {
        const BATCH: usize = 1_000;
        let mut removed = 0u64;
        loop {
            let mut res = self
                .store
                .db()
                .query(
                    "SELECT VALUE id FROM event
                     WHERE collected < $cutoff AND starred = false LIMIT $limit",
                )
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
