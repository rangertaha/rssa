//! Built-in pipeline stages — the Pipelines lane.
//!
//! Stages run in the order named by `[pipeline].stages`. The default order is
//! meaningful:
//!
//! 1. `fields`      — apply the URI's extraction rules to its HTML
//! 2. `normalize`   — canonicalize URLs, clean text, settle dates
//! 3. `language`    — detect the language of what survives
//!
//! `extract` is available but not in the default chain: it turns one request
//! per feed into one per new item, which is a decision to make deliberately.
//!
//! There is no `fingerprint` or `dedupe` stage. An item is keyed and checked
//! against the store BEFORE it becomes an object — see `rssa_plugins::item::key`
//! — so every stage here only ever sees what is new.
//!
//! `fields` must come BEFORE `normalize`: its rules read HTML, and `normalize`
//! is what strips the HTML out — after it, every selector would match nothing,
//! quietly.

pub mod extract;
pub mod fields;
pub mod language;
pub mod normalize;
pub mod validate;

use rssa_core::plugin::StageFactory;
use rssa_store::Store;
use std::sync::Arc;

/// Every stage shipped with rssa.
///
/// `fields` reads rules from the database, so the store is threaded in here
/// rather than discovered globally.
pub fn builtin(store: Store) -> Vec<Arc<dyn StageFactory>> {
    vec![
        Arc::new(fields::FieldsFactory::new(store)),
        Arc::new(normalize::NormalizeFactory),
        Arc::new(extract::ExtractFactory),
        Arc::new(language::LanguageFactory),
    ]
}
