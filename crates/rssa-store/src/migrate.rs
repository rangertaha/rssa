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
pub static MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "init",
    sql: include_str!("../../../migrations/0001_init.surql"),
}];

#[derive(Debug, SurrealValue)]
struct AppliedRow {
    version: i64,
}

impl Store {
    /// Apply every migration that has not yet run.
    pub(crate) async fn migrate(&self) -> Result<()> {
        self.db()
            .query(
                "DEFINE TABLE IF NOT EXISTS _migration SCHEMAFULL;
                 DEFINE FIELD IF NOT EXISTS version    ON _migration TYPE int;
                 DEFINE FIELD IF NOT EXISTS name       ON _migration TYPE string;
                 DEFINE FIELD IF NOT EXISTS applied_at ON _migration TYPE datetime;
                 DEFINE INDEX IF NOT EXISTS migration_version ON _migration FIELDS version UNIQUE;",
            )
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

            self.db()
                .query(m.sql)
                .await
                .map_err(|e| Error::store(format!("migration {} ({}): {e}", m.version, m.name)))?
                .check()
                .map_err(|e| Error::store(format!("migration {} ({}): {e}", m.version, m.name)))?;

            self.db()
                .query("CREATE _migration SET version = $v, name = $n, applied_at = $t")
                .bind(("v", m.version as i64))
                .bind(("n", m.name.to_string()))
                .bind(("t", Datetime::from(chrono::Utc::now())))
                .await
                .map_err(|e| Error::store(format!("recording migration {}: {e}", m.version)))?
                .check()
                .map_err(|e| Error::store(format!("recording migration {}: {e}", m.version)))?;
        }

        Ok(())
    }

    async fn applied_versions(&self) -> Result<Vec<u32>> {
        let mut res = self
            .db()
            .query("SELECT version FROM _migration")
            .await
            .map_err(|e| Error::store(format!("reading applied migrations: {e}")))?;
        let rows: Vec<AppliedRow> = res
            .take(0)
            .map_err(|e| Error::store(format!("reading applied migrations: {e}")))?;
        Ok(rows.into_iter().map(|r| r.version as u32).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_apply_and_are_idempotent() {
        let store = Store::memory().await.unwrap();
        // A second run must not re-apply or fail.
        store.migrate().await.unwrap();

        let applied = store.applied_versions().await.unwrap();
        assert_eq!(applied, vec![1]);
    }

    #[test]
    fn migration_versions_are_unique_and_ordered() {
        let versions: Vec<u32> = MIGRATIONS.iter().map(|m| m.version).collect();
        let mut sorted = versions.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            versions, sorted,
            "migrations must be uniquely numbered and in order"
        );
    }
}
