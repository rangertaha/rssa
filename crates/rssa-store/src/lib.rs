//! The store: an embedded SurrealDB behind one `Store` handle.
//!
//! Every table has a repository (`repo`), and every write goes through one.
//! The schema is `migrations/`, applied at startup; `schemafull_fields_are_
//! defined.rs` checks every row struct here against it, because a SCHEMAFULL
//! table discards a field it was never told about without a word.

mod dto;
mod migrate;
pub mod portable;
pub mod repo;

pub use migrate::MIGRATIONS;

use rssa_core::config::DatabaseConfig;
use rssa_core::{Error, Result};
use surrealdb::engine::any::{self, Any};
use surrealdb::opt::auth::Root;
use surrealdb::Surreal;

#[derive(Clone)]
pub struct Store {
    db: Surreal<Any>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Store")
    }
}

impl Store {
    pub async fn connect(url: &str, cfg: &DatabaseConfig) -> Result<Self> {
        let db = any::connect(url)
            .await
            .map_err(|e| Error::store(format!("connecting to {url}: {e}")))?;

        if let (Some(user), Some(pass)) = (&cfg.username, &cfg.password) {
            db.signin(Root {
                username: user.clone(),
                password: pass.clone(),
            })
            .await
            .map_err(|e| Error::store(format!("signing in to {url}: {e}")))?;
        }

        db.use_ns(&cfg.namespace)
            .use_db(&cfg.database)
            .await
            .map_err(|e| {
                Error::store(format!("selecting {}/{}: {e}", cfg.namespace, cfg.database))
            })?;

        let store = Store { db };
        store.migrate().await?;

        // Rules moved out of `uri.extract_rules` and into the `rule` table.
        // Idempotent and resumable, which is why it is here and not a
        // migration: a crash halfway through would leave a migration recorded
        // and the move half-done.
        store.rules().backfill().await?;

        Ok(store)
    }

    pub async fn memory() -> Result<Self> {
        Store::connect("memory", &DatabaseConfig::default()).await
    }

    /// The query plan for a statement, as `EXPLAIN` reports it.
    ///
    /// Public so a test can tell whether a query is served by an index: a
    /// statement that fell back to a full table scan returns exactly the same
    /// rows, and only gets slower as the table grows.
    pub async fn explain(&self, statement: &str) -> Result<String> {
        let mut res = self
            .db
            .query(format!("SELECT * FROM ONLY (EXPLAIN {statement})"))
            .await
            .map_err(|e| Error::store(format!("explaining a query: {e}")))?;
        let plans: Vec<String> = res
            .take(0)
            .map_err(|e| Error::store(format!("explaining a query: {e}")))?;
        Ok(plans.join("\n"))
    }

    pub(crate) fn db(&self) -> &Surreal<Any> {
        &self.db
    }

    pub fn domains(&self) -> repo::Domains<'_> {
        repo::Domains::new(self)
    }

    pub fn uris(&self) -> repo::Uris<'_> {
        repo::Uris::new(self)
    }

    pub fn runs(&self) -> repo::Runs<'_> {
        repo::Runs::new(self)
    }

    /// What crawls collected, as the feeds said it.
    pub fn events(&self) -> repo::Events<'_> {
        repo::Events { store: self }
    }

    /// Extraction rules, as records: `DOMAIN -> URI -> RULES`.
    pub fn rules(&self) -> repo::Rules<'_> {
        repo::Rules { store: self }
    }

    /// What each URI has actually done — the training set for a revisit model.
    pub fn observations(&self) -> repo::Observations<'_> {
        repo::Observations { store: self }
    }

    /// What jobs have been asked for and what they did.
    pub fn job_runs(&self) -> repo::JobRuns<'_> {
        repo::JobRuns { store: self }
    }

    pub fn subscriptions(&self) -> repo::Subscriptions<'_> {
        repo::Subscriptions { store: self }
    }
}
