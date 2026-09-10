//! Built-in pipeline stages — the Pipelines lane.
//!
//! Stages run in the order named by `[pipeline].stages`. The default chain is
//! `normalize` then `language`: canonicalize URLs and settle dates, then detect
//! the language of what survives.
//!
//! `extract` and `fields` are available but not in the default chain:
//! `extract` turns one request per feed into one per new event, which is a
//! decision to make deliberately, and `fields` reads the page `extract`
//! fetched.
//!
//! There is no `fingerprint` or `dedupe` stage. An event's URL is its
//! identity, and the assembly asks the store which URLs it already holds
//! BEFORE anything reaches a stage — so every stage here only ever sees what
//! is new.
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
        Arc::new(fields::FieldsFactory::new(store.clone())),
        Arc::new(normalize::NormalizeFactory),
        Arc::new(extract::ExtractFactory),
        Arc::new(language::LanguageFactory),
        Arc::new(validate::ValidateFactory::new(store)),
    ]
}
