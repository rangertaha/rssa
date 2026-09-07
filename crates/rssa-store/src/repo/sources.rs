//! Source records — the URIs the scheduler fires on.

use crate::dto::{config_map_to_json, json_to_value, status_str, table, SourceRow};
use crate::repo::{atomic, db_err, is_unique_violation};
use crate::Store;
use rssa_core::model::{DomainId, Source, SourceId, SourceStatus};
use rssa_core::{Error, Result};
use std::collections::BTreeMap;
use surrealdb::types::Datetime;
use url::Url;

/// The fields `rssa feed update` may change. `None` leaves a field alone, which
/// is what makes `update` a merge rather than a replace.
#[derive(Debug, Default, Clone)]
pub struct SourceUpdate {
    /// Replaces the whole schedule set — `feed update <url> -s '@hourly'` reads
    /// as "this feed is now hourly", not "also hourly".
    pub schedules: Option<Vec<String>>,
    pub downloaders: Option<Vec<String>>,
    pub enabled: Option<bool>,
    pub title: Option<String>,
    /// Remove the stored title, letting the publisher's be adopted again.
    ///
    /// Separate from `title` because `Option<String>` has no spelling for
    /// "clear it": `None` already means "leave it alone". A title could be set
    /// and never removed — `PATCH {"title": null}` returned 200 and changed
    /// nothing, and `""` stored an empty title that `adopt_title` then refused
    /// to replace, so the feed stayed permanently unnamed and unsearchable.
    pub clear_title: bool,
    /// Replaces the whole config, like the fields above — retargeting a source
    /// from the `html` scraper to `feed` must not leave the scraper's selectors
    /// behind for the plugin loader to pick up. An empty map therefore clears
    /// the config rather than meaning "change nothing".
    pub config: Option<BTreeMap<String, toml::Value>>,
}

impl SourceUpdate {
    pub fn is_empty(&self) -> bool {
        self.schedules.is_none()
            && self.downloaders.is_none()
            && self.enabled.is_none()
            && self.title.is_none()
            && !self.clear_title
            && self.config.is_none()
    }
}

pub struct Sources<'a> {
    store: &'a Store,
}

impl<'a> Sources<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Every source, including disabled ones. The scheduler loads this at
    /// startup and filters itself.
    pub async fn list(&self) -> Result<Vec<Source>> {
        self.query_sources("SELECT * FROM source ORDER BY url", vec![])
            .await
    }

    pub async fn list_by_domain(&self, domain: &DomainId) -> Result<Vec<Source>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM source WHERE domain = type::record($tb, $id) ORDER BY url")
            .bind(("tb", table::DOMAIN))
            .bind(("id", domain.0.clone()))
            .await
            .map_err(|e| db_err("listing sources", e))?;
        let rows: Vec<SourceRow> = res.take(0).map_err(|e| db_err("listing sources", e))?;
        rows.into_iter().map(Source::try_from).collect()
    }

    /// Direct children of a source — one level of the `URI -> URI` chain.
    pub async fn children(&self, parent: &SourceId) -> Result<Vec<Source>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM source WHERE parent = type::record($tb, $id) ORDER BY url")
            .bind(("tb", table::SOURCE))
            .bind(("id", parent.0.clone()))
            .await
            .map_err(|e| db_err("listing child sources", e))?;
        let rows: Vec<SourceRow> = res
            .take(0)
            .map_err(|e| db_err("listing child sources", e))?;
        rows.into_iter().map(Source::try_from).collect()
    }

    pub async fn get(&self, id: &SourceId) -> Result<Option<Source>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $id)")
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching a source", e))?;
        let row: Option<SourceRow> = res.take(0).map_err(|e| db_err("fetching a source", e))?;
        row.map(Source::try_from).transpose()
    }

    /// Look a source up by URL — how every `rssa feed` verb addresses one.
    pub async fn by_url(&self, url: &Url) -> Result<Option<Source>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM source WHERE url = $url LIMIT 1")
            .bind(("url", url.to_string()))
            .await
            .map_err(|e| db_err("fetching a source by url", e))?;
        let row: Option<SourceRow> = res.take(0).map_err(|e| db_err("fetching a source", e))?;
        row.map(Source::try_from).transpose()
    }

    /// Create a source under `domain`.
    ///
    /// Fails with a clear message if the URL is already tracked, rather than
    /// silently creating a second copy that would fetch the same feed twice.
    #[allow(clippy::too_many_arguments)]
    /// Create a source, deriving its domain from its own URL.
    ///
    /// The domain is **not** a parameter, and that is the point. It used to be,
    /// and the two callers then disagreed: the API derived it with
    /// `DomainKey::of` from the new URL, while discovery passed the *parent's*
    /// domain. A page advertising its feed on another host — `feeds.<brand>.com`
    /// or any CDN split, which is ordinary — was therefore filed under the
    /// parent's site: it inherited that site's `enabled` flag rather than its
    /// own, was enabled, disabled and deleted with the wrong site, and landed in
    /// the wrong per-domain totals.
    ///
    /// `DomainKey::of` documents itself as the only way to make a domain key;
    /// letting a caller hand in a `Domain` was the hole in that. Now the rule
    /// lives with the write, so both callers get it and neither can forget.
    /// Track a new source.
    ///
    /// Takes a [`rssa_core::model::FetchableUrl`], not a `Url`, so a URL the
    /// scheduler can never
    /// poll cannot reach the table. The check used to be re-implemented at each
    /// entry point and the copies drifted; worst, the path that creates sources
    /// from a publisher's own markup had no copy at all, so an
    /// `<link rel="alternate" href="ftp://…">` became a feed that failed on
    /// every run for ever.
    pub async fn create(
        &self,
        url: &rssa_core::model::FetchableUrl,
        downloaders: Vec<String>,
        schedules: Vec<String>,
        parent: Option<&SourceId>,
        config: BTreeMap<String, toml::Value>,
    ) -> Result<Source> {
        let url = url.as_url();
        if self.by_url(url).await?.is_some() {
            return Err(Error::Invalid(format!("{url} is already tracked")));
        }

        let domain = &crate::repo::Domains::new(self.store)
            .ensure(&crate::repo::DomainKey::of(url)?)
            .await?;

        let now = Datetime::from(chrono::Utc::now());
        let mut q = self
            .store
            .db()
            .query(
                "CREATE source SET
                     domain = type::record($dtb, $did),
                     parent = IF $pid = NONE THEN NONE ELSE type::record($stb, $pid) END,
                     url = $url, title = NONE,
                     downloaders = $downloaders, schedules = $schedules,
                     config = $config, extract_rules = [],
                     enabled = $enabled, status = 'new',
                     etag = NONE, last_modified = NONE,
                     last_run = NONE, next_run = NONE, last_error = NONE,
                     failure_count = 0, backoff_until = NONE, item_count = 0,
                     created_at = $now, updated_at = $now",
            )
            .bind(("dtb", table::DOMAIN))
            .bind(("did", domain.id.0.clone()))
            // A feed inherits its domain's switch. `enabled = true` was
            // hardcoded, and the `&Domain` this function is handed was used
            // only for its id — so adding a feed to a site the operator had
            // turned off produced a live feed, and rssa went back to talking to
            // a publisher it had been told not to talk to. Discovery under a
            // disabled origin did the same, one child at a time, while
            // `GET /api/v1/domains` still reported the domain off.
            .bind(("enabled", domain.enabled))
            .bind(("stb", table::SOURCE))
            .bind(("pid", parent.map(|p| p.0.clone())))
            .bind(("url", url.to_string()))
            .bind(("downloaders", downloaders))
            .bind(("schedules", schedules))
            .bind(("config", json_to_value(&config_map_to_json(&config))))
            .bind(("now", now))
            .await
            .map_err(|e| db_err("creating a source", e))?;

        let errs = q.take_errors();
        if let Some((_, e)) = errs.into_iter().next() {
            let msg = e.to_string();
            if is_unique_violation(&msg) {
                return Err(Error::Invalid(format!("{url} is already tracked")));
            }
            return Err(db_err("creating a source", msg));
        }

        let row: Option<SourceRow> = q.take(0).map_err(|e| db_err("creating a source", e))?;
        row.ok_or_else(|| Error::store("creating a source returned no record"))
            .and_then(Source::try_from)
    }

    /// Apply a partial update. Absent fields are left as they are, and a field
    /// that is present replaces that field's whole value.
    ///
    /// Written with `SET` rather than `MERGE` because `MERGE` recurses: where
    /// the stored and incoming values at a path are both objects it descends
    /// and overwrites only the leaves. `schedules` and `downloaders` are arrays,
    /// which `MERGE` treats as leaves, so they replaced correctly and hid the
    /// problem — but `config` is a nested object, so merging left the previous
    /// plugin's settings behind forever and made `config = {}` a no-op with no
    /// way to clear a source's config at all. `SET` assigns each named field
    /// outright and leaves the unnamed ones alone, which is the documented
    /// contract.
    pub async fn update(&self, id: &SourceId, update: SourceUpdate) -> Result<Source> {
        // Same race as `set_extract_rules`: the engine writes this row too.
        crate::repo::retrying("updating a source", || self.update_once(id, update.clone())).await
    }

    async fn update_once(&self, id: &SourceId, update: SourceUpdate) -> Result<Source> {
        if update.is_empty() {
            return self
                .get(id)
                .await?
                .ok_or_else(|| Error::NotFound(format!("source {id}")));
        }

        let config_json = update
            .config
            .as_ref()
            .map(|c| json_to_value(&config_map_to_json(c)));

        let mut res = self
            .store
            .db()
            .query(
                "UPDATE type::record($tb, $id) SET
                     schedules   = IF $schedules   = NONE THEN schedules   ELSE $schedules   END,
                     downloaders = IF $downloaders = NONE THEN downloaders ELSE $downloaders END,
                     enabled     = IF $enabled     = NONE THEN enabled     ELSE $enabled     END,
                     title       = IF $clear_title THEN NONE
                                   ELSE IF $title = NONE THEN title
                                   ELSE $title END,
                     config      = IF $config      = NONE THEN config      ELSE $config      END,
                     updated_at  = $now",
            )
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .bind(("schedules", update.schedules))
            .bind(("downloaders", update.downloaders))
            .bind(("enabled", update.enabled))
            .bind(("title", update.title))
            .bind(("clear_title", update.clear_title))
            .bind(("config", config_json))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("updating a source", e))?;

        let row: Option<SourceRow> = res.take(0).map_err(|e| db_err("updating a source", e))?;
        row.ok_or_else(|| Error::NotFound(format!("source {id}")))
            .and_then(Source::try_from)
    }

    /// Store the HTTP validators from a fetch, so the next one can be
    /// conditional and an unchanged feed costs a 304 with no body.
    ///
    /// Separate from [`record_success`](Self::record_success) because the two
    /// are written by different parts of the engine: the merge task knows the
    /// validators, the bookkeeper knows the outcome. They touch disjoint
    /// fields, so neither can clobber the other.
    pub async fn set_cache_hints(
        &self,
        id: &SourceId,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> Result<()> {
        if etag.is_none() && last_modified.is_none() {
            return Ok(());
        }
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     etag: IF $etag = NONE THEN etag ELSE $etag END,
                     last_modified: IF $lm = NONE THEN last_modified ELSE $lm END
                 }",
            )
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .bind(("etag", etag))
            .bind(("lm", last_modified))
            .await
            .map_err(|e| db_err("storing cache validators", e))?
            .check()
            .map_err(|e| db_err("storing cache validators", e))?;
        Ok(())
    }

    /// Record the outcome of a successful run, clearing any backoff.
    ///
    /// Deliberately does not touch `next_run`: the scheduler owns that field
    /// and writes it through [`set_next_run`](Self::set_next_run). Two writers
    /// would mean a successful fetch blanking the next scheduled time.
    /// Record a successful run, optionally keeping a note about it.
    ///
    /// `note` is for a run that produced items while *something* still went
    /// wrong — one downloader of two failing permanently, say. The run is a
    /// success and the failure counters are cleared, because the source is
    /// working; but `last_error` keeps the note instead of being blanked, or a
    /// publisher who removed their RSS endpoint while their HTML page kept
    /// working looks perfectly healthy for ever with half of every fetch
    /// failing.
    pub async fn record_success(
        &self,
        id: &SourceId,
        new_items: u64,
        note: Option<&str>,
    ) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     status: 'ok', failure_count: 0, backoff_until: NONE, last_error: $note,
                     last_run: $now,
                     item_count: item_count + $new,
                     updated_at: $now
                 }",
            )
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .bind(("note", note.map(str::to_string)))
            .bind(("new", new_items as i64))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("recording a successful run", e))?
            .check()
            .map_err(|e| db_err("recording a successful run", e))?;
        Ok(())
    }

    /// Replace a source's extraction rules.
    ///
    /// Whole-list replacement rather than a merge: the rules are a tree, and
    /// "merge two trees" has no answer a user could predict. `rssa feed rules`
    /// shows what is stored and sets what you give it.
    pub async fn set_extract_rules(
        &self,
        id: &SourceId,
        rules: &[rssa_core::model::ExtractRule],
    ) -> Result<Source> {
        // Retried on a lost race: the scheduler writes `next_run` on this same
        // row on every tick, so a `PATCH` that lands on the wrong millisecond
        // came back as a 500 about the key-value store for a request that was
        // perfectly correct. The end-to-end suite caught it as a flaky test.
        crate::repo::retrying("setting extraction rules", || {
            self.set_extract_rules_once(id, rules)
        })
        .await
    }

    async fn set_extract_rules_once(
        &self,
        id: &SourceId,
        rules: &[rssa_core::model::ExtractRule],
    ) -> Result<Source> {
        let value = json_to_value(&serde_json::to_value(rules).unwrap_or_default());
        let mut res = self
            .store
            .db()
            .query("UPDATE type::record($tb, $id) MERGE { extract_rules: $rules }")
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .bind(("rules", value))
            .await
            .map_err(|e| db_err("setting extraction rules", e))?;
        let row: Option<SourceRow> = res
            .take(0)
            .map_err(|e| db_err("setting extraction rules", e))?;
        row.map(Source::try_from)
            .transpose()?
            .ok_or_else(|| Error::NotFound(format!("source {id}")))
    }

    /// Record a failure, returning the source's new failure count.
    ///
    /// **Does not touch `backoff_until`.** It used to write it, always as
    /// `NONE`, because its only caller has no deadline to give it yet — the
    /// delay is a function of the count this call returns. So the pair wrote
    /// `backoff_until = NONE` and then wrote the real deadline a round-trip
    /// later, leaving a window in which a source that had failed eleven times
    /// and was six hours into a backoff had none at all. If the second write
    /// did not land — the caller only logs a warning — the window never closed:
    /// `is_runnable` went true again and every subsequent timer fetched a feed
    /// that had failed twelve times.
    ///
    /// Leaving the old deadline in place until [`record_failure_backoff`]
    /// replaces it is strictly safer. The worst case is a source that retries
    /// on its previous, shorter backoff — not one that is hammered.
    ///
    /// [`record_failure_backoff`]: Self::record_failure_backoff
    pub async fn record_failure(&self, id: &SourceId, error: &str) -> Result<u32> {
        let mut res = self
            .store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     status: $status,
                     failure_count: failure_count + 1,
                     last_error: $error,
                     last_run: $now,
                     updated_at: $now
                 }",
            )
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .bind(("status", status_str(SourceStatus::Error)))
            .bind(("error", error.to_string()))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("recording a failed run", e))?;

        let row: Option<SourceRow> = res
            .take(0)
            .map_err(|e| db_err("recording a failed run", e))?;
        Ok(row.map(|r| r.failure_count.max(0) as u32).unwrap_or(0))
    }

    /// Set the backoff deadline earned by the failures recorded so far.
    ///
    /// Separate from [`record_failure`](Self::record_failure) because the delay
    /// is a function of the new failure count, which only exists after that
    /// write returns.
    pub async fn record_failure_backoff(
        &self,
        id: &SourceId,
        until: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     status: 'backoff', backoff_until: $until
                 }",
            )
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .bind(("until", Datetime::from(until)))
            .await
            .map_err(|e| db_err("setting a backoff deadline", e))?
            .check()
            .map_err(|e| db_err("setting a backoff deadline", e))?;
        Ok(())
    }

    /// Store the next scheduled fire time, for `rssa feed list` and the TUI.
    pub async fn set_next_run(
        &self,
        id: &SourceId,
        next_run: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<()> {
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) MERGE { next_run: $next }")
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .bind(("next", next_run.map(Datetime::from)))
            .await
            .map_err(|e| db_err("setting the next run time", e))?
            .check()
            .map_err(|e| db_err("setting the next run time", e))?;
        Ok(())
    }

    /// Delete a source and every item it produced.
    pub async fn delete(&self, id: &SourceId) -> Result<()> {
        self.store
            .db()
            .query(atomic(
                "DELETE item WHERE source = type::record($tb, $id);
                 DELETE run  WHERE source = type::record($tb, $id);
                 UPDATE source SET parent = NONE WHERE parent = type::record($tb, $id);
                 DELETE type::record($tb, $id);",
            ))
            .bind(("tb", table::SOURCE))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("deleting a source", e))?
            .check()
            .map_err(|e| db_err("deleting a source", e))?;
        Ok(())
    }

    pub async fn count(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM source GROUP ALL")
            .await
            .map_err(|e| db_err("counting sources", e))?;
        let n: Option<i64> = res
            .take((0, "n"))
            .map_err(|e| db_err("counting sources", e))?;
        Ok(n.unwrap_or(0).max(0) as u64)
    }

    async fn query_sources(&self, sql: &str, _binds: Vec<()>) -> Result<Vec<Source>> {
        let mut res = self
            .store
            .db()
            .query(sql)
            .await
            .map_err(|e| db_err("listing sources", e))?;
        let rows: Vec<SourceRow> = res.take(0).map_err(|e| db_err("listing sources", e))?;
        rows.into_iter().map(Source::try_from).collect()
    }
}
