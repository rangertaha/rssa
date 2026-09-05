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
use rssa_core::model::Item;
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

    /// Compute the fingerprint of an item.
    pub fn compute(&self, item: &Item) -> String {
        let mut hasher = blake3::Hasher::new();

        if self.options.per_source {
            hasher.update(item.source.as_str().as_bytes());
            hasher.update(b"\x1f");
        }

        let identity = self.identity(item);
        hasher.update(identity.as_bytes());

        hasher.finalize().to_hex().to_string()
    }

    /// The strongest identifier the item offers.
    fn identity(&self, item: &Item) -> String {
        let guid = item.guid.as_deref().filter(|g| !g.trim().is_empty());
        let url = (!item.url.trim().is_empty()).then_some(item.url.as_str());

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
            // So a guid that is not itself a URL is scoped to its source. That
            // is what the standard says it means, and it is what `per_source`
            // does for everything else.
            if !looks_like_url(value) {
                return format!("g\x1f{}\x1f{value}", item.source.as_str());
            }
            return format!("u\x1f{value}");
        }

        // No identifier at all: fall back to the content itself. The date is
        // included because publishers reuse titles ("Morning briefing").
        let date = item
            .published_at
            .map(|d| d.date_naive().to_string())
            .unwrap_or_default();
        format!("t\x1f{}\x1f{date}", item.title.trim().to_lowercase())
    }
}

/// Whether an identifier is a URL, and so globally unique on its own.
///
/// Deliberately shallow: a scheme and `://`. Anything cleverer would be a
/// judgement that changes fingerprints when it is refined, and a fingerprint
/// that changes is an article stored twice.
fn looks_like_url(value: &str) -> bool {
    let value = value.trim();
    value.starts_with("http://") || value.starts_with("https://")
}

#[async_trait]
impl Stage for Fingerprint {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        for item in &mut batch.items {
            item.fingerprint = self.compute(item);
        }

        // Two entries in one document can be the same story; collapse them here
        // so the batch does not fight the unique index with itself.
        let before = batch.items.len();
        let mut seen = std::collections::HashSet::new();
        batch
            .items
            .retain(|item| seen.insert(item.fingerprint.clone()));
        batch.stats.merged += (before - batch.items.len()) as u64;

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

#[cfg(test)]
mod tests {
    use super::*;
    use rssa_core::model::{DomainId, SourceId};

    fn item(url: &str, guid: Option<&str>, title: &str) -> Item {
        Item {
            id: None,
            source: SourceId::new("s1"),
            domain: DomainId::new("d1"),
            url: url.to_string(),
            guid: guid.map(str::to_owned),
            fingerprint: String::new(),
            title: title.to_string(),
            summary: None,
            content: None,
            author: None,
            lang: None,
            published_at: None,
            fetched_at: chrono::Utc::now(),
            categories: vec![],
            topics: vec![],
            media: vec![],
            provenance: vec![],
            read: false,
            starred: false,
            extra: Default::default(),
        }
    }

    fn fp() -> Fingerprint {
        Fingerprint::new(FingerprintOptions::default())
    }

    #[test]
    fn two_feeds_that_number_their_entries_do_not_collide() {
        // RSS only requires a guid to be unique WITHIN one feed, and
        // `isPermaLink="false"` says so outright — so `<guid>1234</guid>` is an
        // ordinary thing for two unrelated publishers to emit. Hashing it
        // unscoped made those two stories one item, and whichever arrived
        // second was dropped by `dedupe` as a duplicate: never stored, never
        // exported, counted only as `stats.duplicates`.
        let f = Fingerprint::new(FingerprintOptions {
            prefer_guid: true,
            per_source: false,
        });

        let mut a = item("https://a.example/one", Some("1234"), "One");
        a.source = SourceId::new("feed-a");

        let mut b = item("https://b.example/other", Some("1234"), "Other");
        b.source = SourceId::new("feed-b");

        assert_ne!(
            f.compute(&a),
            f.compute(&b),
            "two publishers numbering their own entries must not share an item"
        );

        // A guid that IS a URL identifies a story globally, so the same story
        // syndicated to two feeds still merges into one item — which is the
        // whole point of `per_source = false`.
        a.guid = Some("https://origin.example/story".into());
        b.guid = Some("https://origin.example/story".into());
        assert_eq!(f.compute(&a), f.compute(&b));
    }

    #[test]
    fn the_same_url_hashes_the_same_every_time() {
        let f = fp();
        let a = f.compute(&item("https://example.com/a", None, "Title"));
        let b = f.compute(&item("https://example.com/a", None, "Title"));
        assert_eq!(a, b);
    }

    #[test]
    fn the_fingerprint_does_not_drift_when_a_headline_is_edited() {
        // Publishers routinely retitle a story after publishing. If that changed
        // the fingerprint, the item would be stored a second time.
        let f = fp();
        let original = f.compute(&item("https://example.com/a", None, "Original headline"));
        let edited = f.compute(&item("https://example.com/a", None, "Edited headline"));
        assert_eq!(original, edited);
    }

    #[test]
    fn different_urls_hash_differently() {
        let f = fp();
        let a = f.compute(&item("https://example.com/a", None, "Title"));
        let b = f.compute(&item("https://example.com/b", None, "Title"));
        assert_ne!(a, b);
    }

    #[test]
    fn two_downloaders_seeing_one_story_agree() {
        // The RSS and HTML downloaders reach the same normalized URL, so their
        // items merge instead of being stored twice.
        let f = fp();
        let from_feed = f.compute(&item("https://example.com/a", Some("guid-1"), "Title"));
        let from_html = f.compute(&item("https://example.com/a", None, "Title"));
        assert_eq!(from_feed, from_html, "URL identity must win over the guid");
    }

    #[test]
    fn prefer_guid_flips_that_precedence() {
        let f = Fingerprint::new(FingerprintOptions {
            prefer_guid: true,
            ..Default::default()
        });
        let with_guid = f.compute(&item("https://example.com/a", Some("guid-1"), "Title"));
        let without = f.compute(&item("https://example.com/a", None, "Title"));
        assert_ne!(with_guid, without);
    }

    #[test]
    fn an_item_with_no_url_or_guid_falls_back_to_title_and_date() {
        let f = fp();
        let mut a = item("", None, "Morning briefing");
        let mut b = item("", None, "Morning briefing");
        a.published_at = Some(chrono::Utc::now());
        b.published_at = a.published_at;
        assert_eq!(f.compute(&a), f.compute(&b));

        // The same recurring title on a different day is a different item.
        b.published_at = Some(a.published_at.unwrap() - chrono::Duration::days(1));
        assert_ne!(f.compute(&a), f.compute(&b));
    }

    #[test]
    fn per_source_keeps_syndicated_copies_apart() {
        let f = Fingerprint::new(FingerprintOptions {
            per_source: true,
            ..Default::default()
        });
        let mut a = item("https://example.com/a", None, "Title");
        let mut b = a.clone();
        b.source = SourceId::new("s2");
        a.fingerprint = f.compute(&a);
        b.fingerprint = f.compute(&b);
        assert_ne!(a.fingerprint, b.fingerprint);

        // With the default, the same story from two feeds is one item.
        let shared = fp();
        assert_eq!(shared.compute(&a), shared.compute(&b));
    }

    #[tokio::test]
    async fn duplicate_entries_within_one_batch_collapse() {
        let f = fp();
        let batch = Batch::new(
            uuid::Uuid::new_v4(),
            SourceId::new("s1"),
            vec![
                item("https://example.com/a", None, "One"),
                item("https://example.com/a", None, "One again"),
                item("https://example.com/b", None, "Two"),
            ],
        );

        let ctx = PipeCtx {
            http: std::sync::Arc::new(crate::http::FakeHttpClient::new()),
            topics: std::sync::Arc::new(Vec::new()),
            cancel: Default::default(),
        };

        let out = f.process(&ctx, batch).await.unwrap();
        assert_eq!(out.items.len(), 2, "the repeated URL collapses to one item");
        assert_eq!(out.stats.merged, 1);
    }
}
