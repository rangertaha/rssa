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

/// A tag applied to items, either by rule or by hand.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topic {
    pub id: TopicId,
    pub name: String,
    pub slug: String,
    pub rules: Vec<TopicRule>,
    pub created_at: DateTime<Utc>,
}

/// A rule that tags an item automatically in the `topics` pipeline stage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicRule {
    /// Which item field the rule reads.
    pub field: TopicField,
    pub kind: TopicRuleKind,
    pub pattern: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TopicField {
    Title,
    Summary,
    Content,
    Url,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TopicRuleKind {
    /// Case-insensitive substring.
    Contains,
    /// Regular expression.
    Regex,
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
