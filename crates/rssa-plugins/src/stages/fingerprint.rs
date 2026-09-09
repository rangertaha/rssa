//! The `fingerprint` stage: a stable content hash per item.
//!
//! The fingerprint is the backbone of the whole pipeline. It is what the unique
//! database index enforces, what `dedupe` compares, and what lets the merge task
//! recognise that the RSS downloader and the HTML downloader are looking at the
//! same story.
//!
//! It must be **stable** (the same story hashes the same on every poll, forever)
//! and **discriminating** (two different stories never collide). Those pull in
//! opposite directions, so the inputs are chosen carefully: the canonical URL
//! when there is one, because that identifies a document; otherwise the feed's
//! own guid; otherwise title and publication date together.

use async_trait::async_trait;
use rssa_core::entity::{Catalog, Column};
use rssa_core::model::Object;
use rssa_core::plugin::*;
use rssa_core::Result;
use serde::Deserialize;

pub const NAME: &str = "fingerprint";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Computes the stable content hash used for dedup and merging",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FingerprintOptions {
    /// Include the source id, so the same article syndicated to two feeds is
    /// stored twice, once per feed.
    ///
    /// Off by default: one story should be one item, whichever feed carried it.
    /// Turn it on if you want per-feed copies.
    pub per_source: bool,
    /// Prefer the feed's own guid over the URL. Some publishers rewrite URLs
    /// but keep guids stable; most do the opposite.
    pub prefer_guid: bool,
    /// Which property carries the publisher's own identifier.
    ///
    /// The one property name the pipeline cannot derive. A guid is not a role
    /// among the bindable columns and is not implied by a kind — it is "what
    /// the publisher calls this item", which only the publisher's format
    /// defines. Config rather than a constant, so a type that names it
    /// differently is a settings change and not a code change.
    pub guid_property: String,
}

impl Default for FingerprintOptions {
    fn default() -> Self {
        Self {
            per_source: false,
            prefer_guid: false,
            guid_property: "guid".into(),
        }
    }
}

pub struct Fingerprint {
    options: FingerprintOptions,
}

impl Fingerprint {
    pub fn new(options: FingerprintOptions) -> Self {
        Self { options }
    }

    /// Compute an object's key.
    ///
    /// This is `object.key`, unique across the table, and the basis of both
    /// deduplication and of merging one story seen by two downloaders. The
    /// rules below are unchanged from when it was called a fingerprint — the
    /// name moved, the reasoning did not.
    pub fn compute(&self, object: &Object, catalog: &Catalog) -> String {
        let mut hasher = blake3::Hasher::new();

        if self.options.per_source {
            hasher.update(object.uri.as_str().as_bytes());
            hasher.update(b"\x1f");
        }

        let identity = self.identity(object, catalog);
        hasher.update(identity.as_bytes());

        hasher.finalize().to_hex().to_string()
    }

    /// The strongest identifier the object offers.
    ///
    /// The properties come from the object's TYPE. `url` is whatever binds
    /// [`Column::Url`] — `url` on an article, `homepage` on a person — and the
    /// title and date likewise. `guid` is named, and is the one property in the
    /// pipeline that has to be: it is the publisher's own identifier, which is
    /// neither a role among the bindable columns nor derivable from a kind. It
    /// is a stage OPTION rather than a constant, so a type that calls it
    /// something else says so in config instead of needing this file changed.
    fn identity(&self, object: &Object, catalog: &Catalog) -> String {
        let kind = &object.kind;
        let address = catalog.role(kind, Column::Url);

        let guid = object
            .text(&self.options.guid_property)
            .filter(|g| !g.trim().is_empty());
        let url = address
            .and_then(|n| object.text(n))
            .filter(|u| !u.trim().is_empty());

        let (primary, secondary) = if self.options.prefer_guid {
            (guid, url)
        } else {
            (url, guid)
        };

        if let Some(value) = primary.or(secondary) {
            // A URL identifies a story globally. A guid does not: RSS only
            // requires it to be unique *within one feed*, and
            // `isPermaLink="false"` says so explicitly — so `<guid>1234</guid>`
            // is a perfectly ordinary thing for two unrelated publishers to
            // emit. Hashing it unscoped made those two stories the same item,
            // and whichever arrived second was silently dropped by `dedupe` as
            // a duplicate and never stored or exported.
            //
            // So a guid that is a bare token — no scheme, not a URI at all —
            // is scoped to its source. That is what the standard says it means.
            //
            // Anything with a scheme is left global, and that distinction
            // matters: an Atom `<id>` arrives in this same field, and RFC 4287
            // requires it to be a universally unique and permanent IRI —
            // usually `tag:` or `urn:uuid:`. Scoping those would split a story
            // carried by a publisher's main feed and their section feed into
            // two items, which is precisely what `per_source = false` exists to
            // prevent.
            if !has_a_scheme(value) {
                return format!("g\x1f{}\x1f{value}", object.uri.as_str());
            }
            return format!("u\x1f{value}");
        }

        // No identifier at all: fall back to the content itself. The date is
        // included because publishers reuse titles ("Morning briefing").
        let date = catalog
            .role(kind, Column::PublishedAt)
            .and_then(|n| object.text(n))
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.date_naive().to_string())
            .unwrap_or_default();
        let title = catalog
            .role(kind, Column::Title)
            .and_then(|n| object.text(n))
            .unwrap_or_default();
        format!("t\x1f{}\x1f{date}", title.trim().to_lowercase())
    }
}

/// Whether an identifier is a URI, and so meant to be globally unique.
///
/// `http://`, `https://`, `tag:`, `urn:uuid:` — anything with a scheme. What is
/// left is a bare token like `1234`, which RSS only requires to be unique
/// within one feed.
///
/// Deliberately shallow, and it must stay that way: refining this judgement
/// changes fingerprints, and a fingerprint that changes is an article stored
/// twice. RFC 3986 says a scheme is a letter followed by letters, digits, `+`,
/// `-` or `.`, then a colon.
fn has_a_scheme(value: &str) -> bool {
    let value = value.trim();
    let Some(colon) = value.find(':') else {
        return false;
    };
    let scheme = &value[..colon];
    !scheme.is_empty()
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

#[async_trait]
impl Stage for Fingerprint {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        for object in &mut batch.objects {
            object.key = self.compute(object, &ctx.catalog);
        }

        // Two entries in one document can be the same story; collapse them here
        // so the batch does not fight the unique index with itself.
        let before = batch.objects.len();
        let mut seen = std::collections::HashSet::new();
        batch
            .objects
            .retain(|object| seen.insert(object.key.clone()));
        batch.stats.merged += (before - batch.objects.len()) as u64;

        Ok(batch)
    }
}

pub struct FingerprintFactory;

impl StageFactory for FingerprintFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Stage>> {
        Ok(std::sync::Arc::new(Fingerprint::new(cfg.get()?)))
    }
}
