//! Which sources produce objects missing properties their type requires.
//!
//! The most useful statistic for writing better rules is **absence**. "94% of
//! this site's articles have no author" says exactly which rule to write next;
//! "rule 7 fired 4,211 times" does not.
//!
//! And it needs no stored counters at all. The catalog already declares what an
//! `article` requires, and the objects already say what they have — so this is
//! a derivation, not a measurement, and it cannot drift from the data the way a
//! column maintained by a writer would. The same reasoning the topic counts
//! follow.
//!
//! A job rather than a query on a page, because it reads every object.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::Store;
use std::collections::BTreeMap;

pub const NAME: &str = "incomplete-objects";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Job,
    version: env!("CARGO_PKG_VERSION"),
    description: "Counts objects missing properties their type declares, per source",
};

/// How many objects to read at a time.
const PAGE: usize = 500;

pub struct IncompleteObjects {
    store: Store,
}

#[async_trait]
impl Job for IncompleteObjects {
    async fn run(&self, ctx: &JobCtx) -> Result<JobOutcome> {
        let catalog = self.store.types();
        let total = self.store.objects().count().await?;

        // property -> how many objects of that kind lacked it.
        let mut missing: BTreeMap<String, u64> = BTreeMap::new();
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
                let Some(def) = catalog.get_type(&object.kind) else {
                    continue;
                };
                for property in &def.properties {
                    let empty = object
                        .text(&property.name)
                        .map(|v| v.trim().is_empty())
                        .unwrap_or(true);
                    if empty {
                        *missing
                            .entry(format!("{}.{}", object.kind, property.name))
                            .or_default() += 1;
                    }
                }
            }
            after = page.last().and_then(|o| o.id.clone());
            ctx.progress(seen, total, "reading objects");
        }

        // Worst first: the property most often absent is the rule most worth
        // writing.
        let mut ranked: Vec<(String, u64)> = missing.into_iter().collect();
        ranked.sort_by_key(|(_, n)| std::cmp::Reverse(*n));

        let summary = match ranked.first() {
            Some((property, n)) if seen > 0 => format!(
                "{seen} object(s); `{property}` is absent from {n} of them ({}%)",
                n * 100 / seen
            ),
            _ => format!("{seen} object(s), nothing missing"),
        };

        Ok(JobOutcome {
            summary,
            detail: ranked
                .into_iter()
                .take(20)
                .map(|(property, n)| (property, n.into()))
                .collect(),
        })
    }
}

pub struct IncompleteObjectsFactory {
    store: Store,
}

impl IncompleteObjectsFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl JobFactory for IncompleteObjectsFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Job>> {
        Ok(std::sync::Arc::new(IncompleteObjects {
            store: self.store.clone(),
        }))
    }
}
