//! The portable export: what rssa crawls, what it found, and how they connect.
//!
//! # What this is, and what it is not
//!
//! A stream of records describing a crawl and its results: the sites, the
//! URIs beneath them, the rules that extract from them, and the events those
//! crawls collected. Meant to be read, diffed, kept in version control,
//! shared, and merged into a running installation.
//!
//! It is deliberately **not a database backup**. It carries no fetch history and
//! no per-installation state. For disaster recovery use SurrealDB's own export,
//! which is lossless and engine-native; reimplementing that here would be a
//! worse version of something the database already does.
//!
//! # JSONL, in dependency order
//!
//! One JSON record per line, and **the order is the contract**: nothing appears
//! before the things it refers to.
//!
//! ```text
//! header
//! domain        <- uris reference these
//! uri           <- events reference these
//! event
//! ```
//!
//! An importer reading top to bottom therefore always has what it needs, with
//! no second pass and no deferred-reference bookkeeping. That is what "export
//! the dependencies too" means concretely: the closure is a property of the
//! ordering rather than something the reader has to reconstruct.
//!
//! JSONL rather than one document because events are unbounded. A crawl of two
//! thousand sites produces millions, and a format that must be fully in memory
//! at either end is a format that stops working exactly when the data becomes
//! worth exporting. Every writer here streams, and so does every reader.
//!
//! # Keyed by natural identity, never by record id
//!
//! A domain is its **host**, a URI its **url**, an event its **url**. Never the record id it happened to have in the database it came
//! from. That single decision is what makes this useful rather than merely
//! possible:
//!
//! - An import is an **upsert**, so a curated set merges into an installation
//!   that already has data instead of only restoring into an empty one.
//! - Importing the same stream twice changes nothing the second time.
//! - Two exports from different machines concatenate and import without their
//!   ids colliding.
//!
//! Record ids would have made all three impossible and bought only the ability
//! to restore into a database that was already identical.

use crate::model::ExtractRule;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The format version, written into every header.
///
/// An import refuses a version it does not know rather than guessing. A stream
/// that half-imports is worse than one that does not import at all: the result
/// would be a partial crawl definition that looks complete.
pub const FORMAT: u32 = 1;

/// One line of the stream.
///
/// The variants are declared in the order they must be written. That ordering
/// is load-bearing — see the module header — so a new record kind goes in the
/// position its dependencies allow, not at the end.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    /// Always the first line.
    Header(Header),
    Domain(DomainRecord),
    Uri(UriRecord),
    Event(EventRecord),
}

impl Record {
    /// Where this kind sorts in the stream. Lower comes first.
    ///
    /// Exposed so a writer assembling records out of order can sort them into a
    /// valid stream, and so a test can assert the ordering rather than trust it.
    pub fn order(&self) -> u8 {
        match self {
            Record::Header(_) => 0,
            Record::Domain(_) => 1,
            Record::Uri(_) => 2,
            Record::Event(_) => 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    /// Format version. See [`FORMAT`].
    pub rssa: u32,
    /// The rssa version that wrote this, for whoever reads the diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported_at: Option<chrono::DateTime<chrono::Utc>>,
    /// A line for whoever finds the file later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Which kinds this stream contains, so a reader can tell "no events were
    /// exported" from "this installation has no events".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contains: Vec<String>,
}

impl Default for Header {
    fn default() -> Self {
        Self {
            rssa: FORMAT,
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            exported_at: Some(chrono::Utc::now()),
            note: None,
            contains: Vec::new(),
        }
    }
}

/// A site. Keyed by `host`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainRecord {
    /// Bare host, including the port when there is one. The natural key.
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// BCP-47, e.g. `fr`. Absent is unknown, which is not the same as English.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

/// One URI fetched on a schedule. Keyed by `url`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UriRecord {
    /// The natural key.
    pub url: String,
    /// The host of the domain this belongs to. Present so a URI is
    /// self-describing even when read out of context.
    pub domain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The URL of the URI this one was discovered on.
    ///
    /// A URL rather than an id. A parent that is missing from the stream leaves
    /// the child unparented rather than failing the import — a discovery chain
    /// is a convenience, not a correctness property.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub downloaders: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<String>,
    /// Per-plugin options, as they appear in the config file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config: BTreeMap<String, toml::Value>,
    /// The extraction rules attached to this URI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<ExtractRule>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

/// One collected story. Keyed by `url`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
    /// The URL of the URI whose crawl collected it.
    pub uri: String,
    pub url: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collected: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<String>,
    #[serde(default = "yes")]
    pub valid: bool,
}

fn yes() -> bool {
    true
}

/// What to include in an export.
///
/// Selecting events **implies** their URIs and domains. That is enforced by
/// [`Selection::closed`] rather than left to the caller, because an export
/// missing the things its records point at is a file that imports into a
/// broken state — and the person who finds that out is whoever restores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub crawl: bool,
    pub events: bool,
}

impl Selection {
    /// Everything.
    pub fn all() -> Self {
        Self {
            crawl: true,
            events: true,
        }
    }

    /// The crawl definition only: domains, URIs and their rules.
    ///
    /// The useful default. It is small, it is what a person wants to read and
    /// share, and it is what seeds a new installation.
    pub fn definition() -> Self {
        Self {
            crawl: true,
            events: false,
        }
    }

    /// Widen this selection until every reference it can emit is satisfied.
    pub fn closed(mut self) -> Self {
        if self.events {
            self.crawl = true;
        }
        self
    }
}

/// What an import did.
///
/// Counted rather than merely reported as success: "imported 2,000 sites" and
/// "imported 2,000 sites, every one of which already existed" are different
/// outcomes, and only one of them means anything changed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportReport {
    pub domains_created: usize,
    pub domains_updated: usize,
    pub uris_created: usize,
    pub uris_updated: usize,
    pub events_created: usize,
    pub events_updated: usize,
    /// Records refused, with the reason.
    ///
    /// Reported rather than fatal: one malformed URL in a list of two thousand
    /// should not discard the other 1,999. A caller that wants strictness can
    /// check this is empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

impl ImportReport {
    /// What was created, by kind, in the order it is worth reading.
    ///
    /// **The single place the breakdown is enumerated.** A caller that lists
    /// the fields itself drifts the moment a new counter is added — which is
    /// exactly what happened: two kinds were counted, summed into
    /// [`Self::created`], and then left out of the line the CLI printed, so an
    /// import of two thousand records said "created 2005" and itemised five of
    /// them. Anything that reports a breakdown iterates this.
    pub fn created_counts(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("domains", self.domains_created),
            ("uris", self.uris_created),
            ("events", self.events_created),
        ]
    }

    /// What already existed and was refreshed, by kind.
    pub fn updated_counts(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("domains", self.domains_updated),
            ("uris", self.uris_updated),
            ("events", self.events_updated),
        ]
    }

    pub fn created(&self) -> usize {
        self.created_counts().iter().map(|(_, n)| n).sum()
    }

    pub fn updated(&self) -> usize {
        self.updated_counts().iter().map(|(_, n)| n).sum()
    }
}
