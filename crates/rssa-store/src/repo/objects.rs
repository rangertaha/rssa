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
use rssa_core::model::{Candidate, Object, ObjectId, TopicId, UriId};
use rssa_core::{Error, Result};
use std::collections::BTreeMap;
use surrealdb::types::{Datetime, RecordId, SurrealValue, Value};

#[derive(Debug, Clone, SurrealValue)]
pub struct ObjectRow {
    pub id: RecordId,
    pub kind: String,
    pub key: String,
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
    /// Projected from the `tagged` edge, not a column — every read below
    /// selects `->tagged->topic AS topics`.
    pub topics: Vec<RecordId>,
    /// Projected from the `found` edge: the URIs whose crawls found this.
    pub sources: Vec<RecordId>,
}

/// Just the id, for statements that only need to report what they wrote.
#[derive(Debug, SurrealValue)]
struct IdRow {
    id: RecordId,
}

#[derive(Debug, SurrealValue)]
struct CountRow {
    n: i64,
}

/// The projection every read uses.
///
/// `topics` and `sources` are edge traversals rather than columns, so they
/// have to be asked for by name; `SELECT *` alone comes back without them and
/// `ObjectRow` fails to decode. Kept as one constant so a new read cannot
/// quietly omit either.
const SELECT_OBJECT: &str = "SELECT *, ->tagged->topic AS topics, <-found<-uri AS sources";

/// The columns every read leaves out. The vector is 256 floats nobody but
/// the index reads, and it would otherwise ride along on every listing.
const OMIT_OBJECT: &str = "OMIT vector";

/// Filters for `GET /api/v1/objects` and the TUI's object view.
#[derive(Debug, Default, Clone)]
pub struct ObjectFilter {
    pub kind: Option<String>,
    /// Only what this URI's crawls found, **most recently found first**.
    ///
    /// A different order from the unscoped listing, and deliberately so. The
    /// unscoped listing is a timeline and sorts by `published_at`. A feed's
    /// view is "what did this feed produce", and where an object was found is
    /// a `found` edge with its own `first_seen` — so the per-feed listing is a
    /// walk of that edge's `(in, first_seen)` index, and sorting it by a
    /// column of the object at the far end would mean reading every object
    /// the feed ever found to show the first fifty.
    pub uri: Option<UriId>,
    pub topic: Option<TopicId>,
    /// How much of an object `topic` must be, 0 to 1.
    ///
    /// A story is rarely about one thing. Without a floor, a listing for
    /// `politics` is everything that so much as mentioned it, which is the
    /// difference between a topic and a keyword. With one, "politics above
    /// 0.4" asks for stories that are substantially about politics.
    ///
    /// Meaningless without `topic`, and ignored when it is absent: a degree is
    /// always a degree OF something.
    pub min_topic_score: Option<f64>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub unread_only: bool,
    pub starred_only: bool,
    pub limit: usize,
    pub offset: usize,
}

impl ObjectFilter {
    pub fn limit(mut self, n: usize) -> Self {
        self.limit = n;
        self
    }

    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = Some(kind.into());
        self
    }
}

/// A search result, carrying the BM25 score so the CLI can order and explain.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub object: Object,
    pub score: f64,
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

/// The `published_at` column is a `datetime`; the property is a string.
///
/// In one place, because it was in two the moment `upsert` existed and the
/// second one bound the string raw — which the database refuses with
/// "Expected `none | datetime`", loudly, but only on the path that merges.
fn as_datetime(text: Option<String>) -> Option<Datetime> {
    text.and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| Datetime::from(d.with_timezone(&chrono::Utc)))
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

/// Everything about a stored object that the catalog does not check.
///
/// `TypedObject` carries the properties, and only the properties, because that
/// is the surface `Catalog::object` validates. The rest — where it came from,
/// what it is called, which rule wrote what — is true of the row rather than of
/// the type, and it travels together.
///
/// One struct rather than six positional arguments. `insert` reached eight of
/// them, at which point the call sites were a column of anonymous `&`s and the
/// next field would have been a seventh thing to get in the right order. It
/// also means adding one is a struct field with a name, not an edit to every
/// caller.
#[derive(Debug, Clone)]
pub struct Stored<'a> {
    /// The URI whose crawl found it. Recorded as a `found` edge, never as a
    /// column: an object is not specific to a website, and a second URI
    /// storing the same key adds a second edge to the same object.
    pub uri: &'a UriId,
    /// Natural identity, unique across the table.
    pub key: &'a str,
    /// Which downloaders contributed, after the merge.
    pub provenance: &'a [String],
    /// Which rule wrote each property, as `kind:selector`.
    pub property_source: &'a BTreeMap<String, String>,
    /// Untyped plugin scratch, kept apart from the declared properties.
    pub extra: &'a BTreeMap<String, serde_json::Value>,
}

/// What [`Objects::upsert`] did to the object.
///
/// Three outcomes and not two, because the caller has a different job for each:
/// a merge that adds an `author` the feed never had must be promoted into a
/// `person`, and a merge that changed nothing must not be — promoting it again
/// is two lookups and two no-op relates per contribution, on the crawl's
/// budget, to reach the state it is already in.
///
/// Separate from whether the object is new TO THIS URI, which `upsert` also
/// reports: a story a second feed carries is `Unchanged` for the object and
/// new for the feed, and it is the second answer a run's "+N new" counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upserted {
    /// A new object.
    Created,
    /// Folded into one that was already there, and it changed.
    Merged,
    /// Already there and already said everything this contribution says. The
    /// common case on a re-poll.
    Unchanged,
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
            fetched_at: from_dt(row.fetched_at),
            topics: row.topics.iter().map(|t| TopicId::new(key_of(t))).collect(),
            sources: row.sources.iter().map(|u| UriId::new(key_of(u))).collect(),
            provenance: row.provenance,
            read: row.read,
            starred: row.starred,
        }
    }

    /// Store an object.
    ///
    /// `extra` is untyped plugin scratch, kept apart from `properties` — which
    /// is the declared, validated surface — because merging them would mean
    /// either validating scratch or not validating properties. It is on
    /// [`Stored`] rather than on `TypedObject` for the same reason: the latter
    /// carries only what the catalog checked, and scratch by definition is not
    /// that.
    ///
    /// It is also not optional. This column was written as a literal `{}` for a
    /// while, which silently discarded every media enclosure a podcast feed
    /// carried — the merge lane put them there, the model declared the field,
    /// the schema defined the column, and the write overwrote it with nothing.
    ///
    /// `Ok(None)` means the key was already present — a duplicate, which is the
    /// expected case rather than an error: two downloaders seeing one story, or
    /// a re-crawl of a page that has not changed.
    ///
    /// A new object is also **sighted** from `about.uri` — see [`Self::sight`].
    /// That is a second statement after the `CREATE`, not part of it, so a
    /// crash between the two leaves an object no URI has found. Such an
    /// object is invisible to the per-feed listing and to a URI's deletion,
    /// and nothing else is wrong with it; that is a bounded and inert failure,
    /// where folding the `RELATE` into the `CREATE` would have made the unique
    /// violation — the EXPECTED outcome of most inserts — indistinguishable
    /// from a failed transaction.
    pub async fn insert(
        &self,
        typed: &TypedObject,
        about: &Stored<'_>,
    ) -> Result<Option<ObjectId>> {
        let catalog = self.store.types();
        let (spine, bag) = split(&catalog, typed.kind(), typed.properties());
        let (vector, space) = self.vector_of(&catalog, typed).await;

        let mut res = self
            .store
            .db()
            .query(
                "CREATE object SET
                     kind = $kind, key = $key,
                     fetched_at = $fetched, provenance = $provenance,
                     read = false, starred = false,
                     title = $title, summary = $summary, content = $content,
                     author = $author, url = $url, lang = $lang,
                     published_at = $published, categories = $categories,
                     properties = $properties, property_source = $property_source,
                     extra = $extra, vector = $vector, space = $space
                 RETURN id",
            )
            .bind(("vector", vector))
            .bind(("space", space))
            .bind(("kind", typed.kind().to_string()))
            .bind(("key", about.key.to_string()))
            .bind(("fetched", Datetime::from(chrono::Utc::now())))
            .bind(("provenance", about.provenance.to_vec()))
            .bind(("title", spine.title))
            .bind(("summary", spine.summary))
            .bind(("content", spine.content))
            .bind(("author", spine.author))
            .bind(("url", spine.url))
            .bind(("lang", spine.lang))
            .bind(("published", as_datetime(spine.published_at)))
            .bind(("categories", spine.categories))
            .bind((
                "properties",
                crate::dto::json_to_value(&serde_json::Value::Object(bag)),
            ))
            .bind((
                "property_source",
                crate::dto::json_to_value(
                    &serde_json::to_value(about.property_source).unwrap_or_default(),
                ),
            ))
            .bind((
                "extra",
                crate::dto::json_to_value(&serde_json::to_value(about.extra).unwrap_or_default()),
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

        let row: Option<IdRow> = res.take(0).map_err(|e| db_err("storing an object", e))?;
        let id = row.map(|r| ObjectId::new(key_of(&r.id)));
        if let Some(id) = &id {
            self.sight(about.uri, id).await?;
        }
        Ok(id)
    }

    /// Record that `uri`'s crawl found `object`: the `found` edge.
    ///
    /// Idempotent. The first sighting creates the edge with `first_seen`; a
    /// later one from the same URI only moves `last_seen`. A sighting from a
    /// DIFFERENT URI is a second edge to the same object, which is the whole
    /// reason this is an edge — one story carried by two feeds, one person
    /// named on three sites — and the thing a URI's deletion follows to decide
    /// whether an object goes with it or is still held by someone else.
    ///
    /// Returns whether the edge is NEW — this URI had not found the object
    /// before. A run's "+N new" is that: what the run's URI had not found,
    /// whoever created it. A URI's `object_count` is the number of these
    /// edges, read per read, so nothing has to keep it in step.
    pub async fn sight(&self, uri: &UriId, object: &ObjectId) -> Result<bool> {
        let now = Datetime::from(chrono::Utc::now());
        let mut res = self
            .store
            .db()
            .query(
                "INSERT RELATION INTO found {
                     in: type::record($utb, $uid),
                     out: type::record($otb, $oid),
                     first_seen: $now, last_seen: $now
                 } ON DUPLICATE KEY UPDATE last_seen = $now
                 RETURN first_seen",
            )
            .bind(("utb", table::URI))
            .bind(("uid", uri.0.clone()))
            .bind(("otb", table::OBJECT))
            .bind(("oid", object.0.clone()))
            .bind(("now", now))
            .await
            .map_err(|e| db_err("recording where an object was found", e))?;
        let errors = crate::repo::failures(res.take_errors());
        if !errors.is_empty() {
            return Err(db_err(
                "recording where an object was found",
                crate::repo::failure_message(&errors),
            ));
        }
        #[derive(SurrealValue)]
        struct Seen {
            first_seen: Datetime,
        }
        let rows: Vec<Seen> = res
            .take(0)
            .map_err(|e| db_err("recording where an object was found", e))?;
        // A new edge has `first_seen == now`; a revisited one keeps the first
        // sighting and only `last_seen` moved.
        Ok(rows.first().is_some_and(|r| r.first_seen == now))
    }

    pub async fn get(&self, id: &ObjectId) -> Result<Option<Object>> {
        let catalog = self.store.types();
        let mut res = self
            .store
            .db()
            .query(format!(
                "{SELECT_OBJECT} {OMIT_OBJECT} FROM type::record($tb, $id)"
            ))
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching an object", e))?;
        let row: Option<ObjectRow> = res.take(0).map_err(|e| db_err("fetching an object", e))?;
        Ok(row.map(|r| self.to_object(&catalog, r)))
    }

    /// One page of objects, newest first.
    ///
    /// **The `ORDER BY` ends in `id` on purpose.** Without a unique tiebreak the
    /// order is not total, and ties are the normal case rather than an edge one:
    /// `merge` stamps every object of a batch with a single `Utc::now()`, and a
    /// feed that publishes no dates leaves `published_at` NONE on all of them,
    /// so a 200-item feed can produce 200 rows that compare exactly equal.
    /// SurrealDB sorts with an unstable sort and applies `START`/`LIMIT`
    /// afterwards, so the tied block is permuted per execution: page 2 repeats
    /// rows from page 1 and drops others, and nothing reports it.
    ///
    /// This is offset paging and still cannot see rows inserted or deleted
    /// between pages — see [`Self::scan_after`], which is what a job that must
    /// visit every object exactly once uses instead.
    pub async fn list(&self, filter: &ObjectFilter) -> Result<Vec<Object>> {
        let catalog = self.store.types();
        let limit = if filter.limit == 0 {
            50
        } else {
            filter.limit.min(1000)
        };

        if let Some(uri) = &filter.uri {
            return self.found_by(uri, filter, limit).await;
        }

        // The WHERE names only the filters the caller gave.
        //
        // It is not one fixed string of `($p = NONE OR …)` guards, which reads
        // well and cannot use an index: SurrealDB's planner only considers
        // indexes when every conjunct is ANDed, and each of those guards is an
        // OR — and a guarded WHERE never touches `object_kind` or the topic
        // edge, so every listing reads the whole table.
        let mut wheres: Vec<&str> = Vec::new();
        if filter.kind.is_some() {
            wheres.push("kind = $kind");
        }
        if filter.topic.is_some() {
            // Filtering on the EDGE, not just on membership. `->tagged->topic`
            // asks whether the tag exists; `->tagged[WHERE score >= $min]` asks
            // how much of the object it is, which is the question a topic
            // listing is actually about.
            if filter.min_topic_score.is_some() {
                wheres.push(
                    "type::record('topic', $topic) IN                      ->tagged[WHERE score >= $min_topic_score]->topic",
                );
            } else {
                wheres.push("type::record('topic', $topic) IN ->tagged->topic");
            }
        }
        if filter.since.is_some() {
            wheres.push("fetched_at >= $since");
        }
        if filter.unread_only {
            wheres.push("read = false");
        }
        if filter.starred_only {
            wheres.push("starred = true");
        }

        let sql = format!(
            "{SELECT_OBJECT} {OMIT_OBJECT} FROM object{}
             ORDER BY published_at DESC, fetched_at DESC, id DESC
             LIMIT $limit START $offset",
            if wheres.is_empty() {
                String::new()
            } else {
                format!(
                    "\n             WHERE {}",
                    wheres.join("\n               AND ")
                )
            }
        );

        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("kind", filter.kind.clone()))
            .bind(("topic", filter.topic.as_ref().map(|t| t.0.clone())))
            .bind((
                "min_topic_score",
                filter.min_topic_score.unwrap_or(0.0).clamp(0.0, 1.0),
            ))
            .bind(("since", filter.since.map(Datetime::from)))
            .bind(("limit", limit as i64))
            .bind(("offset", filter.offset as i64))
            .await
            .map_err(|e| db_err("listing objects", e))?;

        let rows: Vec<ObjectRow> = res.take(0).map_err(|e| db_err("listing objects", e))?;
        Ok(rows
            .into_iter()
            .map(|r| self.to_object(&catalog, r))
            .collect())
    }

    /// One page of what `uri` found, most recently found first.
    ///
    /// Two queries. The first walks the `found` edge's `(in, first_seen)`
    /// index backwards, with every other filter applied to the object at the
    /// far end as it goes, so the page is filled and paged by the database
    /// and the index still drives it — measured with `EXPLAIN`, and pinned by
    /// `a_feed_scoped_listing_uses_the_found_index`. The second fetches those
    /// objects by id, which is a record read each, and puts them back in the
    /// order the edge gave.
    ///
    /// Not one query: `SELECT … FROM object WHERE id IN (SELECT VALUE out FROM
    /// found …)` is a table scan of `object` with the subquery as a
    /// predicate, and `SELECT out.* FROM found` cannot carry the topic and
    /// source projections the row needs.
    async fn found_by(
        &self,
        uri: &UriId,
        filter: &ObjectFilter,
        limit: usize,
    ) -> Result<Vec<Object>> {
        let catalog = self.store.types();

        let mut wheres = vec!["in = type::record('uri', $src)"];
        if filter.kind.is_some() {
            wheres.push("out.kind = $kind");
        }
        if filter.topic.is_some() {
            if filter.min_topic_score.is_some() {
                wheres.push(
                    "type::record('topic', $topic) IN \
                     out->tagged[WHERE score >= $min_topic_score]->topic",
                );
            } else {
                wheres.push("type::record('topic', $topic) IN out->tagged->topic");
            }
        }
        if filter.since.is_some() {
            wheres.push("out.fetched_at >= $since");
        }
        if filter.unread_only {
            wheres.push("out.read = false");
        }
        if filter.starred_only {
            wheres.push("out.starred = true");
        }

        // `out` as the tie-break: every edge a run writes is its own
        // statement, so `first_seen` rarely ties, but a total order is what
        // makes offset paging not repeat a row — see `list`.
        let mut res = self
            .store
            .db()
            .query(format!(
                "SELECT VALUE out FROM found
                 WHERE {}
                 ORDER BY first_seen DESC, out DESC
                 LIMIT $limit START $offset",
                wheres.join("\n                   AND ")
            ))
            .bind(("src", uri.0.clone()))
            .bind(("kind", filter.kind.clone()))
            .bind(("topic", filter.topic.as_ref().map(|t| t.0.clone())))
            .bind((
                "min_topic_score",
                filter.min_topic_score.unwrap_or(0.0).clamp(0.0, 1.0),
            ))
            .bind(("since", filter.since.map(Datetime::from)))
            .bind(("limit", limit as i64))
            .bind(("offset", filter.offset as i64))
            .await
            .map_err(|e| db_err("listing what a uri found", e))?;
        let ids: Vec<RecordId> = res
            .take(0)
            .map_err(|e| db_err("listing what a uri found", e))?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut res = self
            .store
            .db()
            .query(format!("{SELECT_OBJECT} {OMIT_OBJECT} FROM $ids"))
            .bind(("ids", ids.clone()))
            .await
            .map_err(|e| db_err("listing what a uri found", e))?;
        let rows: Vec<ObjectRow> = res
            .take(0)
            .map_err(|e| db_err("listing what a uri found", e))?;

        // Back into the edge's order. `FROM $ids` reads in the order given,
        // but that is an observation and not a promise.
        let position: std::collections::HashMap<String, usize> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (key_of(id), i))
            .collect();
        let mut objects: Vec<(usize, Object)> = rows
            .into_iter()
            .map(|r| {
                let at = position.get(&key_of(&r.id)).copied().unwrap_or(usize::MAX);
                (at, self.to_object(&catalog, r))
            })
            .collect();
        objects.sort_by_key(|(at, _)| *at);
        Ok(objects.into_iter().map(|(_, o)| o).collect())
    }

    /// Page through every object in a stable order, resuming after `after`.
    ///
    /// For maintenance jobs that must visit each object exactly once — `rssa
    /// topic apply` walks the whole table this way.
    ///
    /// **Keyset, not offset.** A unique `ORDER BY` is not enough on its own:
    /// `START 500` means "skip the first 500 rows *as they are now*", and the
    /// engine is inserting rows the whole time a scan is running. One insert
    /// whose id sorts before the cursor shifts every later page by one and an
    /// object is skipped; one deletion, which retention does on a timer, shifts
    /// it the other way and an object is visited twice. Neither leaves a trace —
    /// the job reports having scanned everything.
    pub async fn scan_after(&self, after: Option<&ObjectId>, limit: usize) -> Result<Vec<Object>> {
        let catalog = self.store.types();
        let mut res = self
            .store
            .db()
            // The WHERE only when there is a cursor — see `Runs::since`. An
            // `($p = NONE OR …)` guard is an OR, so the id range scan this
            // paging depends on is not used and every page sorts the largest
            // table in the database from the beginning.
            .query(match after {
                Some(_) => format!(
                    "{SELECT_OBJECT} {OMIT_OBJECT} FROM object
                     WHERE id > type::record('object', $after)
                     ORDER BY id LIMIT $limit"
                ),
                None => {
                    format!("{SELECT_OBJECT} {OMIT_OBJECT} FROM object ORDER BY id LIMIT $limit")
                }
            })
            .bind(("after", after.map(|id| id.0.clone())))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("scanning objects", e))?;
        let rows: Vec<ObjectRow> = res.take(0).map_err(|e| db_err("scanning objects", e))?;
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

    /// Which of these keys are stored, and which URIs found each.
    ///
    /// One `(key, uri)` pair per `found` edge, so a key two URIs found comes
    /// back twice. The URI is what separates two cases that look identical
    /// from a key alone:
    ///
    /// - **The same source saying the same thing again.** A feed polled hourly
    ///   lists the same twenty stories; those are duplicates and dropping them
    ///   is what keeps the steady state cheap.
    /// - **A second source contributing.** An article page fetched because a
    ///   feed linked to it keys the same — and it is not a
    ///   duplicate, it is the other half of the object. Dropping it means the
    ///   page is fetched, parsed and discarded on every run, silently, and the
    ///   merge never happens.
    ///
    /// The assembly's item check needs both answers, and one query gives them.
    pub async fn stored_by(&self, keys: &[String]) -> Result<Vec<(String, UriId)>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        #[derive(SurrealValue)]
        struct Row {
            key: String,
            uris: Vec<RecordId>,
        }

        let mut res = self
            .store
            .db()
            .query("SELECT key, <-found<-uri AS uris FROM object WHERE key IN $keys")
            .bind(("keys", keys.to_vec()))
            .await
            .map_err(|e| db_err("checking for existing objects", e))?;
        let rows: Vec<Row> = res
            .take(0)
            .map_err(|e| db_err("checking for existing objects", e))?;
        Ok(rows
            .into_iter()
            .flat_map(|r| {
                r.uris
                    .iter()
                    .map(|u| (r.key.clone(), UriId::new(key_of(u))))
                    .collect::<Vec<_>>()
            })
            .collect())
    }

    /// Full-text search over the indexed spine, backing `rssa search`.
    ///
    /// This is the payoff of the column bindings, and the only thing that
    /// proves they worked: a property in the flexible bag is stored and
    /// readable but **invisible here**, so an object found by a word in its
    /// title is an object whose `title` binding actually reached the indexed
    /// column.
    ///
    /// `kind` narrows to one type and `topics` to objects carrying any of them,
    /// which is what `--topic 'sports politics'` means. Every conjunct is ANDed,
    /// and that matters: SurrealDB only considers an index when the whole WHERE
    /// is a conjunction, so a single `($topics = [] OR …)` guard would turn this
    /// into a full table scan with the FULLTEXT indexes serving as nothing but a
    /// membership oracle.
    ///
    /// The `title @1@ $q OR summary @2@ $q` disjunction is left as it is: both
    /// sides are index-backed, which is the case the planner's `MultiIndex` path
    /// is for.
    pub async fn search(
        &self,
        query: &str,
        kind: Option<&str>,
        topics: &[TopicId],
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let catalog = self.store.types();

        let mut wheres = vec!["(title @1@ $q OR summary @2@ $q)"];
        if kind.is_some() {
            wheres.push("kind = $kind");
        }
        if !topics.is_empty() {
            wheres.push("->tagged->topic ANYINSIDE $topics");
        }

        let sql = format!(
            "{SELECT_OBJECT}, search::score(1) + search::score(2) AS score {OMIT_OBJECT} FROM object
             WHERE {}
             ORDER BY score DESC, id DESC
             LIMIT $limit",
            wheres.join(" AND ")
        );

        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("q", query.to_string()))
            .bind(("kind", kind.map(str::to_string)))
            .bind((
                "topics",
                topics
                    .iter()
                    .map(|t| RecordId::new(table::TOPIC, t.0.as_str()))
                    .collect::<Vec<_>>(),
            ))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("searching objects", e))?;

        // The derive has no `flatten`, so the projected `score` is split off the
        // row by hand and the remainder is decoded as an ordinary object.
        let rows: Vec<Value> = res.take(0).map_err(|e| db_err("searching objects", e))?;
        let mut hits = Vec::with_capacity(rows.len());
        for row in rows {
            let Value::Object(obj) = row else {
                return Err(Error::store("search returned a non-object row"));
            };
            let mut fields = obj.into_inner();
            let score = fields
                .remove("score")
                .and_then(|v| f64::from_value(v).ok())
                .unwrap_or(0.0);

            let mut rebuilt = surrealdb::types::Object::new();
            for (k, v) in fields {
                rebuilt.insert(k, v);
            }
            let row = ObjectRow::from_value(Value::Object(rebuilt))
                .map_err(|e| db_err("decoding a search result", e))?;
            hits.push(SearchHit {
                object: self.to_object(&catalog, row),
                score,
            });
        }
        Ok(hits)
    }

    /// Mark an object read or starred.
    pub async fn set_flags(
        &self,
        id: &ObjectId,
        read: Option<bool>,
        starred: Option<bool>,
    ) -> Result<Option<Object>> {
        let mut res = self
            .store
            .db()
            .query(
                "UPDATE type::record($tb, $id) MERGE {
                     read:    IF $read    = NONE THEN read    ELSE $read    END,
                     starred: IF $starred = NONE THEN starred ELSE $starred END
                 }",
            )
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .bind(("read", read))
            .bind(("starred", starred))
            .await
            .map_err(|e| db_err("updating an object", e))?;
        let updated: Option<IdRow> = res.take(0).map_err(|e| db_err("updating an object", e))?;
        match updated {
            Some(_) => self.get(id).await,
            None => Ok(None),
        }
    }

    /// Tag an object with a topic.
    ///
    /// `RELATE`, not an array append. The unique index on `(in, out)` is what
    /// makes two people tagging the same object at once settle to one edge
    /// rather than losing a tag, which a read-modify-write from the handler
    /// would; re-tagging is therefore not an error, it is a no-op.
    ///
    /// The topic's existence is checked **inside the same transaction**, not by
    /// the caller beforehand. The API does resolve the topic first, but that is
    /// a round trip earlier: a `DELETE /topics/{id}` landing in between left an
    /// edge pointing at a topic that no longer exists. Reading the topic row
    /// here puts it in this transaction's read set, so the two conflict and one
    /// of them loses, which is the point.
    ///
    /// `automatic` records whether a rule applied the tag or a person did — the
    /// distinction a retagging job needs in order not to undo someone's work.
    /// Tag an object with a topic, to a degree.
    ///
    /// `score` is how much of this object is that topic, 0 to 1. A person
    /// applying a tag means 1.0 — that is an answer, not a guess with a
    /// confidence — and a classifier passes what it thought.
    pub async fn add_topic(
        &self,
        id: &ObjectId,
        topic: &TopicId,
        automatic: bool,
        score: f64,
    ) -> Result<()> {
        let mut res = self
            .store
            .db()
            .query(crate::repo::atomic(
                "LET $t = type::record($ttb, $topic);
                 LET $o = type::record($tb, $id);
                 IF array::len((SELECT VALUE id FROM topic WHERE id = $t)) = 0 {
                     THROW 'no such topic';
                 };
                 IF array::len((SELECT VALUE id FROM tagged WHERE in = $o AND out = $t)) = 0 {
                     RELATE $o->tagged->$t SET automatic = $automatic, score = $score;
                 } ELSE {
                     -- A second opinion on the same pair updates the degree
                     -- rather than being dropped. A classifier re-running on a
                     -- fuller body should be able to say so; the alternative is
                     -- that the first score it ever produced is permanent.
                     UPDATE tagged SET score = $score, automatic = $automatic
                     WHERE in = $o AND out = $t;
                 };",
            ))
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .bind(("ttb", table::TOPIC))
            .bind(("topic", topic.0.clone()))
            .bind(("automatic", automatic))
            .bind(("score", score.clamp(0.0, 1.0)))
            .await
            .map_err(|e| db_err("tagging an object", e))?;

        // Not `check()`: the THROW above is the whole point of the statement,
        // and `check()` would report the transaction wrapper's error instead of
        // the sentence it carries.
        let failures = crate::repo::failures(res.take_errors());
        if !failures.is_empty() {
            return Err(db_err(
                "tagging an object",
                crate::repo::failure_message(&failures),
            ));
        }
        Ok(())
    }

    /// Take one topic off an object. Removing a tag it does not carry is not an
    /// error — the caller asked for a state, and it is already in it.
    pub async fn remove_topic(&self, id: &ObjectId, topic: &TopicId) -> Result<()> {
        self.store
            .db()
            .query(
                "DELETE tagged WHERE in = type::record($tb, $id)
                                 AND out = type::record($ttb, $topic)",
            )
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .bind(("ttb", table::TOPIC))
            .bind(("topic", topic.0.clone()))
            .await
            .map_err(|e| db_err("untagging an object", e))?
            .check()
            .map_err(|e| db_err("untagging an object", e))?;
        Ok(())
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
            .query("SELECT count() AS n FROM object GROUP ALL")
            .await
            .map_err(|e| db_err("counting objects", e))?;
        let row: Option<CountRow> = res.take(0).map_err(|e| db_err("counting objects", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    /// Objects stored since a moment — the numerator of the TUI's per-minute
    /// meter.
    pub async fn count_since(&self, since: chrono::DateTime<chrono::Utc>) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM object WHERE fetched_at >= $since GROUP ALL")
            .bind(("since", Datetime::from(since)))
            .await
            .map_err(|e| db_err("counting recent objects", e))?;
        let row: Option<CountRow> = res
            .take(0)
            .map_err(|e| db_err("counting recent objects", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    /// Remove objects older than a cutoff, for retention policies.
    ///
    /// Deletes in bounded batches rather than one statement.
    ///
    /// A single `DELETE ... RETURN BEFORE` returns the full before-image of
    /// every matched row — titles, summaries, whole article bodies from the
    /// `extract` stage — just to count them. That is fine on a routine sweep of
    /// a few hundred rows and fatal on the first one: someone who runs with
    /// retention off for a year and then enables it matches millions of rows at
    /// once, and the daemon allocates gigabytes to produce a single number. The
    /// sweep interval does not help; it spaces sweeps out, it never bounds one.
    ///
    /// **Edges go with the record.** Deleting an object does not delete the
    /// `tagged` and `link` rows pointing at it, and a relation table's `in`/`out`
    /// are not enforced against a vanished record — so a prune that only deleted
    /// objects would leave edges that traverse to nothing, for ever, with
    /// nothing to find them by. They are deleted in the same transaction.
    /// Store an object, folding it into whatever is already under that key.
    ///
    /// # Why this is not `insert`
    ///
    /// `insert` treats a key collision as a duplicate and returns `Ok(None)` —
    /// right for a re-polled feed listing the same twenty stories, and wrong
    /// for the case this exists to serve: an article page fetched *because* a
    /// feed linked to it. Both fingerprint to the same key, and the page's
    /// contribution is not a duplicate of the feed's, it is the other half of
    /// it.
    ///
    /// A feed knows the publication date, the guid and the categories; the page
    /// knows the full body, the image and the canonical URL. Skipping the
    /// second means keeping whichever arrived first, which on most sites is the
    /// feed's teaser.
    ///
    /// # Nothing is ever lost
    ///
    /// The fold is [`rssa_core::merge::merge_properties`] — the same policy the
    /// merge lane applies within a batch, so two contributions combine the same
    /// way whether they meet in one run or a week apart. It can add a property
    /// or improve one; it cannot remove or empty one.
    ///
    /// Returns the id and what actually happened — see [`Upserted`], and note
    /// that the caller needs all three: a merge that ADDS an author has to be
    /// promoted, and one that changed nothing must not be.
    ///
    /// Returns the object, what happened to it, and whether `about.uri` had
    /// found it before — `true` for a new object, and for one another URI
    /// stored that this one is reaching for the first time.
    pub async fn upsert(
        &self,
        typed: &TypedObject,
        about: &Stored<'_>,
    ) -> Result<(ObjectId, Upserted, bool)> {
        if let Some(id) = self.insert(typed, about).await? {
            return Ok((id, Upserted::Created, true));
        }

        // Lost the race, or genuinely a second contribution. Either way the row
        // is there and the question is what it should now contain.
        let existing = self
            .id_by_key(about.key)
            .await?
            .ok_or_else(|| {
                Error::store(format!(
                    "`{}` collided on insert and then could not be found, which                      means something deleted it in between",
                    about.key
                ))
            })?;
        let current = self.get(&existing).await?.ok_or_else(|| {
            Error::store(format!("`{}` vanished between lookup and read", about.key))
        })?;

        // Found by this URI too, whatever else happens. This is the second
        // feed carrying a story the first already stored, or the article page
        // a feed linked to — the object gains a source, and it is that edge
        // which later keeps it alive when the first URI is deleted.
        let newly_found = self.sight(about.uri, &existing).await?;

        let mut properties = current.properties.clone();
        rssa_core::merge::merge_properties(&mut properties, typed.properties().clone());
        if properties == current.properties {
            // Nothing new. The common case on a re-poll, and worth not writing:
            // an UPDATE here would touch every row of every feed on every hour.
            return Ok((existing, Upserted::Unchanged, newly_found));
        }

        // Provenance follows the values. A property the contribution won
        // takes the contribution's source; one the incumbent kept keeps its
        // own; and one that was rewritten by a contribution with no source
        // has no source, rather than a stale one pointing at a rule that did
        // not write what is there. This column was left out of the UPDATE
        // while nothing wrote sources, and the omission was invisible.
        let mut property_source = current.property_source.clone();
        for (name, value) in &properties {
            if typed.properties().get(name) == Some(value) {
                match about.property_source.get(name) {
                    Some(source) => {
                        property_source.insert(name.clone(), source.clone());
                    }
                    None => {
                        if current.properties.get(name) != Some(value) {
                            property_source.remove(name);
                        }
                    }
                }
            }
        }
        property_source.retain(|name, _| properties.contains_key(name));

        let catalog = self.store.types();
        let merged = catalog
            .object(typed.kind(), properties)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let (spine, bag) = split(&catalog, merged.kind(), merged.properties());
        // The text changed, so the point it sits at did too.
        let (vector, space) = self.vector_of(&catalog, &merged).await;

        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) SET
                     title = $title, summary = $summary, content = $content,
                     author = $author, url = $url, lang = $lang,
                     published_at = $published, categories = $categories,
                     properties = $properties, property_source = $property_source,
                     vector = $vector, space = $space",
            )
            .bind(("tb", table::OBJECT))
            .bind(("id", existing.0.clone()))
            .bind(("vector", vector))
            .bind(("space", space))
            .bind((
                "property_source",
                crate::dto::json_to_value(
                    &serde_json::to_value(&property_source).unwrap_or_default(),
                ),
            ))
            .bind(("title", spine.title))
            .bind(("summary", spine.summary))
            .bind(("content", spine.content))
            .bind(("author", spine.author))
            .bind(("url", spine.url))
            .bind(("lang", spine.lang))
            .bind(("published", as_datetime(spine.published_at)))
            .bind(("categories", spine.categories))
            .bind((
                "properties",
                crate::dto::json_to_value(&serde_json::Value::Object(bag)),
            ))
            .await
            .map_err(|e| db_err("merging into an object", e))?
            .check()
            .map_err(|e| db_err("merging into an object", e))?;

        Ok((existing, Upserted::Merged, newly_found))
    }

    /// The vector an object's text sits at, and the space it is in. `None`
    /// for both when the object has no text or the embedder failed.
    async fn vector_of(
        &self,
        catalog: &Catalog,
        typed: &TypedObject,
    ) -> (Option<Vec<f32>>, Option<String>) {
        let text = rssa_core::classify::text_of(catalog, typed.kind(), typed.properties());
        match self.store.embed_one(&text).await {
            Some(v) => (Some(v), Some(self.store.embedder().space().to_string())),
            None => (None, None),
        }
    }

    /// The `k` stored objects nearest to a vector, best first, with cosine
    /// similarity — the candidate generation step of classification.
    ///
    /// An indexed KNN scan over `object_vector`, filtered to the current
    /// embedder's space so a hash vector is never measured against a
    /// model's, and skipping `exclude` — the object the value came from,
    /// which is trivially near its own text.
    pub async fn nearest(
        &self,
        vector: &[f32],
        k: usize,
        exclude: Option<&ObjectId>,
    ) -> Result<Vec<Candidate>> {
        #[derive(Debug, SurrealValue)]
        struct NearRow {
            id: RecordId,
            kind: String,
            dist: f64,
        }
        if k == 0 {
            return Ok(Vec::new());
        }
        // One more than asked, so excluding the source still yields `k`.
        let want = k + usize::from(exclude.is_some());
        let ef = (want * 8).max(40);
        let excluded = exclude
            .map(|id| RecordId::new(table::OBJECT, id.0.clone()))
            .unwrap_or_else(|| RecordId::new(table::OBJECT, "-"));
        let mut res = self
            .store
            .db()
            .query(format!(
                "SELECT id, kind, vector::distance::knn() AS dist FROM object
                 WHERE vector <|{want},{ef}|> $v AND space = $space AND id != $excluded"
            ))
            .bind(("v", vector.to_vec()))
            .bind(("space", self.store.embedder().space().to_string()))
            .bind(("excluded", excluded))
            .await
            .map_err(|e| db_err("finding the nearest objects", e))?;
        let rows: Vec<NearRow> = res
            .take(0)
            .map_err(|e| db_err("finding the nearest objects", e))?;
        Ok(rows
            .into_iter()
            .take(k)
            .map(|r| Candidate {
                object: ObjectId::new(key_of(&r.id)),
                kind: r.kind,
                score: (1.0 - r.dist as f32).clamp(0.0, 1.0),
            })
            .collect())
    }

    /// Re-embed one object in the current space. `None` records that the
    /// object has no text to embed, so a reindex does not ask again.
    pub async fn set_vector(&self, id: &ObjectId, vector: Option<&[f32]>) -> Result<()> {
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) SET vector = $vector, space = $space")
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .bind(("vector", vector.map(|v| v.to_vec())))
            .bind(("space", self.store.embedder().space().to_string()))
            .await
            .map_err(|e| db_err("setting an object's vector", e))?
            .check()
            .map_err(|e| db_err("setting an object's vector", e))?;
        Ok(())
    }

    /// Objects with no vector in the current space: never embedded, or
    /// embedded by another embedder. What a reindex works through.
    pub async fn unembedded(&self, limit: usize) -> Result<Vec<Object>> {
        let catalog = self.store.types();
        let mut res = self
            .store
            .db()
            .query(format!(
                "{SELECT_OBJECT} {OMIT_OBJECT} FROM object WHERE space != $space
                 ORDER BY id LIMIT $limit"
            ))
            .bind(("space", self.store.embedder().space().to_string()))
            .bind(("limit", limit as i64))
            .await
            .map_err(|e| db_err("listing unembedded objects", e))?;
        let rows: Vec<ObjectRow> = res
            .take(0)
            .map_err(|e| db_err("listing unembedded objects", e))?;
        Ok(rows
            .into_iter()
            .map(|r| self.to_object(&catalog, r))
            .collect())
    }

    pub async fn count_unembedded(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM object WHERE space != $space GROUP ALL")
            .bind(("space", self.store.embedder().space().to_string()))
            .await
            .map_err(|e| db_err("counting unembedded objects", e))?;
        let row: Option<CountRow> = res
            .take(0)
            .map_err(|e| db_err("counting unembedded objects", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    /// Delete one object and every edge touching it.
    ///
    /// Both directions, and every edge TABLE. A `RELATION` is not cascaded by
    /// SurrealDB, so an edge left behind points at a record that no longer
    /// exists — which the graph says cannot happen. This said "every edge
    /// touching it" while deleting only `link`; the list is now
    /// `repo::OBJECT_EDGES`, which a guard checks against the schema.
    pub async fn delete(&self, id: &ObjectId) -> Result<()> {
        self.store
            .db()
            .query(crate::repo::atomic(&format!(
                "{edges}
                 DELETE type::record($tb, $id);",
                edges = crate::repo::edges_touching_one("type::record($tb, $id)"),
            )))
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("deleting an object", e))?
            .check()
            .map_err(|e| db_err("deleting an object", e))?;
        Ok(())
    }

    pub async fn prune_before(&self, cutoff: chrono::DateTime<chrono::Utc>) -> Result<u64> {
        /// Rows per statement. Large enough that a routine sweep is one round
        /// trip, small enough that a huge backlog is many cheap ones.
        const BATCH: usize = 1_000;

        let mut removed = 0u64;

        loop {
            let mut res = self
                .store
                .db()
                .query(
                    // No ORDER BY, deliberately — see the paging guard's
                    // exemption list. This is a delete loop, not a page: the
                    // rows it reads are the rows it deletes, so the next
                    // iteration runs against a table that no longer contains
                    // them and a tie can never hide a row. An `ORDER BY` here
                    // costs the whole point of the batching: SurrealDB can only
                    // cancel on LIMIT when the statement has no ordering it
                    // cannot serve from an index, so every batch would scan and
                    // sort every remaining matching row — turning a linear
                    // sweep of two million objects into a quadratic one.
                    //
                    // An object something still links to is HELD, whatever
                    // its age: a person promoted sixty days ago and named in
                    // yesterday's article. Pruning them by `fetched_at` left
                    // the article with a byline and nobody behind it — the
                    // state the cascades were written to prevent. Once the
                    // last article naming them is pruned, the next sweep takes
                    // them. The same rule as `repo::sweep_unheld`, on the
                    // retention path.
                    "SELECT VALUE id FROM object
                     WHERE fetched_at < $cutoff AND starred = false
                       AND array::len(<-link) = 0
                     LIMIT $limit",
                )
                .bind(("cutoff", Datetime::from(cutoff)))
                .bind(("limit", BATCH as i64))
                .await
                .map_err(|e| db_err("finding objects to prune", e))?;

            let ids: Vec<RecordId> = res
                .take(0)
                .map_err(|e| db_err("finding objects to prune", e))?;
            if ids.is_empty() {
                break;
            }
            let found = ids.len();

            // The edges go with the objects — every `found` edge included, so
            // each URI's derived `object_count` is right the moment the
            // transaction commits. There used to be a decrement per URI here,
            // for a counter column that three writers maintained and could
            // not keep in agreement.
            self.store
                .db()
                .query(crate::repo::atomic(&format!(
                    "{edges}
                     DELETE object WHERE id IN $ids;",
                    edges = crate::repo::edges_touching_each("$ids"),
                )))
                .bind(("ids", ids))
                .await
                .map_err(|e| db_err("pruning objects", e))?
                .check()
                .map_err(|e| db_err("pruning objects", e))?;

            removed += found as u64;

            // A short final batch means there was nothing more to match.
            if found < BATCH {
                break;
            }
        }

        Ok(removed)
    }
}
