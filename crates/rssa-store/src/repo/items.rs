//! Item records, deduplication, and full-text search.

use crate::dto::{json_to_value, table, ItemRow};
use crate::repo::{self, db_err, is_unique_violation};
use crate::Store;
use rssa_core::model::{Item, ItemId, SourceId, TopicId};
use rssa_core::{Error, Result};
use surrealdb::types::{Datetime, Object, RecordId, SurrealValue, Value};

/// Filters for `GET /api/v1/items` and the TUI's item view.
#[derive(Debug, Default, Clone)]
pub struct ItemFilter {
    pub source: Option<SourceId>,
    pub topic: Option<TopicId>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub unread_only: bool,
    pub starred_only: bool,
    pub limit: usize,
    pub offset: usize,
}

impl ItemFilter {
    pub fn limit(mut self, n: usize) -> Self {
        self.limit = n;
        self
    }
}

/// A search result, carrying the BM25 score so the CLI can order and explain.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub item: Item,
    pub score: f64,
}

#[derive(Debug, SurrealValue)]
struct CountRow {
    n: i64,
}

pub struct Items<'a> {
    store: &'a Store,
}

impl<'a> Items<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Insert one item, reporting whether it was new.
    ///
    /// A duplicate fingerprint is the *expected* outcome on every poll of an
    /// unchanged feed, so it returns `Ok(None)` rather than an error.
    pub async fn insert(&self, item: &Item) -> Result<Option<ItemId>> {
        let topics: Vec<RecordId> = item
            .topics
            .iter()
            .map(|t| RecordId::new(table::TOPIC, t.0.as_str()))
            .collect();
        let media = json_to_value(&serde_json::to_value(&item.media).unwrap_or_default());
        let extra = json_to_value(&serde_json::to_value(&item.extra).unwrap_or_default());

        let mut q = self
            .store
            .db()
            .query(
                "CREATE item SET
                     source = type::record($stb, $sid),
                     domain = type::record($dtb, $did),
                     url = $url, guid = $guid, fingerprint = $fp,
                     title = $title, summary = $summary, content = $content,
                     author = $author, lang = $lang,
                     published_at = $published, fetched_at = $fetched,
                     categories = $categories, topics = $topics, media = $media,
                     provenance = $provenance, read = false, starred = false, extra = $extra",
            )
            .bind(("stb", table::SOURCE))
            .bind(("sid", item.source.0.clone()))
            .bind(("dtb", table::DOMAIN))
            .bind(("did", item.domain.0.clone()))
            .bind(("url", item.url.clone()))
            .bind(("guid", item.guid.clone()))
            .bind(("fp", item.fingerprint.clone()))
            .bind(("title", item.title.clone()))
            .bind(("summary", item.summary.clone()))
            .bind(("content", item.content.clone()))
            .bind(("author", item.author.clone()))
            .bind(("lang", item.lang.clone()))
            .bind(("published", item.published_at.map(Datetime::from)))
            .bind(("fetched", Datetime::from(item.fetched_at)))
            .bind(("categories", item.categories.clone()))
            .bind(("topics", topics))
            .bind(("media", media))
            .bind(("provenance", item.provenance.clone()))
            .bind(("extra", extra))
            .await
            .map_err(|e| db_err("storing an item", e))?;

        let errs = q.take_errors();
        if let Some((_, e)) = errs.into_iter().next() {
            let msg = e.to_string();
            if is_unique_violation(&msg) {
                return Ok(None);
            }
            return Err(db_err("storing an item", msg));
        }

        let row: Option<ItemRow> = q.take(0).map_err(|e| db_err("storing an item", e))?;
        Ok(row.map(|r| ItemId::new(crate::dto::key_of(&r.id))))
    }

    /// Which of these fingerprints are already stored.
    ///
    /// The `dedupe` stage asks this once per batch rather than once per item,
    /// so a 200-item feed costs one query instead of two hundred.
    pub async fn existing_fingerprints(&self, fingerprints: &[String]) -> Result<Vec<String>> {
        if fingerprints.is_empty() {
            return Ok(Vec::new());
        }
        let mut res = self
            .store
            .db()
            .query("SELECT VALUE fingerprint FROM item WHERE fingerprint IN $fps")
            .bind(("fps", fingerprints.to_vec()))
            .await
            .map_err(|e| db_err("checking for duplicate items", e))?;
        res.take(0)
            .map_err(|e| db_err("checking for duplicate items", e))
    }

    /// One page of items, newest first.
    ///
    /// **The `ORDER BY` ends in `id` on purpose.** Without a unique tiebreak
    /// the order is not total, and ties are the normal case rather than an edge
    /// one: `merge` stamps every item of a batch with a single `Utc::now()`,
    /// and a feed that publishes no dates leaves `published_at` NONE on all of
    /// them, so a 200-item feed can produce 200 rows that compare exactly
    /// equal. SurrealDB sorts with an unstable sort and applies `START`/`LIMIT`
    /// afterwards, so the tied block is permuted per execution: page 2 repeats
    /// rows from page 1 and drops others, and nothing reports it. `id` is
    /// unique, so appending it makes the order total and every page a slice of
    /// one sequence.
    ///
    /// This is offset paging and still cannot see rows inserted or deleted
    /// between pages — see [`Self::scan_after`], which is what a job that must
    /// visit every item exactly once uses instead.
    pub async fn list(&self, filter: &ItemFilter) -> Result<Vec<Item>> {
        let limit = if filter.limit == 0 {
            50
        } else {
            filter.limit.min(1000)
        };

        // The WHERE names only the filters the caller gave.
        //
        // It used to be one fixed string of `($p = NONE OR …)` guards, which
        // reads well and cannot use an index: SurrealDB's planner only
        // considers indexes when every conjunct is ANDed
        // (`idx/planner/plan.rs` — index selection and the order-backed scan
        // both live inside `if p.all_and`), and each of those guards is an OR.
        // So `?feed=<id>&limit=50` — the TUI's item view, on a timer — read
        // every row in `item`, `content` and all, sorted the lot in memory and
        // returned fifty. `item_source_pub` on `(source, published_at)` is
        // exactly the index for it and was never touched.
        let mut wheres: Vec<&str> = Vec::new();
        if filter.source.is_some() {
            wheres.push("source = type::record('source', $src)");
        }
        if filter.topic.is_some() {
            wheres.push("type::record('topic', $topic) IN topics");
        }
        if filter.since.is_some() {
            wheres.push("fetched_at >= $since");
        }
        if filter.unread_only {
            wheres.push("read = false");
        }
        if filter.starred_only {
            wheres.push("starred = true");
        }

        let sql = format!(
            "SELECT * FROM item{}
             ORDER BY published_at DESC, fetched_at DESC, id DESC
             LIMIT $limit START $offset",
            if wheres.is_empty() {
                String::new()
            } else {
                format!(
                    "\n             WHERE {}",
                    wheres.join("\n               AND ")
                )
            }
        );

        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("src", filter.source.as_ref().map(|s| s.0.clone())))
            .bind(("topic", filter.topic.as_ref().map(|t| t.0.clone())))
            .bind(("since", filter.since.map(Datetime::from)))
            .bind(("limit", limit as i64))
            .bind(("offset", filter.offset as i64))
            .await
            .map_err(|e| db_err("listing items", e))?;

        let rows: Vec<ItemRow> = res.take(0).map_err(|e| db_err("listing items", e))?;
        Ok(rows.into_iter().map(Item::from).collect())
    }

    /// Page through every item in a stable order, resuming after `after`.
    ///
    /// For maintenance jobs that must visit each item exactly once — `rssa
    /// topic apply` walks the whole table this way.
    ///
    /// **Keyset, not offset.** A unique `ORDER BY` is not enough on its own:
    /// `START 500` means "skip the first 500 rows *as they are now*", and the
    /// engine is inserting rows the whole time a scan is running. One insert
    /// whose id sorts before the cursor shifts every later page by one and an
    /// item is skipped; one deletion, which retention does on a timer, shifts
    /// it the other way and an item is visited twice. Neither leaves a trace —
    /// the job reports having scanned everything.
    ///
    /// Resuming from the last id seen has no such window: rows before the
    /// cursor cannot move into it, and rows inserted after it are simply picked
    /// up by a later page, which for a retagging job is the right answer
    /// anyway.
    pub async fn scan_after(&self, after: Option<&ItemId>, limit: usize) -> Result<Vec<Item>> {
        let mut res = self
            .store
            .db()
            .query(
                "SELECT * FROM item
                 WHERE ($after = NONE OR id > type::record('item', $after))
                 ORDER BY id LIMIT $limit",
            )
            .bind(("after", after.map(|id| id.0.clone())))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("scanning items", e))?;
        let rows: Vec<ItemRow> = res.take(0).map_err(|e| db_err("scanning items", e))?;
        Ok(rows.into_iter().map(Item::from).collect())
    }

    pub async fn get(&self, id: &ItemId) -> Result<Option<Item>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $id)")
            .bind(("tb", table::ITEM))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching an item", e))?;
        let row: Option<ItemRow> = res.take(0).map_err(|e| db_err("fetching an item", e))?;
        Ok(row.map(Item::from))
    }

    /// Full-text search, backing `rssa search`.
    ///
    /// `topics` narrows to items carrying any of the given topics, which is
    /// what `--topic 'sports politics'` means.
    pub async fn search(
        &self,
        query: &str,
        topics: &[TopicId],
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let topic_records: Vec<RecordId> = topics
            .iter()
            .map(|t| RecordId::new(table::TOPIC, t.0.as_str()))
            .collect();

        let sql = if topic_records.is_empty() {
            "SELECT *, search::score(1) + search::score(2) AS score FROM item
             WHERE (title @1@ $q OR summary @2@ $q)
             ORDER BY score DESC, id DESC
             LIMIT $limit"
        } else {
            "SELECT *, search::score(1) + search::score(2) AS score FROM item
             WHERE (title @1@ $q OR summary @2@ $q)
               AND topics ANYINSIDE $topics
             ORDER BY score DESC, id DESC
             LIMIT $limit"
        };

        let mut res = self
            .store
            .db()
            .query(
                // The topic filter is added only when there is one. As a
                // `($topics = [] OR …)` guard it was an OR in the WHERE, and
                // SurrealDB only considers indexes when every conjunct is
                // ANDed — so the FULLTEXT indexes never drove the search.
                // They still matched, per row, over a scan of the whole table:
                // `docs/data-model.md` says they exist to back `rssa search`,
                // and they were serving only as a membership oracle.
                //
                // The `title @1@ $q OR summary @2@ $q` disjunction is left as
                // it is: both sides are index-backed, which is the case the
                // planner's `MultiIndex` path is for.
                sql,
            )
            .bind(("q", query.to_string()))
            .bind(("topics", topic_records))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("searching items", e))?;

        // The derive has no `flatten`, so the projected `score` is split off the
        // row by hand and the remainder is decoded as an ordinary item.
        let rows: Vec<Value> = res.take(0).map_err(|e| db_err("searching items", e))?;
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

            let mut rebuilt = Object::new();
            for (k, v) in fields {
                rebuilt.insert(k, v);
            }
            let item_row = ItemRow::from_value(Value::Object(rebuilt))
                .map_err(|e| db_err("decoding a search result", e))?;
            hits.push(SearchHit {
                item: Item::from(item_row),
                score,
            });
        }
        Ok(hits)
    }

    /// Mark an item read or starred.
    pub async fn set_flags(
        &self,
        id: &ItemId,
        read: Option<bool>,
        starred: Option<bool>,
    ) -> Result<Option<Item>> {
        let mut res = self
            .store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     read:    IF $read    = NONE THEN read    ELSE $read    END,
                     starred: IF $starred = NONE THEN starred ELSE $starred END
                 }",
            )
            .bind(("tb", table::ITEM))
            .bind(("id", id.0.clone()))
            .bind(("read", read))
            .bind(("starred", starred))
            .await
            .map_err(|e| db_err("updating an item", e))?;
        let row: Option<ItemRow> = res.take(0).map_err(|e| db_err("updating an item", e))?;
        Ok(row.map(Item::from))
    }

    /// Attach topics to an item, replacing whatever it had.
    /// Add one topic to an item, if it does not already carry it.
    ///
    /// One statement for the write, so two people tagging the same item at once
    /// cannot lose one of the tags — which a read, modify and write from the
    /// handler would. `+=` on a SurrealDB array is a set-union for record
    /// links.
    ///
    /// The topic's existence is checked **inside the same transaction**, not by
    /// the caller beforehand. The API does resolve the topic first, but that is
    /// a round trip earlier: a `DELETE /topics/{id}` landing in between left
    /// the item carrying the id of a topic that no longer exists — a state
    /// `docs/data-model.md` calls impossible and nothing scrubs afterwards.
    /// Reading the topic row here puts it in this transaction's read set, so
    /// the two conflict and one of them loses, which is the point.
    pub async fn add_topic(&self, id: &ItemId, topic: &TopicId) -> Result<()> {
        self.store
            .db()
            .query(repo::atomic(
                "LET $t = type::record($ttb, $topic);
                 IF array::len((SELECT VALUE id FROM topic WHERE id = $t)) = 0 {
                     THROW 'no such topic';
                 };
                 UPDATE type::record($tb, $id) SET topics += $t WHERE $t NOT IN topics;",
            ))
            .bind(("tb", table::ITEM))
            .bind(("id", id.0.clone()))
            .bind(("ttb", table::TOPIC))
            .bind(("topic", topic.0.clone()))
            .await
            .map_err(|e| db_err("tagging an item", e))?
            .check()
            .map_err(|e| db_err("tagging an item", e))?;
        Ok(())
    }

    /// Take one topic off an item. Removing a tag it does not carry is not an
    /// error — the caller asked for a state, and it is already in it.
    pub async fn remove_topic(&self, id: &ItemId, topic: &TopicId) -> Result<()> {
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) SET topics -= type::record($ttb, $topic)")
            .bind(("tb", table::ITEM))
            .bind(("id", id.0.clone()))
            .bind(("ttb", table::TOPIC))
            .bind(("topic", topic.0.clone()))
            .await
            .map_err(|e| db_err("untagging an item", e))?
            .check()
            .map_err(|e| db_err("untagging an item", e))?;
        Ok(())
    }

    pub async fn set_topics(&self, id: &ItemId, topics: &[TopicId]) -> Result<()> {
        let records: Vec<RecordId> = topics
            .iter()
            .map(|t| RecordId::new(table::TOPIC, t.0.as_str()))
            .collect();
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) MERGE { topics: $topics }")
            .bind(("tb", table::ITEM))
            .bind(("id", id.0.clone()))
            .bind(("topics", records))
            .await
            .map_err(|e| db_err("tagging an item", e))?
            .check()
            .map_err(|e| db_err("tagging an item", e))?;
        Ok(())
    }

    pub async fn count(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM item GROUP ALL")
            .await
            .map_err(|e| db_err("counting items", e))?;
        let row: Option<CountRow> = res.take(0).map_err(|e| db_err("counting items", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    /// Items stored since a moment — the numerator of the TUI's items/min meter.
    pub async fn count_since(&self, since: chrono::DateTime<chrono::Utc>) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM item WHERE fetched_at >= $since GROUP ALL")
            .bind(("since", Datetime::from(since)))
            .await
            .map_err(|e| db_err("counting recent items", e))?;
        let row: Option<CountRow> = res
            .take(0)
            .map_err(|e| db_err("counting recent items", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    /// Remove items older than a cutoff, for retention policies.
    ///
    /// Deletes in bounded batches rather than one statement.
    ///
    /// A single `DELETE ... RETURN BEFORE` returns the full before-image of
    /// every matched row — titles, summaries, whole article bodies from the
    /// `extract` stage — just to count them. That is fine on a routine sweep of
    /// a few hundred rows and fatal on the first one: someone who runs with
    /// retention off for a year and then enables it matches millions of rows at
    /// once, and the daemon allocates gigabytes to produce a single number. The
    /// sweep interval does not help; it spaces sweeps out, it never bounds one.
    ///
    /// Batching bounds the memory instead, and returns only ids.
    pub async fn prune_before(&self, cutoff: chrono::DateTime<chrono::Utc>) -> Result<u64> {
        /// Rows per statement. Large enough that a routine sweep is one round
        /// trip, small enough that a huge backlog is many cheap ones.
        const BATCH: usize = 1_000;

        let mut removed = 0u64;

        loop {
            // `source` comes back with the id so the per-feed counter can be
            // brought down with the rows. `item_count` only ever went up:
            // `record_success` adds to it and nothing subtracted, so on a feed
            // with a 30-day retention window the ITEMS column in `rssa feed
            // list` and in the TUI drifted upwards for ever, and the per-domain
            // totals — which sum it — ended up larger than the real item count
            // the header meter shows.
            let mut res = self
                .store
                .db()
                .query(
                    // No ORDER BY, deliberately — see the paging guard's
                    // exemption list. This is a delete loop, not a page: the
                    // rows it reads are the rows it deletes, so the next
                    // iteration runs against a table that no longer contains
                    // them and a tie can never hide a row. An `ORDER BY` here
                    // costs the whole point of the batching: SurrealDB can only
                    // cancel on LIMIT when the statement has no ordering it
                    // cannot serve from an index, so every batch would scan and
                    // sort every remaining matching row — turning a linear
                    // sweep of two million items into a quadratic one.
                    "SELECT id, source FROM item
                     WHERE fetched_at < $cutoff AND starred = false
                     LIMIT $limit",
                )
                .bind(("cutoff", Datetime::from(cutoff)))
                .bind(("limit", BATCH as i64))
                .await
                .map_err(|e| db_err("finding items to prune", e))?;

            #[derive(SurrealValue)]
            struct Doomed {
                id: RecordId,
                source: RecordId,
            }

            let doomed: Vec<Doomed> = res
                .take(0)
                .map_err(|e| db_err("finding items to prune", e))?;

            if doomed.is_empty() {
                break;
            }

            let found = doomed.len();
            // Keyed by the record's string form: `RecordId` has interior
            // mutability and is not a sound map key.
            let mut per_source: std::collections::HashMap<String, (RecordId, i64)> =
                std::collections::HashMap::new();
            let mut ids: Vec<(String, RecordId)> = Vec::with_capacity(found);
            for row in doomed {
                let key = crate::dto::key_of(&row.source);
                per_source.entry(key.clone()).or_insert((row.source, 0)).1 += 1;
                ids.push((key, row.id));
            }

            // One transaction per source, carrying that source's deletions AND
            // its decrement. They used to be two independent queries with the
            // decrement's error merely logged: the delete committed, a write
            // conflict with the ingest lane on the same `source` row lost the
            // decrement, `prune_before` still returned the full count, and
            // `item_count` stayed permanently high with nothing anywhere to
            // recompute it. The counter is only trustworthy if it moves with
            // the rows.
            //
            // Clamped at zero: the counter is a cache of a count, and a cache
            // that has drifted must not go negative when it is corrected.
            let mut by_source: std::collections::HashMap<String, Vec<RecordId>> =
                std::collections::HashMap::new();
            for (key, id) in ids {
                by_source.entry(key).or_default().push(id);
            }

            for (key, (source, n)) in per_source {
                let ids = by_source.remove(&key).unwrap_or_default();
                self.store
                    .db()
                    .query(repo::atomic(
                        "DELETE item WHERE id IN $ids;
                         UPDATE $source SET item_count =
                             IF item_count > $n THEN item_count - $n ELSE 0 END;",
                    ))
                    .bind(("ids", ids))
                    .bind(("source", source))
                    .bind(("n", n))
                    .await
                    .map_err(|e| db_err("pruning items", e))?
                    .check()
                    .map_err(|e| db_err("pruning items", e))?;
            }

            removed += found as u64;

            // A short final batch means there was nothing more to match.
            if found < BATCH {
                break;
            }
        }

        Ok(removed)
    }
}

impl Store {
    /// Look up an item id by fingerprint. Used by the merge path when an item
    /// already exists and new provenance must be recorded against it.
    pub async fn item_id_by_fingerprint(&self, fingerprint: &str) -> Result<Option<ItemId>> {
        let mut res = self
            .db()
            .query("SELECT VALUE id FROM item WHERE fingerprint = $fp LIMIT 1")
            .bind(("fp", fingerprint.to_string()))
            .await
            .map_err(|e| db_err("looking up an item by fingerprint", e))?;
        let ids: Vec<RecordId> = res
            .take(0)
            .map_err(|e| db_err("looking up an item by fingerprint", e))?;
        Ok(ids.first().map(|r| ItemId::new(crate::dto::key_of(r))))
    }
}
