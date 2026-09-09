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
        name: "topics_are_just_tags",
        sql: include_str!("../../../migrations/0002_topics_are_just_tags.surql"),
    },
    Migration {
        version: 3,
        name: "source_extract_rules",
        sql: include_str!("../../../migrations/0003_source_extract_rules.surql"),
    },
    Migration {
        version: 4,
        name: "run_started_index",
        sql: include_str!("../../../migrations/0004_run_started_index.surql"),
    },
    Migration {
        version: 5,
        name: "entity_catalog",
        sql: include_str!("../../../migrations/0005_entity_catalog.surql"),
    },
    Migration {
        version: 6,
        name: "objects",
        sql: include_str!("../../../migrations/0006_objects.surql"),
    },
    Migration {
        version: 7,
        name: "domain_language",
        sql: include_str!("../../../migrations/0007_domain_language.surql"),
    },
    Migration {
        version: 8,
        name: "located_in",
        sql: include_str!("../../../migrations/0008_located_in.surql"),
    },
    Migration {
        version: 9,
        name: "websub",
        sql: include_str!("../../../migrations/0009_websub.surql"),
    },
    Migration {
        version: 10,
        name: "objects_not_items",
        sql: include_str!("../../../migrations/0010_objects_not_items.surql"),
    },
    Migration {
        version: 11,
        name: "websub_discovered",
        sql: include_str!("../../../migrations/0011_websub_discovered.surql"),
    },
    Migration {
        version: 12,
        name: "promotion",
        sql: include_str!("../../../migrations/0012_promotion.surql"),
    },
    Migration {
        version: 13,
        name: "rules_are_records",
        sql: include_str!("../../../migrations/0013_rules_are_records.surql"),
    },
    Migration {
        version: 14,
        name: "observations",
        sql: include_str!("../../../migrations/0014_observations.surql"),
    },
    Migration {
        version: 15,
        name: "learned_schedule",
        sql: include_str!("../../../migrations/0015_learned_schedule.surql"),
    },
    Migration {
        version: 16,
        name: "shared_properties_and_cardinality",
        sql: include_str!("../../../migrations/0016_shared_properties_and_cardinality.surql"),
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
            self.db()
                .query(crate::repo::atomic(&format!(
                    "{}\nCREATE _migration SET version = $v, name = $n, applied_at = $t;",
                    m.sql
                )))
                .bind(("v", m.version as i64))
                .bind(("n", m.name.to_string()))
                .bind(("t", Datetime::from(chrono::Utc::now())))
                .await
                .map_err(|e| Error::store(format!("migration {} ({}): {e}", m.version, m.name)))?
                .check()
                .map_err(|e| Error::store(format!("migration {} ({}): {e}", m.version, m.name)))?;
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
