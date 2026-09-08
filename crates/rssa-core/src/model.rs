//! The domain types that flow between lanes.
//!
//! These deliberately do **not** depend on SurrealDB. `rssa-store` maps them to
//! and from records, so a plugin author never links a database.
//!
//! The shape follows the diagram: a [`Domain`] owns a tree of [`Source`]s
//! (the `DOMAIN -> URI -> URI` chain, via [`Source::parent`]), each source is
//! fetched by one or more downloaders, and each fetch yields [`RawItem`]s that
//! the pipeline turns into [`Item`]s.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use url::Url;

macro_rules! id_type {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(s: impl Into<String>) -> Self { Self(s.into()) }
            pub fn as_str(&self) -> &str { &self.0 }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name { fn from(s: String) -> Self { Self(s) } }
        impl From<&str> for $name { fn from(s: &str) -> Self { Self(s.to_string()) } }
    };
}

id_type!(/// Identifier of a [`Domain`] record.
    DomainId);
id_type!(/// Identifier of a [`Source`] record.
    SourceId);
id_type!(/// Identifier of an [`Item`] record.
    ItemId);
id_type!(/// Identifier of a [`Topic`] record.
    TopicId);

/// A site items are collected from — the root of a `DOMAIN -> URI` tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Domain {
    pub id: DomainId,
    /// Bare host, e.g. `news.ycombinator.com`.
    pub host: String,
    pub title: Option<String>,
    pub enabled: bool,
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
}

/// Health of a source, as shown in the TUI's `ST` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceStatus {
    /// Never fetched.
    New,
    /// Last run succeeded.
    Ok,
    /// Last run failed; still being retried.
    Error,
    /// Failing repeatedly; the scheduler is holding off until `backoff_until`.
    Backoff,
    /// Disabled by the user; the scheduler skips it entirely.
    Disabled,
}

impl SourceStatus {
    /// Whether this source is failing.
    ///
    /// "Unhealthy" means `Error` or `Backoff` — not `Disabled`, which is a
    /// choice the user made and not a fault, and not `New`, which has not been
    /// tried yet. Both exclusions are easy to get wrong from memory, and the
    /// definition was written out at five call sites — the engine's health
    /// count, the CLI summary, the TUI header, the desktop window and a test —
    /// before it lived here. Count failing sources through this method rather
    /// than matching the variants again, so the four displays cannot disagree
    /// about how many feeds are broken.
    pub fn is_unhealthy(self) -> bool {
        matches!(self, Self::Error | Self::Backoff)
    }
}

/// A URI that is fetched on a schedule — the `URI` nodes in the diagram.
///
/// A source names *several* downloaders. The engine runs each of them against
/// this URL and merges their item sets, which is the `RSS`/`HTML` fan-out and
/// `MERGE` node from the architecture sketch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub id: SourceId,
    pub domain: DomainId,
    /// The URI that was discovered under this one, forming the `URI -> URI` chain.
    pub parent: Option<SourceId>,
    pub url: Url,
    pub title: Option<String>,
    /// Names of registered downloader plugins to run, e.g. `["feed", "html"]`.
    pub downloaders: Vec<String>,
    /// Cron expressions or `@` macros. Repeatable `-s` on the CLI lands here.
    pub schedules: Vec<String>,
    /// Per-source plugin options, keyed by plugin name.
    #[serde(default)]
    pub config: BTreeMap<String, toml::Value>,
    /// How to pull fields out of this source's documents, when the feed's own
    /// values need it. Empty for the overwhelming majority of feeds.
    #[serde(default)]
    pub extract_rules: Vec<ExtractRule>,
    pub enabled: bool,
    /// The column as stored. **Read [`Source::status`] instead**, unless you are
    /// the code that writes this row.
    ///
    /// The name is deliberately awkward. Runnability has always depended on two
    /// fields, `enabled` and this one, and every renderer that read only this
    /// one was wrong: a disabled feed kept whatever it had — `ok`, or `error`
    /// from before it was switched off — and was displayed and counted as
    /// though it were still being fetched. Three renderers were fixed by
    /// hand and a fourth, the `/stats` failure counters, was found still
    /// reading the raw column a day later.
    ///
    /// So the field is renamed rather than merely documented: every reader is
    /// now a compile error until it goes through the accessor, which is the
    /// only way this codebase has of enumerating the population a fix has to
    /// cover.
    #[serde(rename = "status")]
    pub stored_status: SourceStatus,
    /// HTTP validators, so an unchanged feed costs one 304.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_run: Option<DateTime<Utc>>,
    pub next_run: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub failure_count: u32,
    pub backoff_until: Option<DateTime<Utc>>,
    pub item_count: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The status to SHOW for a source, which is not always the one stored.
///
/// Runnability has always depended on two fields — `enabled` and `status` — and
/// only one of them was ever displayed. Nothing writes `SourceStatus::Disabled`
/// (the store's `update` sets `enabled` and leaves `status` alone), so
/// `rssa feed update --disable` left the row reading `ok` and both the CLI and
/// the TUI reported the feed healthy and green while it would never be fetched
/// again. The whole-domain switch disables children through the same call, so
/// turning off a site did the same thing to every feed under it.
///
/// Every place that renders a source's state goes through this, and so does
/// [`Source::is_runnable`], so the answer shown and the answer acted on cannot
/// drift apart. That the `Disabled` variant existed with a label, a colour and
/// no writer is what the three "declared and never consumed" guards are about.
pub fn display_status(enabled: bool, status: SourceStatus) -> SourceStatus {
    if enabled {
        status
    } else {
        SourceStatus::Disabled
    }
}

impl Source {
    /// What this source's state actually is, and what every reader wants.
    ///
    /// `enabled` and [`stored_status`](Self::stored_status) together; see that
    /// field for why reading it directly is a mistake with a history.
    pub fn status(&self) -> SourceStatus {
        display_status(self.enabled, self.stored_status)
    }

    /// Whether the scheduler should consider this source right now.
    pub fn is_runnable(&self, now: DateTime<Utc>) -> bool {
        self.status() != SourceStatus::Disabled
            && self.backoff_until.is_none_or(|until| now >= until)
    }
}

/// How to pull one field out of a document.
///
/// Feeds are inconsistent about what they put in a field. A `<description>` is
/// often a slab of HTML with the real summary somewhere inside it, next to a
/// share widget and a tracking pixel; a `<title>` sometimes carries the site
/// name, the section and the headline joined by pipes. A rule says where the
/// value actually is.
///
/// Rules **nest**. A rule with children does not assign anything itself: it
/// narrows the document, and its children run against what it matched. That is
/// what makes a page with the data spread around it tractable — select the
/// article, then pull the headline, the byline and the date out of that, rather
/// than writing three selectors that each have to be right about the whole
/// page.
///
/// ```toml
/// [[extract_rules]]                 # narrow to the article
/// type = "css"
/// value = "article.post"
///
///   [[extract_rules.rules]]         # and inside it:
///   field = "title"
///   type = "css"
///   value = "h1"
///
///   [[extract_rules.rules]]
///   field = "author"
///   type = "regex"
///   value = "by ([^<]+)"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ExtractRule {
    /// Which field to assign the match to. Absent on a rule that only narrows —
    /// that is, one with children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<ItemField>,
    /// How `value` is interpreted.
    #[serde(rename = "type")]
    pub kind: RuleKind,
    /// The selector, the XPath expression, or the pattern.
    pub value: String,
    /// Rules applied to what this one matched, rather than to the whole
    /// document.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<ExtractRule>,
}

/// The item fields a rule may assign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ItemField {
    Title,
    Summary,
    Content,
    Author,
    Url,
    Lang,
}

impl ItemField {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemField::Title => "title",
            ItemField::Summary => "summary",
            ItemField::Content => "content",
            ItemField::Author => "author",
            ItemField::Url => "url",
            ItemField::Lang => "lang",
        }
    }
}

/// How a rule's `value` is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    /// A CSS selector, as the `html` downloader uses.
    Css,
    /// An XPath expression, evaluated against the HTML parsed as a document.
    #[serde(rename = "xpath")]
    XPath,
    /// A regular expression. The first capturing group is the value, or the
    /// whole match when the pattern has no groups.
    Regex,
}

impl RuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleKind::Css => "css",
            RuleKind::XPath => "xpath",
            RuleKind::Regex => "regex",
        }
    }
}

/// A URL rssa can actually fetch.
///
/// http or https, with a host. Everything else — `ftp:`, `mailto:`, `data:`,
/// a relative path that parsed by accident — is not something the scheduler can
/// poll, and a source created from one fails on every run for ever, driving
/// itself up the backoff curve for a fault it can never recover from.
///
/// **[`FetchableUrl::of`] is the only way to make one, and
/// `Sources::create` takes nothing else.** That is the point: the check was
/// re-implemented at each entry point instead, and the copies drifted —
/// `POST /api/v1/feeds` had one, the domain-scan handler had another that also
/// accepted a bare host, the `normalize` stage a third, and the path that
/// creates sources from *remote markup* had none at all. A publisher's page
/// advertising `<link rel="alternate" href="ftp://...">` created a feed rssa
/// could never fetch. This is the same move that retired the domain-key
/// disagreement: one producer, and the compiler enumerates the callers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FetchableUrl(Url);

impl FetchableUrl {
    /// Accept a URL rssa can poll, or say why not.
    pub fn of(url: &Url) -> crate::Result<FetchableUrl> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(crate::Error::Invalid(format!(
                "rssa can only fetch http(s) URLs, not `{}`",
                url.scheme()
            )));
        }
        if url.host_str().is_none() {
            return Err(crate::Error::Invalid(format!("`{url}` has no host")));
        }
        Ok(FetchableUrl(url.clone()))
    }

    /// Parse and accept in one step.
    pub fn parse(input: &str) -> crate::Result<FetchableUrl> {
        let url = Url::parse(input.trim())
            .map_err(|e| crate::Error::Invalid(format!("`{input}` is not a URL: {e}")))?;
        Self::of(&url)
    }

    pub fn as_url(&self) -> &Url {
        &self.0
    }

    pub fn into_url(self) -> Url {
        self.0
    }
}

impl std::fmt::Display for FetchableUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

/// A tag applied to items by hand.
///
/// Nothing derives a topic. It is a label a person puts on an item and takes
/// off again — `rssa item tag <id> <topic>`. There was a rule engine here once,
/// matching substrings and regexes against an item's fields to tag it
/// automatically; it is gone, and a topic is now exactly what its name says.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topic {
    pub id: TopicId,
    pub name: String,
    /// The name, lowercased and hyphenated. Stable across a rename of the
    /// display name only in the sense that the id is — the slug follows the
    /// name, and both address the topic.
    pub slug: String,
    /// What the topic is for, in the tagger's own words.
    ///
    /// Optional, because a tag called `rust` explains itself and one called
    /// `wip` does not.
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// What a downloader produces, before the pipeline has touched it.
///
/// Everything is optional because feeds lie, are truncated, or omit fields; it
/// is the `normalize` stage's job to turn this into a well-formed [`Item`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawItem {
    pub url: Option<String>,
    /// The feed's own identifier, when it supplies one.
    pub guid: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub author: Option<String>,
    pub published: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
    pub categories: Vec<String>,
    pub media: Vec<Media>,
    /// Anything the downloader wants to keep that has no typed home.
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// An enclosure, image or other attachment on an item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Media {
    pub url: String,
    pub mime: Option<String>,
    pub length: Option<u64>,
    pub kind: MediaKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Other,
}

/// A normalized, deduplicated news item — what exporters receive and what the
/// `item` table stores.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: Option<ItemId>,
    pub source: SourceId,
    pub domain: DomainId,
    pub url: String,
    pub guid: Option<String>,
    /// Stable content hash. Unique in the database; the basis of deduplication
    /// and of merging the same story seen by two downloaders.
    pub fingerprint: String,
    pub title: String,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub author: Option<String>,
    pub lang: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
    pub fetched_at: DateTime<Utc>,
    pub categories: Vec<String>,
    pub topics: Vec<TopicId>,
    pub media: Vec<Media>,
    /// Which downloaders contributed to this item, after the merge. An item
    /// seen by both `feed` and `html` carries both names.
    pub provenance: Vec<String>,
    pub read: bool,
    pub starred: bool,
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One execution of one source, for history and for the TUI's activity view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub source: SourceId,
    pub trigger: Trigger,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    pub items_found: u64,
    pub items_new: u64,
    pub error: Option<String>,
}

/// Why a run happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    /// A cron schedule fired.
    Schedule,
    /// A user asked for it (`rssa feed fetch`, or `F7` in the TUI).
    Manual,
    /// Discovery under a domain scan.
    Scan,
    /// The engine started and caught up a source whose schedule elapsed while down.
    Startup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Running,
    Ok,
    /// Nothing changed — the server answered 304.
    Unchanged,
    Failed,
    /// Dropped because the fetch queue was full.
    Skipped,
}

#[cfg(test)]
mod fetchable_url_tests {
    use super::FetchableUrl;

    /// The one judgement, applied the same way wherever a source is created.
    ///
    /// It used to be re-implemented per entry point: `POST /api/v1/feeds` had
    /// one copy, the domain-scan handler another that also took a bare host,
    /// the `normalize` stage a third — and `register_discovered`, the path that
    /// creates sources from a publisher's own markup, had none at all.
    #[test]
    fn only_something_the_scheduler_could_poll_is_accepted() {
        for good in [
            "https://example.com/feed.xml",
            "http://example.com:8080/rss",
            "https://example.com",
        ] {
            FetchableUrl::parse(good).unwrap_or_else(|e| panic!("{good} must be fetchable: {e}"));
        }

        for bad in [
            "ftp://example.com/pub",
            "mailto:someone@example.com",
            "data:text/plain,hello",
            "file:///etc/passwd",
            "not a url",
            "",
        ] {
            let err = FetchableUrl::parse(bad)
                .err()
                .unwrap_or_else(|| panic!("{bad} must be refused"));
            assert!(
                !err.to_string().is_empty(),
                "and the refusal must say something"
            );
        }
    }
}

#[cfg(test)]
mod source_status_tests {
    use super::SourceStatus;

    /// The two exclusions are the whole point of the method: a disabled feed is
    /// not broken, and one that has never run has not failed. Both were spelled
    /// out by hand at five call sites, where either could have been dropped
    /// without anything noticing.
    #[test]
    fn only_failing_sources_are_unhealthy() {
        assert!(SourceStatus::Error.is_unhealthy());
        assert!(SourceStatus::Backoff.is_unhealthy());
        assert!(
            !SourceStatus::Disabled.is_unhealthy(),
            "disabled is a choice, not a fault"
        );
        assert!(
            !SourceStatus::New.is_unhealthy(),
            "never fetched is not the same as failed"
        );
        assert!(!SourceStatus::Ok.is_unhealthy());
    }
}
