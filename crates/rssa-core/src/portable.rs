//! The portable export: what rssa crawls, what it found, and how they connect.
//!
//! # What this is, and what it is not
//!
//! A stream of records describing a crawl and its results: the entity types,
//! the sites, the URIs beneath them, the rules that extract from them, the
//! objects those rules produced, and the edges between those objects. Meant to
//! be read, diffed, kept in version control, shared, and merged into a running
//! installation.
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
//! type          <- objects reference these
//! relation      <- links reference these
//! topic
//! domain        <- uris reference these
//! uri           <- objects are found by these
//! object        <- links reference these
//! link
//! ```
//!
//! An importer reading top to bottom therefore always has what it needs, with
//! no second pass and no deferred-reference bookkeeping. That is what "export
//! the dependencies too" means concretely: the closure is a property of the
//! ordering rather than something the reader has to reconstruct.
//!
//! JSONL rather than one document because objects are unbounded. A crawl of two
//! thousand sites produces millions, and a format that must be fully in memory
//! at either end is a format that stops working exactly when the data becomes
//! worth exporting. Every writer here streams, and so does every reader.
//!
//! # Keyed by natural identity, never by record id
//!
//! A domain is its **host**, a URI its **url**, an object its **key**, a type
//! its **name**. Never the record id it happened to have in the database it came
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

use crate::entity::PropertyKind;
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
    /// Property definitions several types use. **Before the types**, because a
    /// type's property may say it uses one and the importer resolves that as
    /// it reads — a shared declaration arriving afterwards is a catalog that
    /// refuses to validate, which is exactly what happened when this record
    /// kind did not exist.
    SharedProperty(SharedPropertyRecord),
    Type(TypeRecord),
    Relation(RelationRecord),
    Topic(TopicRecord),
    Domain(DomainRecord),
    Uri(UriRecord),
    Object(ObjectRecord),
    Link(LinkRecord),
}

impl Record {
    /// Where this kind sorts in the stream. Lower comes first.
    ///
    /// Exposed so a writer assembling records out of order can sort them into a
    /// valid stream, and so a test can assert the ordering rather than trust it.
    pub fn order(&self) -> u8 {
        match self {
            Record::Header(_) => 0,
            Record::SharedProperty(_) => 1,
            Record::Type(_) => 2,
            Record::Relation(_) => 3,
            Record::Topic(_) => 4,
            Record::Domain(_) => 5,
            Record::Uri(_) => 6,
            Record::Object(_) => 7,
            Record::Link(_) => 8,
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
    /// Which kinds this stream contains, so a reader can tell "no objects were
    /// exported" from "this installation has no objects".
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

/// An extracted thing. Keyed by `key`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectRecord {
    /// The object's natural identity, unique across the installation.
    pub key: String,
    /// The entity type's name — `article`, `person`. Named `type` on the wire
    /// because that is what it is to a reader, and the SurrealQL reason for
    /// calling the column `kind` does not apply to JSON.
    #[serde(rename = "type")]
    pub type_name: String,
    /// The URLs of the URIs whose crawls found this object. Empty when it was
    /// created by an agent rather than a crawl.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uris: Vec<String>,
    /// Every declared property, bound columns and flexible bag alike, flattened
    /// into one map. The split between them is a storage detail of the
    /// installation that wrote this, not something an importer should inherit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, serde_json::Value>,
    /// Which ruleset and rule produced each property, when it is known.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub property_source: BTreeMap<String, String>,
    /// Topic names this object is tagged with.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// An edge between two objects, both named by their keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkRecord {
    /// The relationship type's name — `mentions`, `same_as`.
    pub relation: String,
    /// The key of the object the edge runs from.
    pub from: String,
    /// The key of the object it runs to.
    pub to: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, serde_json::Value>,
}

/// An entity type and its ordered properties.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeRecord {
    pub name: String,
    /// What several of these are called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plural: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity: Vec<String>,
    /// Order is significant and preserved: it is the order the rules pane
    /// lists, an object renders, and `identity` composes in.
    pub properties: Vec<PropertyRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropertyRecord {
    /// Declaration order, which is load-bearing — see `PropertyDef::order`.
    #[serde(default)]
    pub order: i32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plural: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A pattern every value must match, on top of its kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    pub kind: PropertyKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub many: bool,
    /// Which indexed column this binds to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// This use refers to a shared property declaration rather than making
    /// its own. `kind` and `column` then come from that declaration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
}

/// A property definition several types use. Keyed by `name`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedPropertyRecord {
    pub name: String,
    pub kind: PropertyKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelationRecord {
    #[serde(default)]
    pub order: i32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plural: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The type this hangs off, and the one type at the far end.
    pub from: String,
    pub object: String,
    #[serde(default)]
    pub required: bool,
    /// How many objects may sit at each end. Part of the relationship's
    /// definition, so an export that dropped it would restore a catalog that
    /// silently accepts five publishers on one article.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cardinality: Option<String>,
    /// The source property this edge is promoted from, when it is.
    ///
    /// Part of the relationship's definition, so an export that dropped it
    /// would restore a catalog that validates, looks right in every listing,
    /// and quietly stops building the edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_property: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<PropertyRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicRecord {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

fn yes() -> bool {
    true
}

/// What to include in an export.
///
/// Selecting objects **implies** their types, URIs and domains, and selecting
/// links implies their objects. That is enforced by [`Selection::closed`] rather
/// than left to the caller, because an export missing the things its records
/// point at is a file that imports into a broken state — and the person who
/// finds that out is whoever restores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub catalog: bool,
    pub crawl: bool,
    pub objects: bool,
    pub links: bool,
}

impl Selection {
    /// Everything.
    pub fn all() -> Self {
        Self {
            catalog: true,
            crawl: true,
            objects: true,
            links: true,
        }
    }

    /// The crawl definition only: types, domains, URIs and their rules.
    ///
    /// The useful default. It is small, it is what a person wants to read and
    /// share, and it is what seeds a new installation.
    pub fn definition() -> Self {
        Self {
            catalog: true,
            crawl: true,
            objects: false,
            links: false,
        }
    }

    /// Widen this selection until every reference it can emit is satisfied.
    ///
    /// Links need objects; objects need the types that describe them and the
    /// URIs they came from; URIs need their domains. Asking for links alone is
    /// not a smaller export, it is a broken one.
    pub fn closed(mut self) -> Self {
        if self.links {
            self.objects = true;
        }
        if self.objects {
            self.catalog = true;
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
    pub types_created: usize,
    pub types_updated: usize,
    pub relations_created: usize,
    pub relations_updated: usize,
    pub topics_created: usize,
    pub domains_created: usize,
    pub domains_updated: usize,
    pub uris_created: usize,
    pub uris_updated: usize,
    pub objects_created: usize,
    pub objects_updated: usize,
    pub links_created: usize,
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
    /// exactly what happened: objects and links were counted, summed into
    /// [`Self::created`], and then left out of the line the CLI printed, so an
    /// import of two thousand objects said "created 2005" and itemised five of
    /// them. Anything that reports a breakdown iterates this.
    pub fn created_counts(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("types", self.types_created),
            ("relations", self.relations_created),
            ("topics", self.topics_created),
            ("domains", self.domains_created),
            ("uris", self.uris_created),
            ("objects", self.objects_created),
            ("links", self.links_created),
        ]
    }

    /// What already existed and was refreshed, by kind.
    pub fn updated_counts(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("types", self.types_updated),
            ("relations", self.relations_updated),
            ("domains", self.domains_updated),
            ("uris", self.uris_updated),
            ("objects", self.objects_updated),
        ]
    }

    pub fn created(&self) -> usize {
        self.created_counts().iter().map(|(_, n)| n).sum()
    }

    pub fn updated(&self) -> usize {
        self.updated_counts().iter().map(|(_, n)| n).sum()
    }
}
