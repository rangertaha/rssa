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

#[derive(Debug, Clone, Default, Deserialize)]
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
    pub fn compute(&self, object: &Object) -> String {
        let mut hasher = blake3::Hasher::new();

        if self.options.per_source {
            hasher.update(object.uri.as_str().as_bytes());
            hasher.update(b"\x1f");
        }

        let identity = self.identity(object);
        hasher.update(identity.as_bytes());

        hasher.finalize().to_hex().to_string()
    }

    /// The strongest identifier the object offers.
    fn identity(&self, object: &Object) -> String {
        let guid = object.text("guid").filter(|g| !g.trim().is_empty());
        let url = object.text("url").filter(|u| !u.trim().is_empty());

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
        let date = object
            .text("published_at")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.date_naive().to_string())
            .unwrap_or_default();
        format!("t\x1f{}\x1f{date}", object.title().trim().to_lowercase())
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

    /// Articles. The identity rules — a guid scoped to its feed unless it is a
    /// URI, else the URL, else title and date — are about how news items
    /// identify themselves. Another type identifies itself through its own
    /// declared `identity` properties, which is a different computation and
    /// belongs in a stage of its own rather than in these branches.
    fn types(&self) -> &'static [&'static str] {
        &["article"]
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        for object in &mut batch.objects {
            object.key = self.compute(object);
        }

        // Two entries in one batch CAN share a key — the same story in one
        // feed twice, or one article read by two downloaders on the same URI —
        // and they are left alone.
        //
        // This used to collapse them, keeping the first and dropping the rest,
        // which was safe only while the merge lane folded contributions before
        // the pipeline saw them. It does not any more: both reach the store,
        // and `Objects::upsert` combines them by key — the same code path a
        // contribution arriving a week later takes.
        //
        // Dropping the second here would throw away exactly what the second
        // downloader was run for: the feed carries the date and the guid, the
        // page carries the full body, and "keep the first" keeps whichever
        // happened to be listed first in the config.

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
