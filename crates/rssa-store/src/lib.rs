//! SurrealDB persistence for rssa.
//!
//! Every SurrealDB type is confined to this crate. `rssa-core` — and therefore
//! every plugin — sees only plain Rust types, so a plugin author never links a
//! database and a SurrealDB upgrade touches one crate.
//!
//! The [`Store`] is cloneable and cheap to clone; the engine, the API and the
//! exporters all hold one.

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

/// A handle to the database.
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
    /// Connect and bring the schema up to date.
    ///
    /// `url` accepts the embedded forms (`surrealkv://path`, `rocksdb://path`,
    /// `memory`) and the remote one (`ws://host:port`), so the same code path
    /// serves an embedded daemon and an external cluster.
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

        // After the schema, before anyone reads it. Seeding is a first-run
        // action: it writes only into an empty catalog, so it never fights an
        // operator who has since edited a type.
        if store.catalog().seed_default().await? {
            tracing::info!("seeded the default entity catalog");
        }

        Ok(store)
    }

    /// An in-memory store with the schema applied. For tests.
    pub async fn memory() -> Result<Self> {
        Store::connect("memory", &DatabaseConfig::default()).await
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

    pub fn items(&self) -> repo::Items<'_> {
        repo::Items::new(self)
    }

    pub fn topics(&self) -> repo::Topics<'_> {
        repo::Topics::new(self)
    }

    pub fn runs(&self) -> repo::Runs<'_> {
        repo::Runs::new(self)
    }

    /// The entity catalog: types, relationships and their properties.
    pub fn catalog(&self) -> repo::CatalogRepo<'_> {
        repo::CatalogRepo { store: self }
    }

    pub fn subscriptions(&self) -> repo::Subscriptions<'_> {
        repo::Subscriptions { store: self }
    }
}
