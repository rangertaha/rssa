//! The **item**: what extraction produces, before anything is an object.
//!
//! # Why there is an item at all
//!
//! A downloader or a set of extraction rules produces a bag of key/value pairs
//! read off a page — Scrapy's shape, and for Scrapy's reason: the thing that
//! knows how to read a page should not also have to know how the graph stores
//! what it read.
//!
//! What makes it more than a bag is that **its keys are the property and
//! relationship names of a type**. `field = "title"` in a rule is already the
//! article type's `title` property; nothing translates. So turning an item into
//! an object is a lookup rather than a mapping, and the pipeline never has to
//! know that an article's prose is called `content`:
//!
//! 1. Look the key up in the type.
//! 2. A PROPERTY: set it.
//! 3. A RELATIONSHIP: hold it aside to be resolved and linked, once the object
//!    it hangs off exists.
//! 4. Anything else: report it. A key naming nothing is a rule pointing at a
//!    property that has been renamed or was never declared, and it is the exact
//!    failure that used to be silent — the rule ran, matched, produced a value,
//!    and the value went nowhere.
//!
//! # An item arrives already normalized
//!
//! Normalization happens at EXTRACTION, not here. The rule is what read the
//! page: it knows the selector it used, it can name a normalizer explicitly
//! ([`rssa_core::model::ExtractRule::normalizer`]), and it still has the
//! document — which is the only moment anything knows what a relative URL is
//! relative to. By the time an item is passed on, its values are clean.
//!
//! So this is a lookup and a conversion, and nothing here touches a value's
//! content. That separation is the point: extraction knows about pages,
//! this knows about types, and neither has to know both.
//!
//! # What this deliberately does not do
//!
//! It does not build a [`rssa_core::entity::TypedObject`]. `Catalog::object` is the sole
//! constructor and the gate is at the STORE, at the last point anything can be
//! written — the pipeline is still rewriting properties after this, and
//! validating a half-made object only checks a state nothing stores.

use rssa_core::entity::{Catalog, PropertyValue};
use rssa_core::model::{DomainId, Object, UriId};
use std::collections::BTreeMap;

/// What goes into an item's key.
///
/// Mirrors `[items]` in the config; the server converts one to the other so
/// this crate does not depend on the config's shape.
#[derive(Debug, Clone, Default)]
pub struct Identity {
    /// Include the URI, so the same story in two feeds keys differently.
    pub per_source: bool,
    /// Prefer the feed's own guid over the URL.
    pub prefer_guid: bool,
}

/// An item's key: the identity the unique index enforces.
///
/// # Items are keyed, not objects
///
/// This used to be a pipeline stage that hashed an OBJECT, with a `dedupe`
/// stage after it asking the store which keys it held. Both ran on objects
/// that had already been built, and every stage between the merge and
/// `dedupe` was paid for on items that were about to be thrown away — on a
/// feed polled hourly, nearly all of them.
///
/// An item is keyed here, from its normalized values, and the assembly drops
/// what this URI has already stored BEFORE anything becomes an object. The
/// pipeline then only ever sees what is new, which is also what lets `extract`
/// sit anywhere in the chain without fetching an article that is already
/// stored.
///
/// # What the key is made of
///
/// It must be **stable** (the same story keys the same on every poll, for
/// ever) and **discriminating** (two different stories never collide). Those
/// pull in opposite directions, so the inputs are chosen carefully: the
/// canonical URL when there is one, because that identifies a document;
/// otherwise the feed's own guid; otherwise title and publication date
/// together. The values are already normalized — the `url` kind canonicalizes
/// — so two spellings of one URL have met before they reach this.
pub fn key(item: &Item, uri: &UriId, identity: &Identity) -> String {
    let mut hasher = blake3::Hasher::new();

    if identity.per_source {
        hasher.update(uri.as_str().as_bytes());
        hasher.update(b"\x1f");
    }

    hasher.update(identifier(item, uri, identity).as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// The strongest identifier the item offers.
fn identifier(item: &Item, uri: &UriId, identity: &Identity) -> String {
    let guid = item.text("guid").filter(|g| !g.trim().is_empty());
    let url = item.text("url").filter(|u| !u.trim().is_empty());

    let (primary, secondary) = if identity.prefer_guid {
        (guid, url)
    } else {
        (url, guid)
    };

    if let Some(value) = primary.or(secondary) {
        // A URL identifies a story globally. A guid does not: RSS only
        // requires it to be unique *within one feed*, and
        // `isPermaLink="false"` says so explicitly — so `<guid>1234</guid>`
        // is a perfectly ordinary thing for two unrelated publishers to emit.
        // Hashing it unscoped made those two stories the same item, and
        // whichever arrived second was silently dropped as a duplicate and
        // never stored or exported.
        //
        // So a guid that is a bare token — no scheme, not a URI at all — is
        // scoped to its source. That is what the standard says it means.
        //
        // Anything with a scheme is left global, and that distinction
        // matters: an Atom `<id>` arrives in this same field, and RFC 4287
        // requires it to be a universally unique and permanent IRI — usually
        // `tag:` or `urn:uuid:`. Scoping those would split a story carried by
        // a publisher's main feed and their section feed into two items,
        // which is precisely what `per_source = false` exists to prevent.
        if !has_a_scheme(value) {
            return format!("g\x1f{}\x1f{value}", uri.as_str());
        }
        return format!("u\x1f{value}");
    }

    // No identifier at all: fall back to the content itself. The date is
    // included because publishers reuse titles ("Morning briefing").
    let date = item
        .text("published_at")
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.date_naive().to_string())
        .unwrap_or_default();
    format!(
        "t\x1f{}\x1f{date}",
        item.text("title").unwrap_or_default().trim().to_lowercase()
    )
}

/// Whether an identifier is a URI, and so meant to be globally unique.
///
/// `http://`, `https://`, `tag:`, `urn:uuid:` — anything with a scheme. What is
/// left is a bare token like `1234`, which RSS only requires to be unique
/// within one feed.
///
/// Deliberately shallow, and it must stay that way: refining this judgement
/// changes keys, and a key that changes is an article stored twice. RFC 3986
/// says a scheme is a letter followed by letters, digits, `+`, `-` or `.`,
/// then a colon.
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

/// A bag of extracted values, keyed by the names a type declares.
///
/// Values are JSON so that a key may carry one value, several (for a `many`
/// property), or eventually a nested item for a relationship.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// The entity type these keys belong to.
    pub kind: String,
    pub fields: serde_json::Map<String, serde_json::Value>,
}

impl Item {
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            fields: serde_json::Map::new(),
        }
    }

    /// Set one key. Chainable, because building an item by hand — in a
    /// downloader or a test — is otherwise five lines per field.
    /// A field as a string, for the many callers that only want text.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(|v| v.as_str())
    }

    pub fn with(mut self, key: &str, value: impl Into<serde_json::Value>) -> Self {
        self.fields.insert(key.to_string(), value.into());
        self
    }
}

/// A relationship named by an item, waiting to be resolved and linked.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    /// The relationship's name, as the catalog declares it.
    pub relation: String,
    /// What the page said the far end is. Resolved by query against the
    /// relationship's target types.
    pub value: String,
}

/// Where an item was found. What an object needs and an item does not carry.
#[derive(Debug, Clone, Copy)]
pub struct Origin<'a> {
    pub uri: &'a UriId,
    pub domain: &'a DomainId,
}

/// What an item became.
#[derive(Debug, Clone)]
pub struct Transformed {
    /// The object, with its properties set.
    ///
    /// An [`Object`] and not a `TypedObject`: `Catalog::object` is the sole
    /// constructor of one and the gate is at the STORE, the last point anything
    /// can be written. The pipeline is still rewriting properties after this,
    /// and validating a half-made object would only check a state nothing
    /// stores.
    pub object: Object,
    /// Relationships to resolve and link once the object exists.
    pub links: Vec<Pending>,
    /// Keys the type declares nothing for.
    ///
    /// Carried rather than dropped, and rather than made an error. A rule
    /// pointing at a property that no longer exists should be visible to
    /// whoever is authoring rules — that is the whole loop — but it must not
    /// throw away the rest of a page that extracted correctly.
    pub unknown: Vec<String>,
}

/// Turn a normalized item into an object, plus the links it asked for.
///
/// Values arrive normalized — see the module header — so this converts them to
/// [`PropertyValue`] and does not otherwise touch them. What it does is sort:
/// each key is a property of the type, a relationship it declares, or neither.
pub fn transform(item: &Item, catalog: &Catalog, origin: Origin<'_>) -> Transformed {
    let mut properties: BTreeMap<String, PropertyValue> = BTreeMap::new();
    let mut links = Vec::new();
    let mut unknown = Vec::new();

    match catalog.get_type(&item.kind) {
        // A type nobody declared. Every key is unknown, which is the honest
        // report: the alternative is an object of a type that does not exist.
        None => unknown = item.fields.keys().cloned().collect(),

        Some(type_) => {
            for (key, value) in &item.fields {
                if let Some(property) = type_.properties.iter().find(|p| p.name == *key) {
                    let values: Vec<PropertyValue> = scalars(value);
                    if values.is_empty() {
                        // The key was right; the page had nothing usable under
                        // it, or normalization dropped it. Not an error, and
                        // not unknown.
                        continue;
                    }

                    // A `many` property keeps them all; a single one takes the
                    // first, because a page emitting two titles has not made
                    // the article have two titles.
                    properties.insert(
                        key.clone(),
                        if property.many {
                            PropertyValue::List(values)
                        } else {
                            values.into_iter().next().expect("non-empty")
                        },
                    );
                    continue;
                }

                if catalog.relation_of(&item.kind, key).is_some() {
                    for raw in strings(value) {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            links.push(Pending {
                                relation: key.clone(),
                                value: trimmed.to_string(),
                            });
                        }
                    }
                    continue;
                }

                unknown.push(key.clone());
            }
        }
    }

    let mut object = Object::empty(&item.kind);
    object.properties = properties;
    object.uri = origin.uri.clone();
    object.domain = origin.domain.clone();

    Transformed {
        object,
        links,
        unknown,
    }
}

/// A JSON value as property values, preserving what it already is.
///
/// No normalization: a string stays the string extraction produced, a number
/// stays a number. An empty or whitespace-only string is dropped, because a
/// property set to nothing is a property that should not be set.
fn scalars(value: &serde_json::Value) -> Vec<PropertyValue> {
    match value {
        serde_json::Value::String(s) => {
            if s.trim().is_empty() {
                Vec::new()
            } else {
                vec![PropertyValue::Text(s.clone())]
            }
        }
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => vec![PropertyValue::Int(i)],
            (None, Some(f)) => vec![PropertyValue::Float(f)],
            _ => Vec::new(),
        },
        serde_json::Value::Bool(b) => vec![PropertyValue::Bool(*b)],
        serde_json::Value::Array(items) => items.iter().flat_map(scalars).collect(),
        serde_json::Value::Object(_) | serde_json::Value::Null => Vec::new(),
    }
}

/// Every scalar in a JSON value, as a string.
///
/// One value, a list of them, or a number a publisher wrote unquoted. An object
/// yields nothing yet — that is where a nested item will go once a relationship
/// can carry one.
fn strings(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Number(n) => vec![n.to_string()],
        serde_json::Value::Bool(b) => vec![b.to_string()],
        serde_json::Value::Array(items) => items.iter().flat_map(strings).collect(),
        serde_json::Value::Object(_) | serde_json::Value::Null => Vec::new(),
    }
}
