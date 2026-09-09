//! Schema migrations.
//!
//! Migrations are `.surql` files embedded at compile time and applied in order
//! at startup. Applied versions are recorded in `_migration`, so a restart is a
//! no-op and an upgrade applies only what is new. The statements themselves use
//! `IF NOT EXISTS` throughout, which makes reapplying one harmless if the
//! bookkeeping is ever lost.

use crate::Store;
use rssa_core::{Error, Result};
use surrealdb::types::{Datetime, SurrealValue};

/// One embedded migration.
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Every migration, in application order.
pub static MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../../migrations/0001_init.surql"),
    },
    Migration {
        version: 2,
        name: "job_runs",
        sql: include_str!("../../../migrations/0002_job_runs.surql"),
    },
];

#[derive(Debug, SurrealValue)]
struct AppliedRow {
    version: i64,
}

impl Store {
    /// Apply every migration that has not yet run.
    pub(crate) async fn migrate(&self) -> Result<()> {
        self.db()
            .query(crate::repo::atomic(
                "DEFINE TABLE IF NOT EXISTS _migration SCHEMAFULL;
                 DEFINE FIELD IF NOT EXISTS version    ON _migration TYPE int;
                 DEFINE FIELD IF NOT EXISTS name       ON _migration TYPE string;
                 DEFINE FIELD IF NOT EXISTS applied_at ON _migration TYPE datetime;
                 DEFINE INDEX IF NOT EXISTS migration_version ON _migration FIELDS version UNIQUE;",
            ))
            .await
            .map_err(|e| Error::store(format!("creating the migration table: {e}")))?
            .check()
            .map_err(|e| Error::store(format!("creating the migration table: {e}")))?;

        let applied = self.applied_versions().await?;

        for m in MIGRATIONS {
            if applied.contains(&m.version) {
                continue;
            }
            tracing::info!(version = m.version, name = m.name, "applying migration");

            // Applied and recorded in ONE transaction.
            //
            // They were two queries: the migration committed, and if recording
            // it failed — a write conflict, a SIGTERM in between — the next
            // boot applied it again. Every migration shipped so far is
            // idempotent DDL, so that was a near-miss rather than a live
            // defect; the first one that carries a backfill would have run the
            // backfill twice. A migration and the record that it ran are the
            // definition of a cascade.
            let mut res = self
                .db()
                .query(crate::repo::atomic(&format!(
                    "{}\nCREATE _migration SET version = $v, name = $n, applied_at = $t;",
                    m.sql
                )))
                .bind(("v", m.version as i64))
                .bind(("n", m.name.to_string()))
                .bind(("t", Datetime::from(chrono::Utc::now())))
                .await
                .map_err(|e| Error::store(format!("migration {} ({}): {e}", m.version, m.name)))?;

            // Not `check()`, which for a transaction of a hundred statements
            // reports the wrapper — "the query was not executed due to a failed
            // transaction" — naming neither the statement nor the reason. A
            // migration that fails opaquely is a daemon that will not start and
            // will not say why, which is the worst possible place for this
            // message. Same reasoning as `Links::relate`.
            // The wrapper messages — "not executed due to a failed
            // transaction", one per statement — carry nothing and drown the
            // one line that does. A hundred-statement migration produced two
            // hundred of them around a single real fault.
            let failures: Vec<String> = crate::repo::failures(res.take_errors())
                .into_iter()
                .filter(|m| !m.contains("not executed due to"))
                .collect();
            if !failures.is_empty() {
                return Err(Error::store(format!(
                    "migration {} ({}): {}",
                    m.version,
                    m.name,
                    crate::repo::failure_message(&failures)
                )));
            }
        }

        Ok(())
    }

    async fn applied_versions(&self) -> Result<Vec<u32>> {
        let mut res = self
            .db()
            // Ordered, because the caller compares this against the migration
            // table, which is ordered by definition — and because a version
            // list whose order is whatever the storage engine felt like is a
            // trap for the next person to read it.
            .query("SELECT version FROM _migration ORDER BY version")
            .await
            .map_err(|e| Error::store(format!("reading applied migrations: {e}")))?;
        let rows: Vec<AppliedRow> = res
            .take(0)
            .map_err(|e| Error::store(format!("reading applied migrations: {e}")))?;
        Ok(rows.into_iter().map(|r| r.version as u32).collect())
    }
}
