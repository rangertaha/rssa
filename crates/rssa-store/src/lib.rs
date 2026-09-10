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
    /// The entity catalog, cached.
    ///
    /// Every object write needs it — to check the properties, and to know which
    /// of them bind to indexed columns — and the extraction path writes
    /// thousands of objects a minute. Reading three tables per object would put
    /// the catalog on the hot path for no reason: it is tens of rows and changes
    /// only when someone declares a type.
    ///
    /// Behind an `RwLock` rather than loaded once, because a type CAN be
    /// declared at runtime. [`Store::write_catalog`] is the one way to change
    /// it — validate, write, reload, in that order — and readers take the
    /// lock for as long as it takes to clone an `Arc`.
    catalog: std::sync::Arc<std::sync::RwLock<std::sync::Arc<rssa_core::entity::Catalog>>>,
    /// The classifier's live models, snapshotted the way the catalog is:
    /// read on every value the exporter stores, replaced when training
    /// promotes a fit.
    models: std::sync::Arc<std::sync::RwLock<std::sync::Arc<rssa_core::classify::Models>>>,
    /// What turns text into a vector. The built-in hasher unless the daemon
    /// installed a model-backed one — see [`Store::with_embedder`].
    embedder: std::sync::Arc<dyn rssa_core::vector::Embedder>,
    classifier: rssa_core::config::ClassifierConfig,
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

        let store = Store {
            db,
            catalog: Default::default(),
            models: Default::default(),
            embedder: std::sync::Arc::new(rssa_core::vector::HashEmbedder),
            classifier: Default::default(),
        };
        store.migrate().await?;

        // Rules moved out of `uri.extract_rules` and into the `rule` table.
        // Deliberately here rather than inside migration 13: a migration and
        // its version record commit together, so a crash halfway through a
        // backfill in one would leave the version recorded and the move
        // half-done. This is idempotent and resumable instead.
        store.rules().backfill().await?;

        // After the schema, before anyone reads it. Seeding is a first-run
        // action: it writes only into an empty catalog, so it never fights an
        // operator who has since edited a type.
        if store.catalog().seed_default().await? {
            tracing::info!("seeded the default entity catalog");
        }
        store.reload_catalog().await?;
        store.reload_models().await?;

        Ok(store)
    }

    /// An in-memory store with the schema applied. For tests.
    pub async fn memory() -> Result<Self> {
        Store::connect("memory", &DatabaseConfig::default()).await
    }

    /// Use this embedder for every vector written from now on.
    ///
    /// Vectors already stored in another space stay where they are and stop
    /// being candidates until `Classifiers::reindex` re-embeds them; the
    /// nearest-neighbour queries filter on the space, so nothing ever
    /// compares a hash vector with a model's.
    pub fn with_embedder(
        mut self,
        embedder: std::sync::Arc<dyn rssa_core::vector::Embedder>,
    ) -> Self {
        self.embedder = embedder;
        self
    }

    pub fn with_classifier(mut self, config: rssa_core::config::ClassifierConfig) -> Self {
        self.classifier = config;
        self
    }

    pub fn embedder(&self) -> &dyn rssa_core::vector::Embedder {
        self.embedder.as_ref()
    }

    pub fn classifier_config(&self) -> &rssa_core::config::ClassifierConfig {
        &self.classifier
    }

    /// One text's vector, or `None` when the embedder failed — logged, and
    /// the caller stores no vector rather than a wrong one.
    pub(crate) async fn embed_one(&self, text: &str) -> Option<Vec<f32>> {
        if text.trim().is_empty() {
            return None;
        }
        match self.embedder.embed(&[text.to_string()]).await {
            // A zero vector has no direction, and cosine distance to it is
            // NaN — which the index will happily rank. A text of nothing but
            // punctuation or emoji hashes to zero; it gets no vector.
            Ok(mut v) if !v.is_empty() => Some(rssa_core::vector::fit(v.swap_remove(0)))
                .filter(|v| v.iter().any(|x| *x != 0.0)),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!("embedding failed, storing no vector: {e}");
                None
            }
        }
    }

    /// The live classifier models.
    pub fn models(&self) -> std::sync::Arc<rssa_core::classify::Models> {
        self.models
            .read()
            .map(|m| m.clone())
            // Untrained models decide nothing, which is the safe direction.
            .unwrap_or_default()
    }

    pub async fn reload_models(&self) -> Result<()> {
        let fresh = self.classifiers().load().await?;
        if let Ok(mut slot) = self.models.write() {
            *slot = std::sync::Arc::new(fresh);
        }
        Ok(())
    }

    /// The review queue and the training set: what each value an item
    /// carried was taken to mean.
    pub fn mappings(&self) -> repo::Mappings<'_> {
        repo::Mappings { store: self }
    }

    /// The fitted models, and training and reindexing.
    pub fn classifiers(&self) -> repo::Classifiers<'_> {
        repo::Classifiers { store: self }
    }

    /// The query plan for a statement, as `EXPLAIN` reports it.
    ///
    /// The only reason this is public: several of this crate's queries are
    /// written the way they are *so that an index can serve them* — every
    /// conjunct ANDed, no `($p = NONE OR …)` guards — and nothing about a
    /// correct-looking result says whether that worked. A statement that fell
    /// back to a full table scan returns exactly the same rows, and only gets
    /// slower as the table grows. This is how a test can tell.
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

    pub fn topics(&self) -> repo::Topics<'_> {
        repo::Topics::new(self)
    }

    pub fn runs(&self) -> repo::Runs<'_> {
        repo::Runs::new(self)
    }

    /// What crawls collected, as the feeds said it.
    pub fn events(&self) -> repo::Events<'_> {
        repo::Events { store: self }
    }

    /// The cached catalog, for validating an object without touching the
    /// database.
    pub fn types(&self) -> std::sync::Arc<rssa_core::entity::Catalog> {
        self.catalog
            .read()
            .map(|c| c.clone())
            // A poisoned lock means a writer panicked mid-update. An empty
            // catalog refuses every object, which is the safe direction: better
            // to reject writes loudly than to accept them unvalidated.
            .unwrap_or_default()
    }

    /// Re-read the catalog after a type has been written.
    /// Replace the catalog: validate it, write it, and refresh the snapshot
    /// every later write is checked against.
    ///
    /// The one door. These were three calls each writer had to remember, and
    /// one forgot the third: an import wrote the stream's catalog to the
    /// database and the links that followed it in the same stream were
    /// refused against the snapshot from startup, as was every object of a
    /// new type until the daemon was restarted. A catalog nobody validated
    /// was likewise writable, which is how a pattern that did not compile was
    /// persisted. `CatalogRepo::write` is crate-private for that reason.
    pub async fn write_catalog(&self, catalog: &rssa_core::entity::Catalog) -> Result<()> {
        catalog
            .validate()
            .map_err(|e| Error::Invalid(format!("the catalog is not usable: {e}")))?;
        self.catalog().write(catalog).await?;
        self.reload_catalog().await
    }

    pub async fn reload_catalog(&self) -> Result<()> {
        let fresh = self.catalog().load().await?;
        if let Ok(mut slot) = self.catalog.write() {
            *slot = std::sync::Arc::new(fresh);
        }
        Ok(())
    }

    /// The entity catalog: types, relationships and their properties.
    pub fn catalog(&self) -> repo::CatalogRepo<'_> {
        repo::CatalogRepo { store: self }
    }

    /// The things a crawl extracted.
    pub fn objects(&self) -> repo::Objects<'_> {
        repo::Objects { store: self }
    }

    /// Deterministic promotion — the properties that are really other objects.
    ///
    /// See `repo::promote` for why this is called from the store exporter
    /// rather than from a pipeline stage.
    pub fn promotions(&self) -> repo::Promotions<'_> {
        repo::Promotions { store: self }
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

    pub fn links(&self) -> repo::Links<'_> {
        repo::Links { store: self }
    }

    pub fn subscriptions(&self) -> repo::Subscriptions<'_> {
        repo::Subscriptions { store: self }
    }
}
