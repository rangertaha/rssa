//! Run history — one record per fetch, for the TUI's activity view.

use crate::dto::{run_status_str, table, trigger_str, RunRow};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::{Run, RunStatus, SourceId, Trigger};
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
    pub async fn start(&self, source: &SourceId, trigger: Trigger) -> Result<String> {
        let mut res = self
            .store
            .db()
            .query(
                "CREATE run SET source = type::record($tb, $id), trigger = $trigger,
                 started_at = $now, finished_at = NONE, status = 'running',
                 items_found = 0, items_new = 0, error = NONE",
            )
            .bind(("tb", table::SOURCE))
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
        items_found: u64,
        items_new: u64,
        error: Option<String>,
    ) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     status: $status, finished_at: $now,
                     items_found: $found, items_new: $new, error: $error
                 }",
            )
            .bind(("tb", table::RUN))
            .bind(("id", run_id.to_string()))
            .bind(("status", run_status_str(status)))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .bind(("found", items_found as i64))
            .bind(("new", items_new as i64))
            .bind(("error", error))
            .await
            .map_err(|e| db_err("closing a run record", e))?
            .check()
            .map_err(|e| db_err("closing a run record", e))?;
        Ok(())
    }

    /// Recent runs, newest first. Optionally for one source.
    ///
    /// The `id` tiebreak makes the order total: several runs of one source can
    /// start in the same millisecond — a scan fires a fetch per discovered
    /// feed — and without it `LIMIT $limit` returns a different subset of the
    /// tied block on each call, so `rssa feed runs` could omit a run that
    /// exists and show one twice across two calls.
    pub async fn recent(&self, source: Option<&SourceId>, limit: usize) -> Result<Vec<Run>> {
        // The WHERE is written only when there is one — see `Items::list`.
        // `($src = NONE OR …)` is an OR, and SurrealDB considers indexes only
        // when every conjunct is ANDed, so `rssa feed runs <url>` scanned and
        // sorted the whole `run` table with `run_source_started` sitting unused.
        let sql = match source {
            Some(_) => {
                "SELECT * FROM run
                 WHERE source = type::record('source', $src)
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
