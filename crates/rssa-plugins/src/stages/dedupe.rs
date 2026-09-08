//! The `dedupe` stage: drop items already stored.
//!
//! The unique index on `item.fingerprint` makes storing a duplicate impossible
//! anyway, but letting it get that far means every later stage — language
//! detection, topic matching, content extraction — pays for work that is thrown
//! away, and every exporter is handed items it has already seen. On a feed
//! polled hourly, almost every item on almost every run is a duplicate, so this
//! stage is what keeps the steady state cheap.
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

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        if batch.objects.is_empty() {
            return Ok(batch);
        }

        let keys: Vec<String> = batch.objects.iter().map(|o| o.key.clone()).collect();

        let existing: HashSet<String> = self
            .store
            .objects()
            .existing_keys(&keys)
            .await?
            .into_iter()
            .collect();

        if existing.is_empty() {
            return Ok(batch);
        }

        let before = batch.objects.len();
        batch
            .objects
            .retain(|object| !existing.contains(&object.key));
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
