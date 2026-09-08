//! Objects: the things a crawl extracted.
//!
//! # The spine and the bag
//!
//! An object's properties are one map in Rust and two columns in the database.
//! A property whose type **binds** it to one of the indexed spine columns —
//! `article.title` to `title`, `person.full_name` also to `title` — is written
//! there and is therefore searchable through an index that already exists.
//! Everything else goes in the flexible `properties` object.
//!
//! That split is a storage decision and nothing above this module knows about
//! it: a caller asks for `title` and gets it either way. It is what lets a type
//! declared at runtime be queryable without a migration, which is the whole
//! argument for one object table rather than one per type.
//!
//! # Nothing writes an object except through the catalog
//!
//! [`Objects::insert`] takes a [`TypedObject`], whose only constructor is
//! `Catalog::object`. An object carrying a property its type never declared, or
//! missing a required one, therefore cannot reach the database — it cannot be
//! *built*. That is the same move as `FetchableUrl`, and for the same reason:
//! the alternative is a check every call site has to remember.

use crate::dto::{from_dt, key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::entity::{Catalog, Column, PropertyValue, TypedObject};
use rssa_core::model::{DomainId, Object, ObjectId, UriId};
use rssa_core::Result;
use std::collections::BTreeMap;
use surrealdb::types::{Datetime, RecordId, SurrealValue, Value};

#[derive(Debug, Clone, SurrealValue)]
pub struct ObjectRow {
    pub id: RecordId,
    pub kind: String,
    pub key: String,
    pub uri: RecordId,
    pub domain: RecordId,
    pub fetched_at: Datetime,
    pub provenance: Vec<String>,
    pub read: bool,
    pub starred: bool,
    // The bindable spine.
    pub title: String,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub author: Option<String>,
    pub url: String,
    pub lang: Option<String>,
    pub published_at: Option<Datetime>,
    pub categories: Vec<String>,
    // Everything a type declared without a binding.
    pub properties: Value,
    pub property_source: Value,
    pub extra: Value,
}

/// What a spine column holds for one object, ready to bind.
#[derive(Default)]
struct Spine {
    title: String,
    summary: Option<String>,
    content: Option<String>,
    author: Option<String>,
    url: String,
    lang: Option<String>,
    published_at: Option<String>,
    categories: Vec<String>,
}

/// Split declared properties into the indexed spine and the flexible bag.
fn split(
    catalog: &Catalog,
    kind: &str,
    properties: &BTreeMap<String, PropertyValue>,
) -> (Spine, serde_json::Map<String, serde_json::Value>) {
    let mut spine = Spine::default();
    let mut bag = serde_json::Map::new();

    let def = catalog.get_type(kind);
    for (name, value) in properties {
        let column = def.and_then(|d| d.property(name)).and_then(|p| p.column);
        let Some(column) = column else {
            bag.insert(
                name.clone(),
                serde_json::to_value(value).unwrap_or(serde_json::Value::Null),
            );
            continue;
        };

        // Only the shapes a column can hold. A property bound to `title` that
        // somehow held a list would otherwise be written as a debug string.
        let text = match value {
            PropertyValue::Text(s) => Some(s.clone()),
            PropertyValue::Int(n) => Some(n.to_string()),
            PropertyValue::Float(f) => Some(f.to_string()),
            PropertyValue::Bool(b) => Some(b.to_string()),
            PropertyValue::List(_) => None,
        };

        match column {
            Column::Title => spine.title = text.unwrap_or_default(),
            Column::Summary => spine.summary = text,
            Column::Content => spine.content = text,
            Column::Author => spine.author = text,
            Column::Url => spine.url = text.unwrap_or_default(),
            Column::Lang => spine.lang = text,
            Column::PublishedAt => spine.published_at = text,
            Column::Categories => {
                spine.categories = match value {
                    PropertyValue::List(items) => items
                        .iter()
                        .filter_map(|i| match i {
                            PropertyValue::Text(s) => Some(s.clone()),
                            _ => None,
                        })
                        .collect(),
                    PropertyValue::Text(s) => vec![s.clone()],
                    _ => Vec::new(),
                }
            }
        }
    }
    (spine, bag)
}

/// Reassemble the spine and the bag into one property map.
fn merge(catalog: &Catalog, row: &ObjectRow) -> BTreeMap<String, PropertyValue> {
    let mut out = BTreeMap::new();

    if let Some(def) = catalog.get_type(&row.kind) {
        for p in &def.properties {
            let Some(column) = p.column else { continue };
            let value = match column {
                Column::Title => {
                    (!row.title.is_empty()).then(|| PropertyValue::Text(row.title.clone()))
                }
                Column::Summary => row.summary.clone().map(PropertyValue::Text),
                Column::Content => row.content.clone().map(PropertyValue::Text),
                Column::Author => row.author.clone().map(PropertyValue::Text),
                Column::Url => (!row.url.is_empty()).then(|| PropertyValue::Text(row.url.clone())),
                Column::Lang => row.lang.clone().map(PropertyValue::Text),
                Column::PublishedAt => row
                    .published_at
                    .as_ref()
                    .map(|d| PropertyValue::Text(from_dt(*d).to_rfc3339())),
                Column::Categories => (!row.categories.is_empty()).then(|| {
                    PropertyValue::List(
                        row.categories
                            .iter()
                            .cloned()
                            .map(PropertyValue::Text)
                            .collect(),
                    )
                }),
            };
            if let Some(value) = value {
                out.insert(p.name.clone(), value);
            }
        }
    }

    if let Some(serde_json::Value::Object(bag)) = crate::dto::value_to_json(row.properties.clone())
    {
        for (name, value) in bag {
            if let Ok(v) = serde_json::from_value::<PropertyValue>(value) {
                out.insert(name, v);
            }
        }
    }
    out
}

fn json_map(value: &Value) -> BTreeMap<String, String> {
    match crate::dto::value_to_json(value.clone()) {
        Some(serde_json::Value::Object(m)) => m
            .into_iter()
            .filter_map(|(k, v)| Some((k, v.as_str()?.to_string())))
            .collect(),
        _ => BTreeMap::new(),
    }
}

pub struct Objects<'a> {
    pub(crate) store: &'a Store,
}

impl Objects<'_> {
    fn to_object(&self, catalog: &Catalog, row: ObjectRow) -> Object {
        Object {
            properties: merge(catalog, &row),
            property_source: json_map(&row.property_source),
            extra: match crate::dto::value_to_json(row.extra.clone()) {
                Some(serde_json::Value::Object(m)) => m.into_iter().collect(),
                _ => BTreeMap::new(),
            },
            id: Some(ObjectId::new(key_of(&row.id))),
            kind: row.kind,
            key: row.key,
            uri: UriId::new(key_of(&row.uri)),
            domain: DomainId::new(key_of(&row.domain)),
            fetched_at: from_dt(row.fetched_at),
            provenance: row.provenance,
            read: row.read,
            starred: row.starred,
        }
    }

    /// Store an object.
    ///
    /// `Ok(None)` means the key was already present — a duplicate, which is the
    /// expected case rather than an error: two downloaders seeing one story, or
    /// a re-crawl of a page that has not changed.
    pub async fn insert(
        &self,
        typed: &TypedObject,
        uri: &UriId,
        domain: &DomainId,
        key: &str,
        provenance: &[String],
        property_source: &BTreeMap<String, String>,
    ) -> Result<Option<ObjectId>> {
        let catalog = self.store.types();
        let (spine, bag) = split(&catalog, typed.kind(), typed.properties());

        let mut res = self
            .store
            .db()
            .query(
                "CREATE object SET
                     kind = $kind, key = $key,
                     uri = type::record($utb, $uid),
                     domain = type::record($dtb, $did),
                     fetched_at = $fetched, provenance = $provenance,
                     read = false, starred = false,
                     title = $title, summary = $summary, content = $content,
                     author = $author, url = $url, lang = $lang,
                     published_at = $published, categories = $categories,
                     properties = $properties, property_source = $property_source,
                     extra = {}",
            )
            .bind(("kind", typed.kind().to_string()))
            .bind(("key", key.to_string()))
            .bind(("utb", table::URI))
            .bind(("uid", uri.0.clone()))
            .bind(("dtb", table::DOMAIN))
            .bind(("did", domain.0.clone()))
            .bind(("fetched", Datetime::from(chrono::Utc::now())))
            .bind(("provenance", provenance.to_vec()))
            .bind(("title", spine.title))
            .bind(("summary", spine.summary))
            .bind(("content", spine.content))
            .bind(("author", spine.author))
            .bind(("url", spine.url))
            .bind(("lang", spine.lang))
            .bind((
                "published",
                spine
                    .published_at
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
                    .map(|d| Datetime::from(d.with_timezone(&chrono::Utc))),
            ))
            .bind(("categories", spine.categories))
            .bind((
                "properties",
                crate::dto::json_to_value(&serde_json::Value::Object(bag)),
            ))
            .bind((
                "property_source",
                crate::dto::json_to_value(
                    &serde_json::to_value(property_source).unwrap_or_default(),
                ),
            ))
            .await
            .map_err(|e| db_err("storing an object", e))?;

        // The unique index on `key` surfaces as a statement error rather than a
        // failed send, which is the same shape the item path handled — a
        // duplicate is the EXPECTED case here, not a fault: two downloaders
        // seeing one story, or a re-crawl of a page that has not changed.
        let errs = res.take_errors();
        if let Some((_, e)) = errs.into_iter().next() {
            let msg = e.to_string();
            if crate::repo::is_unique_violation(&msg) {
                return Ok(None);
            }
            return Err(db_err("storing an object", msg));
        }

        let row: Option<ObjectRow> = res.take(0).map_err(|e| db_err("storing an object", e))?;
        Ok(row.map(|r| ObjectId::new(key_of(&r.id))))
    }

    pub async fn get(&self, id: &ObjectId) -> Result<Option<Object>> {
        let catalog = self.store.types();
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $id)")
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching an object", e))?;
        let row: Option<ObjectRow> = res.take(0).map_err(|e| db_err("fetching an object", e))?;
        Ok(row.map(|r| self.to_object(&catalog, r)))
    }

    /// The most recent objects of a kind.
    pub async fn list(&self, kind: &str, limit: usize) -> Result<Vec<Object>> {
        let catalog = self.store.types();
        let mut res = self
            .store
            .db()
            .query(
                "SELECT * FROM object WHERE kind = $kind
                 ORDER BY published_at DESC, id DESC LIMIT $limit",
            )
            .bind(("kind", kind.to_string()))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("listing objects", e))?;
        let rows: Vec<ObjectRow> = res.take(0).map_err(|e| db_err("listing objects", e))?;
        Ok(rows
            .into_iter()
            .map(|r| self.to_object(&catalog, r))
            .collect())
    }

    /// Which of these keys are already stored.
    ///
    /// One query for a whole batch, which is what makes deduplication cheap —
    /// the same shape the item path used, on the same single-column unique
    /// index.
    pub async fn existing_keys(&self, keys: &[String]) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut res = self
            .store
            .db()
            .query("SELECT VALUE key FROM object WHERE key IN $keys")
            .bind(("keys", keys.to_vec()))
            .await
            .map_err(|e| db_err("checking for existing objects", e))?;
        res.take(0)
            .map_err(|e| db_err("checking for existing objects", e))
    }

    /// Full-text search over the indexed spine.
    ///
    /// This is the payoff of the column bindings, and the only thing that
    /// proves they worked: a property in the flexible bag is stored and
    /// readable but **invisible here**, so an object found by a word in its
    /// title is an object whose `title` binding actually reached the indexed
    /// column.
    ///
    /// `kind` narrows to one type. Both conjuncts are ANDed, which matters:
    /// SurrealDB only considers an index when every conjunct is ANDed, and one
    /// OR would turn this into a full table scan.
    pub async fn search(
        &self,
        query: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Object>> {
        let catalog = self.store.types();
        let sql = if kind.is_some() {
            "SELECT * FROM object
             WHERE kind = $kind AND (title @1@ $q OR summary @2@ $q)
             ORDER BY published_at DESC LIMIT $limit"
        } else {
            "SELECT * FROM object
             WHERE title @1@ $q OR summary @2@ $q
             ORDER BY published_at DESC LIMIT $limit"
        };

        let mut request = self
            .store
            .db()
            .query(sql)
            .bind(("q", query.to_string()))
            .bind(("limit", limit.clamp(1, 1000) as i64));
        if let Some(kind) = kind {
            request = request.bind(("kind", kind.to_string()));
        }

        let mut res = request.await.map_err(|e| db_err("searching objects", e))?;
        let rows: Vec<ObjectRow> = res.take(0).map_err(|e| db_err("searching objects", e))?;
        Ok(rows
            .into_iter()
            .map(|r| self.to_object(&catalog, r))
            .collect())
    }

    /// The id of a stored object, by its key.
    ///
    /// The export lane uses this to tell the TUI which objects just landed, so
    /// it can prepend them without refetching the list.
    pub async fn id_by_key(&self, key: &str) -> Result<Option<ObjectId>> {
        let mut res = self
            .store
            .db()
            .query("SELECT VALUE id FROM object WHERE key = $key LIMIT 1")
            .bind(("key", key.to_string()))
            .await
            .map_err(|e| db_err("looking up an object by key", e))?;
        let ids: Vec<RecordId> = res
            .take(0)
            .map_err(|e| db_err("looking up an object by key", e))?;
        Ok(ids.first().map(|r| ObjectId::new(key_of(r))))
    }

    pub async fn count(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT VALUE id FROM object")
            .await
            .map_err(|e| db_err("counting objects", e))?;
        let ids: Vec<RecordId> = res.take(0).map_err(|e| db_err("counting objects", e))?;
        Ok(ids.len() as u64)
    }
}
