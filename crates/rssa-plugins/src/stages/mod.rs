//! Built-in pipeline stages — the Pipelines lane.
//!
//! Stages run in the order named by `[pipeline].stages`. The default order is
//! meaningful:
//!
//! 1. `fields`      — apply the URI's extraction rules to its HTML
//! 2. `normalize`   — canonicalize URLs, clean text, settle dates
//! 3. `fingerprint` — hash the normalized fields
//! 4. `dedupe`      — drop what is already stored
//! 5. `language`    — detect the language of what survives
//!
//! `extract` is available but not in the default chain: it turns one request
//! per feed into one per new item, which is a decision to make deliberately.
//! When enabled it belongs after `dedupe`, so it never fetches an article that
//! is already stored.
//!
//! `fields` must come BEFORE `normalize`: its rules read HTML, and `normalize`
//! is what strips the HTML out — after it, every selector would match nothing,
//! quietly. `fingerprint` must follow `normalize`, or the same story reached by two
//! URLs would hash differently; `dedupe` must follow `fingerprint`, since that
//! is what it compares. `language` comes after `dedupe` so its
//! work is only spent on items that are actually new.

pub mod dedupe;
pub mod extract;
pub mod fields;
pub mod fingerprint;
pub mod language;
pub mod normalize;
pub mod validate;

use rssa_core::plugin::StageFactory;
use rssa_store::Store;
use std::sync::Arc;

/// Every stage shipped with rssa.
///
/// `dedupe` needs the database, so the store is threaded in here rather than
/// discovered globally.
pub fn builtin(store: Store) -> Vec<Arc<dyn StageFactory>> {
    vec![
        Arc::new(fields::FieldsFactory::new(store.clone())),
        Arc::new(normalize::NormalizeFactory),
        Arc::new(fingerprint::FingerprintFactory),
        Arc::new(dedupe::DedupeFactory::new(store)),
        Arc::new(extract::ExtractFactory),
        Arc::new(language::LanguageFactory),
    ]
}
