//! Promoted objects that nothing points at any more.
//!
//! Promotion creates a `person` from a byline and an `authored_by` edge to it.
//! When the article is deleted — by retention, or with its source — the edge
//! goes with it and the person stays: correct, because a person is reached from
//! other sources' articles too and deleting them with one feed would take
//! somebody else's byline with it.
//!
//! What is left is an object with no incoming edges. That is not corruption and
//! nothing is broken by it; it is just a name nothing refers to any more. So
//! this **reports** rather than deletes, and takes `delete` to act — the safe
//! default for a sweep whose whole job is finding things nobody asked it to
//! find.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::Store;

pub const NAME: &str = "orphan-sweep";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Job,
    version: env!("CARGO_PKG_VERSION"),
    description: "Finds promoted objects that nothing points at any more",
};

static PARAMS: &[JobParam] = &[JobParam {
    name: "delete",
    description: "Remove the orphans rather than only counting them",
    required: false,
    pattern: Some("^(true|false)$"),
}];

const PAGE: usize = 500;

pub struct OrphanSweep {
    store: Store,
}

#[async_trait]
impl Job for OrphanSweep {
    async fn run(&self, ctx: &JobCtx) -> Result<JobOutcome> {
        let delete = ctx.args.get("delete").map(String::as_str) == Some("true");
        let total = self.store.objects().count().await?;

        let mut orphans = 0u64;
        let mut removed = 0u64;
        let mut seen = 0u64;
        let mut after = None;

        loop {
            if ctx.cancel.is_cancelled() {
                break;
            }
            let page = self
                .store
                .objects()
                .scan_after(after.as_ref(), PAGE)
                .await?;
            if page.is_empty() {
                break;
            }
            for object in &page {
                seen += 1;
                // Only promoted objects. An article has no incoming edges by
                // design, so sweeping everything would report the entire corpus.
                if !object.provenance.iter().any(|p| p.starts_with("promoted:")) {
                    continue;
                }
                let Some(id) = &object.id else { continue };
                if !self.store.links().into_object(id).await?.is_empty() {
                    continue;
                }
                orphans += 1;
                if delete {
                    self.store.objects().delete(id).await?;
                    removed += 1;
                }
            }
            after = page.last().and_then(|o| o.id.clone());
            ctx.progress(seen, total, "checking for orphans");
        }

        Ok(JobOutcome {
            summary: if delete {
                format!("{removed} orphan(s) removed of {orphans} found")
            } else {
                format!("{orphans} orphan(s) found; pass delete=true to remove them")
            },
            detail: std::collections::BTreeMap::from([
                ("scanned".into(), seen.into()),
                ("orphans".into(), orphans.into()),
                ("removed".into(), removed.into()),
            ]),
        })
    }
}

pub struct OrphanSweepFactory {
    store: Store,
}

impl OrphanSweepFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl JobFactory for OrphanSweepFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn params(&self) -> &'static [JobParam] {
        PARAMS
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Job>> {
        Ok(std::sync::Arc::new(OrphanSweep {
            store: self.store.clone(),
        }))
    }
}
