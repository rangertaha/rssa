//! Work that runs outside the crawl, on its own budget.
//!
//! See [`rssa_core::plugin::Job`] for why these are a plugin kind rather than a
//! sixth lane. The short version: the engine is built for time-to-first-item
//! and a job is the opposite of that in every respect, so the boundary that
//! makes both safe is that the engine never waits on one.
//!
//! # What is here
//!
//! | Job | What it does |
//! |---|---|
//! | `fold-observations` | Folds `run` history into per-URI observations before retention deletes it — the training set for a predictive scheduler. |
//! | `incomplete-objects` | Counts objects missing a property their type requires, per source. Which sites' rules have rotted. |
//! | `analyse-corpus` | Reads a cached crawl and proposes the URI patterns and rules for it. |
//! | `deep-crawl` | Walks a site deeply and caches the pages to disk, with no pipeline — the corpus you write rules against. |
//! | `optimise-schedule` | Learns the best time to crawl each URI and writes it back. A job predicts; the scheduler obeys. |
//! | `orphan-sweep` | Finds promoted objects nothing points at any more. |
//!
//! # What a job may do that a stage may not
//!
//! Take an hour. Call a model. Sweep the whole graph. The rule a *stage* obeys
//! — only work whose worst-case latency you can state — exists because a stage
//! runs between fetching a feed and storing its items. Nothing waits here.

mod analyse;
mod deepcrawl;
mod fold;
mod incomplete;
mod optimise;
mod orphans;

pub use analyse::{template, AnalyseCorpusFactory, Candidate};
pub use deepcrawl::DeepCrawlFactory;
pub use fold::FoldObservationsFactory;
pub use incomplete::IncompleteObjectsFactory;
pub use optimise::{decide, Decision, OptimiseScheduleFactory};
pub use orphans::OrphanSweepFactory;

use rssa_core::plugin::JobFactory;
use std::sync::Arc;

/// Every job that ships.
pub fn builtin(store: rssa_store::Store) -> Vec<Arc<dyn JobFactory>> {
    vec![
        Arc::new(FoldObservationsFactory::new(store.clone())),
        Arc::new(AnalyseCorpusFactory),
        Arc::new(DeepCrawlFactory),
        Arc::new(IncompleteObjectsFactory::new(store.clone())),
        Arc::new(OptimiseScheduleFactory::new(store.clone())),
        Arc::new(OrphanSweepFactory::new(store)),
    ]
}
