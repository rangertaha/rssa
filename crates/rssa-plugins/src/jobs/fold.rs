//! Fold run history into per-URI observations, before retention deletes it.
//!
//! `run` already records what a revisit model needs — status, how many objects
//! were new, when the fetch started — one row per fetch. And retention deletes
//! it, so a model that must learn "this paper publishes at 06:00 on weekdays"
//! finds three weeks of history.
//!
//! This is the fold that keeps it. `retention` calls it before sweeping, and it
//! is also a job so it can be asked for — after a long outage, say, when there
//! is a backlog to work through and nobody wants to wait for the next sweep.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::Store;

pub const NAME: &str = "fold-observations";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Job,
    version: env!("CARGO_PKG_VERSION"),
    description: "Folds run history into per-URI observations before retention deletes it",
};

pub struct FoldObservations {
    store: Store,
}

#[async_trait]
impl Job for FoldObservations {
    async fn run(&self, ctx: &JobCtx) -> Result<JobOutcome> {
        let folded = self
            .store
            .observations()
            .fold(|done, total| ctx.progress(done, total, "folding runs"))
            .await?;

        Ok(JobOutcome {
            summary: format!(
                "folded {} of {} run(s) into {} URI observation(s)",
                folded.counted, folded.runs, folded.uris
            ),
            detail: std::collections::BTreeMap::from([
                ("runs".into(), folded.runs.into()),
                ("counted".into(), folded.counted.into()),
                ("uris".into(), folded.uris.into()),
            ]),
        })
    }
}

pub struct FoldObservationsFactory {
    store: Store,
}

impl FoldObservationsFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl JobFactory for FoldObservationsFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Job>> {
        Ok(std::sync::Arc::new(FoldObservations {
            store: self.store.clone(),
        }))
    }
}
