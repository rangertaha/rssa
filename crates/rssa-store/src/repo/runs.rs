//! Run history — one record per fetch, for the TUI's activity view.

use crate::dto::{run_status_str, table, trigger_str, RunRow};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::{Run, RunStatus, Trigger, UriId};
use rssa_core::Result;
use surrealdb::types::Datetime;
use surrealdb::types::RecordId;

pub struct Runs<'a> {
    store: &'a Store,
}

impl<'a> Runs<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Open a run record when a fetch starts.
    pub async fn start(&self, source: &UriId, trigger: Trigger) -> Result<String> {
        let mut res = self
            .store
            .db()
            .query(
                "CREATE run SET uri = type::record($tb, $id), trigger = $trigger,
                 started_at = $now, finished_at = NONE, status = 'running',
                 objects_found = 0, objects_new = 0, error = NONE",
            )
            .bind(("tb", table::URI))
            .bind(("id", source.0.clone()))
            .bind(("trigger", trigger_str(trigger)))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("opening a run record", e))?;
        let row: Option<RunRow> = res.take(0).map_err(|e| db_err("opening a run record", e))?;
        Ok(row.map(|r| crate::dto::key_of(&r.id)).unwrap_or_default())
    }

    /// Close a run record with its outcome.
    pub async fn finish(
        &self,
        run_id: &str,
        status: RunStatus,
        objects_found: u64,
        objects_new: u64,
        error: Option<String>,
    ) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     status: $status, finished_at: $now,
                     objects_found: $found, objects_new: $new, error: $error
                 }",
            )
            .bind(("tb", table::RUN))
            .bind(("id", run_id.to_string()))
            .bind(("status", run_status_str(status)))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .bind(("found", objects_found as i64))
            .bind(("new", objects_new as i64))
            .bind(("error", error))
            .await
            .map_err(|e| db_err("closing a run record", e))?
            .check()
            .map_err(|e| db_err("closing a run record", e))?;
        Ok(())
    }

    /// Every run that started after `after`, oldest first.
    ///
    /// For the observation fold, which needs a window rather than a count. One
    /// query for every URI at once: the alternative is a query per URI per
    /// fold, which is eighteen thousand round trips to answer a question that
    /// is one, and the fold then filters each run against that URI's own
    /// watermark.
    ///
    /// Bounded by run retention, so this cannot grow without end — the sweep
    /// that makes the fold necessary is also what caps it.
    pub async fn since(&self, after: Option<chrono::DateTime<chrono::Utc>>) -> Result<Vec<Run>> {
        // The WHERE is written only when there IS one, for the reason spelled
        // out twenty lines below in `recent`: `($p = NONE OR …)` is an OR, and
        // SurrealDB considers an index only when every conjunct is ANDed. With
        // the guard in the string this sorted the whole `run` table on every
        // fold — a million rows on a daemon polling five hundred feeds hourly —
        // to return the few hundred newer than the watermark, with
        // `run_started` sitting unused.
        let sql = match after {
            Some(_) => "SELECT * FROM run WHERE started_at > $after ORDER BY started_at, id",
            None => "SELECT * FROM run ORDER BY started_at, id",
        };
        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("after", after.map(Datetime::from)))
            .await
            .map_err(|e| db_err("reading runs to fold", e))?;
        let rows: Vec<RunRow> = res.take(0).map_err(|e| db_err("reading runs to fold", e))?;
        Ok(rows.into_iter().map(Run::from).collect())
    }

    /// Recent runs, newest first. Optionally for one URI.
    ///
    /// The `id` tiebreak makes the order total: several runs of one URI can
    /// start in the same millisecond — a scan fires a fetch per discovered
    /// feed — and without it `LIMIT $limit` returns a different subset of the
    /// tied block on each call, so `rssa feed runs` could omit a run that
    /// exists and show one twice across two calls.
    pub async fn recent(&self, source: Option<&UriId>, limit: usize) -> Result<Vec<Run>> {
        // The WHERE is written only when there is one — see `Items::list`.
        // `($src = NONE OR …)` is an OR, and SurrealDB considers indexes only
        // when every conjunct is ANDed, so `rssa feed runs <url>` scanned and
        // sorted the whole `run` table with `run_uri_started` sitting unused.
        let sql = match source {
            Some(_) => {
                "SELECT * FROM run
                 WHERE uri = type::record('uri', $src)
                 ORDER BY started_at DESC, id DESC LIMIT $limit"
            }
            None => {
                "SELECT * FROM run
                 ORDER BY started_at DESC, id DESC LIMIT $limit"
            }
        };

        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("src", source.map(|s| s.0.clone())))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("listing runs", e))?;
        let rows: Vec<RunRow> = res.take(0).map_err(|e| db_err("listing runs", e))?;
        Ok(rows.into_iter().map(Run::from).collect())
    }

    /// Drop run history older than a cutoff, so the table does not grow forever.
    /// Delete runs older than `cutoff`, in bounded batches.
    ///
    /// **Batched, like the item sweep, and for the same reason.** It was one
    /// unbounded `DELETE`: fine on a routine sweep of a few hundred rows, and
    /// one transaction holding millions on the first sweep after run retention
    /// is switched on — or after an upgrade from a build that did not have it.
    /// Five hundred feeds polled hourly for a year is about four and a half
    /// million rows in a single statement, and `retention` only logs the
    /// failure, so the table would then never shrink at all.
    ///
    /// Each batch is one statement and therefore one transaction; a sweep
    /// interrupted halfway has simply deleted fewer rows, which is the
    /// behaviour a sweep is allowed to have.
    pub async fn prune_before(&self, cutoff: chrono::DateTime<chrono::Utc>) -> Result<()> {
        /// Matches the item sweep's batch size.
        const BATCH: usize = 1000;

        loop {
            let mut res = self
                .store
                .db()
                // No ORDER BY: this is a delete loop, not a page — the rows it
                // reads are the rows it deletes. Ordering it would also cost
                // the batching its point, since SurrealDB can only cancel on
                // LIMIT when it has no ordering to satisfy.
                .query("SELECT VALUE id FROM run WHERE started_at < $cutoff LIMIT $limit")
                .bind(("cutoff", Datetime::from(cutoff)))
                .bind(("limit", BATCH as i64))
                .await
                .map_err(|e| db_err("finding runs to prune", e))?;

            let doomed: Vec<RecordId> = res
                .take(0)
                .map_err(|e| db_err("finding runs to prune", e))?;
            if doomed.is_empty() {
                return Ok(());
            }
            let found = doomed.len();

            self.store
                .db()
                .query("DELETE run WHERE id IN $ids")
                .bind(("ids", doomed))
                .await
                .map_err(|e| db_err("pruning runs", e))?
                .check()
                .map_err(|e| db_err("pruning runs", e))?;

            // A short final batch means there was nothing more to match.
            if found < BATCH {
                return Ok(());
            }
        }
    }
}
