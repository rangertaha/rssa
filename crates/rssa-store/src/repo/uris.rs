//! Uri records — the URIs the scheduler fires on.

use crate::dto::{config_map_to_json, json_to_value, status_str, table, UriRow};
use crate::repo::{atomic, db_err, is_unique_violation};
use crate::Store;
use rssa_core::model::{DomainId, Uri, UriId, UriStatus};
use rssa_core::{Error, Result};
use std::collections::BTreeMap;
use surrealdb::types::{Datetime, RecordId};
use url::Url;

/// The fields `rssa feed update` may change. `None` leaves a field alone, which
/// is what makes `update` a merge rather than a replace.
#[derive(Debug, Default, Clone)]
pub struct UriUpdate {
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
    /// Re-parent this URI, or detach it.
    ///
    /// Two layers of `Option` because there are three requests, not two:
    /// `None` leaves the parent alone, `Some(None)` detaches, `Some(Some(id))`
    /// sets it. The same distinction `clear_title` needs a separate flag for —
    /// carried in the type here because a parent has no empty string to abuse.
    pub parent: Option<Option<UriId>>,
    /// Replaces the whole config, like the fields above — retargeting a URI
    /// from the `html` scraper to `feed` must not leave the scraper's selectors
    /// behind for the plugin loader to pick up. An empty map therefore clears
    /// the config rather than meaning "change nothing".
    pub config: Option<BTreeMap<String, toml::Value>>,
}

impl UriUpdate {
    pub fn is_empty(&self) -> bool {
        self.schedules.is_none()
            && self.downloaders.is_none()
            && self.enabled.is_none()
            && self.title.is_none()
            && !self.clear_title
            && self.config.is_none()
            && self.parent.is_none()
    }
}

/// The projection every URI read uses.
///
/// `push_active` is **derived on every read**, not stored on the row. A feed
/// with a live WebSub subscription is not polled, so this decides whether the
/// scheduler fetches it at all — and a cached copy of that answer is the
/// "derived state, silently stale" shape this codebase has retired once
/// already. If it were a column, a subscription that lapsed while the daemon
/// was stopped would leave a feed permanently unpolled and permanently green.
///
/// It is index-backed: `subscription_uri` is unique on `uri`, so this is a point
/// lookup per row rather than a scan.
///
/// Asked for by name because `SELECT *` alone comes back without it and `UriRow`
/// fails to decode — which is what stops a new read quietly reporting every feed
/// as unsubscribed.
const SELECT_URI: &str = "SELECT *, \
     array::len((SELECT VALUE id FROM subscription \
                 WHERE uri = $parent.id AND state = 'active')) > 0 AS push_active";

/// The same projection on a `CREATE` or `UPDATE`'s `RETURN`.
///
/// Separate from [`SELECT_URI`] only because the subquery reaches the row being
/// written through `id` rather than `$parent.id`. A write that returns a `Uri`
/// has to carry it: the value ends up in a PATCH response, and reporting a
/// subscribed feed as unsubscribed there would be the API contradicting the
/// list it was read from.
const RETURN_URI: &str = "RETURN *, \
     array::len((SELECT VALUE id FROM subscription \
                 WHERE uri = $this.id AND state = 'active')) > 0 AS push_active";

pub struct Uris<'a> {
    store: &'a Store,
}

impl<'a> Uris<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Every URI, including disabled ones. The scheduler loads this at
    /// startup and filters itself.
    pub async fn list(&self) -> Result<Vec<Uri>> {
        self.query_uris(&format!("{SELECT_URI} FROM uri ORDER BY url"), vec![])
            .await
    }

    pub async fn list_by_domain(&self, domain: &DomainId) -> Result<Vec<Uri>> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "{SELECT_URI} FROM uri WHERE domain = type::record($tb, $id) ORDER BY url"
            ))
            .bind(("tb", table::DOMAIN))
            .bind(("id", domain.0.clone()))
            .await
            .map_err(|e| db_err("listing URIs", e))?;
        let rows: Vec<UriRow> = res.take(0).map_err(|e| db_err("listing URIs", e))?;
        self.decode(rows).await
    }

    /// Direct children of a URI — one level of the `URI -> URI` chain.
    pub async fn children(&self, parent: &UriId) -> Result<Vec<Uri>> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "{SELECT_URI} FROM uri WHERE parent = type::record($tb, $id) ORDER BY url"
            ))
            .bind(("tb", table::URI))
            .bind(("id", parent.0.clone()))
            .await
            .map_err(|e| db_err("listing child URIs", e))?;
        let rows: Vec<UriRow> = res.take(0).map_err(|e| db_err("listing child URIs", e))?;
        self.decode(rows).await
    }

    pub async fn get(&self, id: &UriId) -> Result<Option<Uri>> {
        let mut res = self
            .store
            .db()
            .query(format!("{SELECT_URI} FROM type::record($tb, $id)"))
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching a URI", e))?;
        let row: Option<UriRow> = res.take(0).map_err(|e| db_err("fetching a URI", e))?;
        self.decode_one(row).await
    }

    /// Look a URI up by URL — how every `rssa feed` verb addresses one.
    pub async fn by_url(&self, url: &Url) -> Result<Option<Uri>> {
        let mut res = self
            .store
            .db()
            .query(format!("{SELECT_URI} FROM uri WHERE url = $url LIMIT 1"))
            .bind(("url", url.to_string()))
            .await
            .map_err(|e| db_err("fetching a URI by url", e))?;
        let row: Option<UriRow> = res.take(0).map_err(|e| db_err("fetching a URI", e))?;
        self.decode_one(row).await
    }

    /// Create a URI under `domain`.
    ///
    /// Fails with a clear message if the URL is already tracked, rather than
    /// silently creating a second copy that would fetch the same feed twice.
    #[allow(clippy::too_many_arguments)]
    /// Create a URI, deriving its domain from its own URL.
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
    /// Track a new URI.
    ///
    /// Takes a [`rssa_core::model::FetchableUrl`], not a `Url`, so a URL the
    /// scheduler can never
    /// poll cannot reach the table. The check used to be re-implemented at each
    /// entry point and the copies drifted; worst, the path that creates URIs
    /// from a publisher's own markup had no copy at all, so an
    /// `<link rel="alternate" href="ftp://…">` became a feed that failed on
    /// every run for ever.
    pub async fn create(
        &self,
        url: &rssa_core::model::FetchableUrl,
        downloaders: Vec<String>,
        schedules: Vec<String>,
        parent: Option<&UriId>,
        config: BTreeMap<String, toml::Value>,
    ) -> Result<Uri> {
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
            .query(format!(
                "CREATE uri SET
                     domain = type::record($dtb, $did),
                     parent = IF $pid = NONE THEN NONE ELSE type::record($stb, $pid) END,
                     url = $url, title = NONE,
                     downloaders = $downloaders, schedules = $schedules,
                     config = $config, extract_rules = [],
                     enabled = $enabled, status = 'new',
                     etag = NONE, last_modified = NONE,
                     last_run = NONE, next_run = NONE, last_error = NONE,
                     failure_count = 0, backoff_until = NONE, object_count = 0,
                     created_at = $now, updated_at = $now
                     {RETURN_URI}"
            ))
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
            .bind(("stb", table::URI))
            .bind(("pid", parent.map(|p| p.0.clone())))
            .bind(("url", url.to_string()))
            .bind(("downloaders", downloaders))
            .bind(("schedules", schedules))
            .bind(("config", json_to_value(&config_map_to_json(&config))))
            .bind(("now", now))
            .await
            .map_err(|e| db_err("creating a URI", e))?;

        let errs = q.take_errors();
        if let Some((_, e)) = errs.into_iter().next() {
            let msg = e.to_string();
            if is_unique_violation(&msg) {
                return Err(Error::Invalid(format!("{url} is already tracked")));
            }
            return Err(db_err("creating a URI", msg));
        }

        let row: Option<UriRow> = q.take(0).map_err(|e| db_err("creating a URI", e))?;
        self.decode_one(row)
            .await?
            .ok_or_else(|| Error::store("creating a URI returned no record"))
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
    /// way to clear a URI's config at all. `SET` assigns each named field
    /// outright and leaves the unnamed ones alone, which is the documented
    /// contract.
    pub async fn update(&self, id: &UriId, update: UriUpdate) -> Result<Uri> {
        // Same race as `set_extract_rules`: the engine writes this row too.
        crate::repo::retrying("updating a URI", || self.update_once(id, update.clone())).await
    }

    async fn update_once(&self, id: &UriId, update: UriUpdate) -> Result<Uri> {
        if update.is_empty() {
            return self
                .get(id)
                .await?
                .ok_or_else(|| Error::NotFound(format!("uri {id}")));
        }

        let config_json = update
            .config
            .as_ref()
            .map(|c| json_to_value(&config_map_to_json(c)));

        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) SET
                     schedules   = IF $schedules   = NONE THEN schedules   ELSE $schedules   END,
                     downloaders = IF $downloaders = NONE THEN downloaders ELSE $downloaders END,
                     enabled     = IF $enabled     = NONE THEN enabled     ELSE $enabled     END,
                     title       = IF $clear_title THEN NONE
                                   ELSE IF $title = NONE THEN title
                                   ELSE $title END,
                     config      = IF $config      = NONE THEN config      ELSE $config      END,
                     parent      = IF $set_parent THEN $parent ELSE parent END,
                     updated_at  = $now
                     {RETURN_URI}"
            ))
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .bind(("schedules", update.schedules))
            .bind(("downloaders", update.downloaders))
            .bind(("enabled", update.enabled))
            .bind(("title", update.title))
            .bind(("clear_title", update.clear_title))
            .bind(("config", config_json))
            // `$parent = NONE` is how a DETACH is spelled, so "was a parent
            // given?" cannot be asked of the value itself — hence the flag.
            .bind(("set_parent", update.parent.is_some()))
            .bind((
                "parent",
                update
                    .parent
                    .flatten()
                    .map(|p| RecordId::new(table::URI, p.0.as_str())),
            ))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("updating a URI", e))?;

        let row: Option<UriRow> = res.take(0).map_err(|e| db_err("updating a URI", e))?;
        self.decode_one(row)
            .await?
            .ok_or_else(|| Error::NotFound(format!("uri {id}")))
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
        id: &UriId,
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
            .bind(("tb", table::URI))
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
    /// success and the failure counters are cleared, because the URI is
    /// working; but `last_error` keeps the note instead of being blanked, or a
    /// publisher who removed their RSS endpoint while their HTML page kept
    /// working looks perfectly healthy for ever with half of every fetch
    /// failing.
    pub async fn record_success(
        &self,
        id: &UriId,
        new_objects: u64,
        note: Option<&str>,
    ) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     status: 'ok', failure_count: 0, backoff_until: NONE, last_error: $note,
                     last_run: $now,
                     object_count: object_count + $new,
                     updated_at: $now
                 }",
            )
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .bind(("note", note.map(str::to_string)))
            .bind(("new", new_objects as i64))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("recording a successful run", e))?
            .check()
            .map_err(|e| db_err("recording a successful run", e))?;
        Ok(())
    }

    /// Raise a URI's object counter without touching its health.
    ///
    /// [`Self::record_success`] is the fetch path: it also stamps `last_run`,
    /// clears the failure count and marks the URI healthy. An import has done
    /// none of those things — nothing was fetched — so it uses this instead. A
    /// URI that arrived with objects and no health history should read as NEW
    /// and still show how many objects it holds.
    pub async fn add_objects(&self, id: &UriId, n: u64) -> Result<()> {
        if n == 0 {
            return Ok(());
        }
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) SET object_count = object_count + $n")
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .bind(("n", n as i64))
            .await
            .map_err(|e| db_err("counting imported objects", e))?
            .check()
            .map_err(|e| db_err("counting imported objects", e))?;
        Ok(())
    }

    /// Replace a URI's extraction rules.
    ///
    /// Whole-list replacement rather than a merge: the rules are a tree, and
    /// "merge two trees" has no answer a user could predict. `rssa feed rules`
    /// shows what is stored and sets what you give it.
    pub async fn set_extract_rules(
        &self,
        id: &UriId,
        rules: &[rssa_core::model::ExtractRule],
    ) -> Result<Uri> {
        // Retried on a lost race: the scheduler writes `next_run` on this same
        // row on every tick, so a `PATCH` that lands on the wrong millisecond
        // came back as a 500 about the key-value store for a request that was
        // perfectly correct. The end-to-end suite caught it as a flaky test.
        crate::repo::retrying("setting extraction rules", || {
            self.set_extract_rules_once(id, rules)
        })
        .await
    }

    /// Record what a predictor worked out, or clear it.
    ///
    /// `None` clears — which is how prediction is turned off for one source:
    /// the operator's `schedules` was never touched, so it simply takes effect
    /// again. That is the whole reason these are separate fields.
    ///
    /// Retried on a lost race for the same reason `set_extract_rules` is: the
    /// scheduler writes `next_run` on this row on every tick, and a job that
    /// lands on the wrong millisecond is a correct request failing.
    pub async fn set_learned_schedule(
        &self,
        id: &UriId,
        schedule: Option<&str>,
        reason: &str,
    ) -> Result<()> {
        crate::repo::retrying("recording a learned schedule", || async {
            self.store
                .db()
                .query(
                    "UPDATE type::record($tb, $id) SET
                         learned_schedule = $schedule,
                         learned_at = $now,
                         learned_reason = $reason",
                )
                .bind(("tb", table::URI))
                .bind(("id", id.0.clone()))
                .bind(("schedule", schedule.map(str::to_string)))
                .bind(("now", Datetime::from(chrono::Utc::now())))
                .bind(("reason", reason.to_string()))
                .await
                .map_err(|e| db_err("recording a learned schedule", e))?
                .check()
                .map_err(|e| db_err("recording a learned schedule", e))?;
            Ok(())
        })
        .await
    }

    /// Rules are rows now, so this writes rows and then reads the URI back.
    ///
    /// Two statements rather than one because they are two tables. The write is
    /// atomic within itself — `Rules::set` deletes and recreates in one
    /// transaction — and the read after it is the same read any caller would
    /// do, so a concurrent edit shows up as the later value rather than as a
    /// half-applied chain.
    async fn set_extract_rules_once(
        &self,
        id: &UriId,
        rules: &[rssa_core::model::ExtractRule],
    ) -> Result<Uri> {
        self.store.rules().set(id, rules).await?;

        // `updated_at` is still the URI's, because a rule change IS a change to
        // the source as far as anybody reading the list is concerned.
        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) SET updated_at = time::now() {RETURN_URI}"
            ))
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("setting extraction rules", e))?;
        let row: Option<UriRow> = res
            .take(0)
            .map_err(|e| db_err("setting extraction rules", e))?;
        self.decode_one(row)
            .await?
            .ok_or_else(|| Error::NotFound(format!("uri {id}")))
    }

    /// Record a failure, returning the URI's new failure count.
    ///
    /// **Does not touch `backoff_until`.** It used to write it, always as
    /// `NONE`, because its only caller has no deadline to give it yet — the
    /// delay is a function of the count this call returns. So the pair wrote
    /// `backoff_until = NONE` and then wrote the real deadline a round-trip
    /// later, leaving a window in which a URI that had failed eleven times
    /// and was six hours into a backoff had none at all. If the second write
    /// did not land — the caller only logs a warning — the window never closed:
    /// `is_runnable` went true again and every subsequent timer fetched a feed
    /// that had failed twelve times.
    ///
    /// Leaving the old deadline in place until [`record_failure_backoff`]
    /// replaces it is strictly safer. The worst case is a URI that retries
    /// on its previous, shorter backoff — not one that is hammered.
    ///
    /// [`record_failure_backoff`]: Self::record_failure_backoff
    pub async fn record_failure(&self, id: &UriId, error: &str) -> Result<u32> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) MERGE {{
                     status: $status,
                     failure_count: failure_count + 1,
                     last_error: $error,
                     last_run: $now,
                     updated_at: $now
                 }} {RETURN_URI}"
            ))
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .bind(("status", status_str(UriStatus::Error)))
            .bind(("error", error.to_string()))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("recording a failed run", e))?;

        let row: Option<UriRow> = res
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
        id: &UriId,
        until: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     status: 'backoff', backoff_until: $until
                 }",
            )
            .bind(("tb", table::URI))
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
        id: &UriId,
        next_run: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<()> {
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) MERGE { next_run: $next }")
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .bind(("next", next_run.map(Datetime::from)))
            .await
            .map_err(|e| db_err("setting the next run time", e))?
            .check()
            .map_err(|e| db_err("setting the next run time", e))?;
        Ok(())
    }

    /// Delete a URI and everything that hangs off it.
    ///
    /// # Four tables, and three of them were wrong
    ///
    /// This said `DELETE item`, and migration 10 removed the `item` table. A
    /// missing table aborts the transaction, so the whole cascade failed and
    /// **deleting a feed did nothing at all** — `DELETE /api/v1/feeds/{id}`
    /// returned an error about a table nobody had heard of. Nothing caught it
    /// because no test deleted a URI; this one now does.
    ///
    /// `link` is here because a `RELATION` table is not cascaded either, and
    /// promotion means an article has edges as a matter of course now. An edge
    /// left behind points at a record that no longer exists, which the graph
    /// says cannot happen.
    ///
    /// # Which objects go with it
    ///
    /// The ones **nothing else holds**. Where an object was found is a
    /// `found` edge, and an object has one per URI whose crawl reached it: a
    /// story carried by two feeds, a person named in bylines on two sites.
    /// Deleting one of those URIs removes its edge and keeps the object,
    /// because someone else still holds it; deleting the last removes the
    /// object, because nothing does. That answers, precisely, the question a
    /// previous version of this had to guess at — it never deleted a promoted
    /// person at all, for fear of taking somebody else's byline with it, and
    /// left the ones nobody else had for a sweep that did not exist.
    ///
    /// A `link` holds too. A person this URI's crawl promoted, from an
    /// article another feed also carries, has one `found` edge — the second
    /// feed's contribution was `Unchanged` and promoted nothing — and the
    /// article's `authored_by` edge is what says they are still wanted. So an
    /// object goes only when no URI found it AND no surviving object links to
    /// it, in two passes: the second catches what the first pass's deletions
    /// released, which is as deep as promotion ever links.
    pub async fn delete(&self, id: &UriId) -> Result<()> {
        self.store
            .db()
            .query(atomic(&format!(
                // What this URI found; then its edges go; then whatever it
                // found that nobody else did goes, with every edge touching
                // it; then everything else keyed on the URI. Both lists come
                // from `repo::OBJECT_EDGES` / `repo::URI_DEPENDENTS` rather
                // than being spelled out here — see those constants for the
                // two tables this cascade silently stopped covering when they
                // were added, and the guard that now makes that impossible.
                "LET $mine = (SELECT VALUE out FROM found
                              WHERE in = type::record($tb, $id));
                 DELETE found WHERE in = type::record($tb, $id);
                 {sweep}
                 {dependents}
                 UPDATE uri SET parent = NONE WHERE parent = type::record($tb, $id);
                 DELETE type::record($tb, $id);",
                sweep = crate::repo::sweep_unheld("$mine"),
                dependents = crate::repo::uri_dependents("= type::record($tb, $id)"),
            )))
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("deleting a URI", e))?
            .check()
            .map_err(|e| db_err("deleting a URI", e))?;
        Ok(())
    }

    pub async fn count(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM uri GROUP ALL")
            .await
            .map_err(|e| db_err("counting URIs", e))?;
        let n: Option<i64> = res.take((0, "n")).map_err(|e| db_err("counting URIs", e))?;
        Ok(n.unwrap_or(0).max(0) as u64)
    }

    async fn query_uris(&self, sql: &str, _binds: Vec<()>) -> Result<Vec<Uri>> {
        let mut res = self
            .store
            .db()
            .query(sql)
            .await
            .map_err(|e| db_err("listing URIs", e))?;
        let rows: Vec<UriRow> = res.take(0).map_err(|e| db_err("listing URIs", e))?;
        self.decode(rows).await
    }

    /// Rows become URIs, with their rules attached. **The only door.**
    ///
    /// Rules moved out of `uri.extract_rules` and into the `rule` table, so a
    /// decoded row no longer carries them — and a read that forgets to attach
    /// them does not fail. It returns a source with NO rules, which is
    /// indistinguishable from a source nobody has written rules for, on a path
    /// that then extracts with the defaults and stores the result. There were
    /// ten places decoding a `UriRow` when the move happened, and this is the
    /// one; `rules_are_read_through_one_door.rs` keeps it that way.
    ///
    /// One query for the whole batch, not one per row: `list()` is how the
    /// scheduler loads every source at startup, and a per-row lookup there is
    /// eighteen thousand queries to answer a question that is one.
    async fn decode(&self, rows: Vec<UriRow>) -> Result<Vec<Uri>> {
        let mut uris: Vec<Uri> = rows
            .into_iter()
            .map(Uri::try_from)
            .collect::<Result<Vec<_>>>()?;

        let ids: Vec<UriId> = uris.iter().map(|u| u.id.clone()).collect();
        let mut by_uri = self.store.rules().for_uris(&ids).await?;
        for uri in &mut uris {
            uri.extract_rules = by_uri.remove(&uri.id).unwrap_or_default();
        }
        Ok(uris)
    }

    /// [`Self::decode`] for the reads that return at most one.
    async fn decode_one(&self, row: Option<UriRow>) -> Result<Option<Uri>> {
        match row {
            Some(row) => Ok(self.decode(vec![row]).await?.into_iter().next()),
            None => Ok(None),
        }
    }
}
