//! The `dedupe` stage: drop what this source has already said.
//!
//! The unique index on `object.key` makes storing a duplicate impossible
//! anyway, but letting it get that far means every later stage — language
//! detection, topic matching, content extraction — pays for work that is thrown
//! away, and every exporter is handed items it has already seen. On a feed
//! polled hourly, almost every item on almost every run is a duplicate, so this
//! stage is what keeps the steady state cheap.
//!
//! # Duplicate is not the same as already stored
//!
//! This is the whole subtlety, and getting it wrong fails in silence.
//!
//! A key that is already stored means one of two very different things:
//!
//! - **The same source saying the same thing again.** A feed lists the same
//!   twenty stories every hour. Drop them.
//! - **A second source contributing to the same object.** An article page
//!   fetched *because* a feed linked to it fingerprints to the same key — both
//!   key on the URL — and it is not a duplicate. It is the other half: the feed
//!   knows the publication date, the guid and the categories; the page knows
//!   the full body, the image and the canonical URL. Dropping it means the page
//!   is fetched, parsed and thrown away on every run, with nothing anywhere
//!   saying so.
//!
//! The URI that stored the object is what separates them, so this asks for the
//! key **and** its URI. Same URI, same story: a duplicate. Different URI: a
//! contribution, which `Objects::upsert` folds in under the merge policy.
//!
//! One query per batch, not one per item.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::Store;
use serde::Deserialize;
use std::collections::HashSet;

pub const NAME: &str = "dedupe";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Drops items whose fingerprint is already stored",
};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct DedupeOptions {}

pub struct Dedupe {
    store: Store,
}

#[async_trait]
impl Stage for Dedupe {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    /// EVERY type, and this is the one stage that can honestly say so.
    ///
    /// It compares `key`, which every object has whatever its type, and asks
    /// the store which of them it already holds. Nothing here reads a property,
    /// so nothing here assumes a property name — which is exactly the test for
    /// whether a stage may leave its scope open.
    fn types(&self) -> &'static [&'static str] {
        &[]
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        if batch.objects.is_empty() {
            return Ok(batch);
        }

        let keys: Vec<String> = batch.objects.iter().map(|o| o.key.clone()).collect();

        // Key AND the URI that stored it. See the module header: without the
        // URI, a page fetched to enrich a feed item is indistinguishable from
        // the feed repeating itself, and is discarded.
        let stored: HashSet<(String, String)> = self
            .store
            .objects()
            .stored_by(&keys)
            .await?
            .into_iter()
            .map(|(key, uri)| (key, uri.as_str().to_string()))
            .collect();

        if stored.is_empty() {
            return Ok(batch);
        }

        let before = batch.objects.len();
        batch.objects.retain(|object| {
            !stored.contains(&(object.key.clone(), object.uri.as_str().to_string()))
        });
        batch.stats.duplicates += (before - batch.objects.len()) as u64;

        Ok(batch)
    }
}

pub struct DedupeFactory {
    store: Store,
}

impl DedupeFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl StageFactory for DedupeFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Stage>> {
        Ok(std::sync::Arc::new(Dedupe {
            store: self.store.clone(),
        }))
    }
}
