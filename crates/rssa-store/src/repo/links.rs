//! Links: the edges between objects.
//!
//! # Nothing writes an edge except through the catalog
//!
//! [`Links::relate`] takes a [`ValidEdge`], whose only constructor is
//! `Catalog::edge`. An edge whose endpoints the relationship forbids —
//! `authored_by` from a `place` to a `topic` — therefore cannot reach the
//! database, because it cannot be *built*. That is the same move as
//! [`super::objects::Objects::insert`], and for the same reason.
//!
//! **The check has to be here rather than in the schema.** SurrealDB can say
//! "an object", because objects are one table. It cannot say "an object whose
//! kind is `person`", because kinds are rows and a relationship's permitted
//! endpoints are rows too. So the endpoint rule lives in Rust, in exactly one
//! place, and this module is the only thing that may write `link`.

use crate::dto::{key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::entity::{PropertyValue, ValidEdge};
use rssa_core::model::ObjectId;
use rssa_core::Result;
use std::collections::BTreeMap;
use surrealdb::types::{RecordId, SurrealValue, Value};

/// One edge, with both endpoints as record ids.
#[derive(Debug, Clone, SurrealValue)]
pub struct LinkRow {
    pub id: RecordId,
    #[surreal(rename = "in")]
    pub from: RecordId,
    #[surreal(rename = "out")]
    pub to: RecordId,
    pub kind: String,
    pub properties: Value,
}

/// An edge as a caller wants it: endpoints by object id.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub kind: String,
    pub from: ObjectId,
    pub to: ObjectId,
    pub properties: BTreeMap<String, PropertyValue>,
}

pub struct Links<'a> {
    pub(crate) store: &'a Store,
}

impl Links<'_> {
    /// Assert an edge.
    ///
    /// `Ok(false)` means it was already there. Re-running an extractor over the
    /// same article is the expected case, not an error.
    ///
    /// **The unique index on `(in, out, kind)` is what settles it, not a check
    /// here.** An `IF NOT EXISTS { RELATE }` reads well and cannot answer the
    /// question it was written for: two writers both see the edge missing, both
    /// relate, and the statement returns nothing in the "created" case and the
    /// "already there" case alike — so the caller is told a story rather than
    /// an outcome. Letting the index refuse the second one gives a true answer
    /// and needs no transaction. It is the same shape
    /// [`super::objects::Objects::insert`] uses, for the same reason.
    ///
    /// The endpoints are checked in the same statement rather than beforehand:
    /// `link` is `TYPE RELATION IN object OUT object`, which constrains the
    /// *table* but not the existence of the row, so an edge to an object that
    /// retention removed a moment ago would otherwise be written and then
    /// traverse to nothing for ever.
    /// Whether the relationship's cardinality already forbids another edge.
    ///
    /// `published_by` is `ManyToOne`: many articles have one publisher, so an
    /// article may have at most one outgoing edge of that kind. Nothing
    /// enforced that before — five publishers on one article was accepted, and
    /// the only reason it never happened is that promotion writes one.
    ///
    /// Refused rather than replaced. A second, different publisher means the
    /// sources disagree, and quietly overwriting the first hides that; the
    /// caller is the only thing that knows whether the new one is better.
    async fn cardinality_allows(
        &self,
        edge: &ValidEdge,
        from: &ObjectId,
        to: &ObjectId,
    ) -> Result<Option<String>> {
        let catalog = self.store.types();
        let Some(def) = catalog.relation_of(edge.from_kind(), edge.kind()) else {
            return Ok(None);
        };

        if !def.cardinality.many_out() {
            let existing = self.out_of(from).await?;
            if let Some(other) = existing
                .iter()
                .find(|l| l.kind == edge.kind() && &l.to != to)
            {
                return Ok(Some(format!(
                    "`{}` is {} — this object already has a `{}` edge, to {}",
                    edge.kind(),
                    def.cardinality.as_str(),
                    edge.kind(),
                    other.to.as_str()
                )));
            }
        }

        if !def.cardinality.many_in() {
            // Only edges of THIS relationship: a name is unique per owner,
            // so `place.leads` and `person.leads` may both reach one
            // organization, and an edge of the first must not count against
            // the cardinality of the second. `link.kind` is the bare name, so
            // the owner is read off the far end.
            let existing = self.incoming_of(to, edge.kind(), edge.from_kind()).await?;
            if let Some(other) = existing.iter().find(|l| &l.from != from) {
                return Ok(Some(format!(
                    "`{}` is {} — the target already has a `{}` edge, from {}",
                    edge.kind(),
                    def.cardinality.as_str(),
                    edge.kind(),
                    other.from.as_str()
                )));
            }
        }

        Ok(None)
    }

    pub async fn relate(&self, edge: &ValidEdge, from: &ObjectId, to: &ObjectId) -> Result<bool> {
        if let Some(why) = self.cardinality_allows(edge, from, to).await? {
            return Err(rssa_core::Error::Invalid(why));
        }

        let properties =
            crate::dto::json_to_value(&serde_json::to_value(edge.properties()).unwrap_or_default());

        let mut res = self
            .store
            .db()
            .query(crate::repo::atomic(
                "LET $f = type::record($tb, $from);
                 LET $t = type::record($tb, $to);
                 IF array::len((SELECT VALUE id FROM object WHERE id = $f)) = 0 {
                     THROW 'no such object at the start of the edge';
                 };
                 IF array::len((SELECT VALUE id FROM object WHERE id = $t)) = 0 {
                     THROW 'no such object at the end of the edge';
                 };
                 RELATE $f->link->$t SET kind = $kind, properties = $properties;",
            ))
            .bind(("tb", table::OBJECT))
            .bind(("from", from.0.clone()))
            .bind(("to", to.0.clone()))
            .bind(("kind", edge.kind().to_string()))
            .bind(("properties", properties))
            .await
            .map_err(|e| db_err("relating two objects", e))?;

        // Not `check()`, which reports whichever of a failed transaction's
        // several errors it happens to find first. The question here needs ALL
        // of them: an edge that already exists shows up as a unique violation
        // on one statement while the surrounding wrappers say nothing useful,
        // and a rule that picks one message at random answered "created" for a
        // duplicate about half the time.
        let failures = crate::repo::failures(res.take_errors());
        if failures.iter().any(|m| crate::repo::is_unique_violation(m)) {
            return Ok(false);
        }
        if !failures.is_empty() {
            return Err(db_err(
                "relating two objects",
                crate::repo::failure_message(&failures),
            ));
        }

        Ok(true)
    }

    /// Remove one edge. `Ok(false)` when there was none.
    ///
    /// The one way an edge leaves other than with its endpoints: a reviewer
    /// saying a mapping the classifier applied was wrong.
    pub async fn unrelate(&self, kind: &str, from: &ObjectId, to: &ObjectId) -> Result<bool> {
        let mut res = self
            .store
            .db()
            .query(
                "DELETE link WHERE in = type::record($tb, $from)
                     AND out = type::record($tb, $to) AND kind = $kind RETURN BEFORE",
            )
            .bind(("tb", table::OBJECT))
            .bind(("from", from.0.clone()))
            .bind(("to", to.0.clone()))
            .bind(("kind", kind.to_string()))
            .await
            .map_err(|e| db_err("removing an edge", e))?;
        let gone: Vec<LinkRow> = res.take(0).map_err(|e| db_err("removing an edge", e))?;
        Ok(!gone.is_empty())
    }

    /// Every edge, oldest first.
    ///
    /// Paged by id so an export can stream a graph it could not hold in memory,
    /// the same way [`super::objects::Objects::scan_after`] does.
    pub async fn scan_after(&self, after: Option<&str>, limit: usize) -> Result<Vec<Link>> {
        let mut res = self
            .store
            .db()
            // Conditional, not an `($p = NONE OR …)` guard — see
            // `Runs::since` for what that costs.
            .query(match after {
                Some(_) => {
                    "SELECT * FROM link
                     WHERE id > type::record('link', $after)
                     ORDER BY id LIMIT $limit"
                }
                None => "SELECT * FROM link ORDER BY id LIMIT $limit",
            })
            .bind(("after", after.map(str::to_string)))
            .bind(("limit", limit.clamp(1, 1000) as i64))
            .await
            .map_err(|e| db_err("scanning links", e))?;
        let rows: Vec<LinkRow> = res.take(0).map_err(|e| db_err("scanning links", e))?;
        Ok(rows.into_iter().map(to_link).collect())
    }

    /// The edges leading out of one object, for a traversal.
    pub async fn out_of(&self, id: &ObjectId) -> Result<Vec<Link>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM link WHERE in = type::record($tb, $id)")
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("reading an object's edges", e))?;
        let rows: Vec<LinkRow> = res
            .take(0)
            .map_err(|e| db_err("reading an object's edges", e))?;
        Ok(rows.into_iter().map(to_link).collect())
    }

    /// The record id of an edge, so a scan can resume after it.
    /// Edges pointing AT an object.
    ///
    /// The question `orphan-sweep` asks: a promoted `person` whose articles
    /// have all been pruned has no incoming edges left, and is a name nothing
    /// refers to any more.
    pub async fn into_object(&self, id: &ObjectId) -> Result<Vec<Link>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM link WHERE out = type::record($tb, $id)")
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("listing edges into an object", e))?;
        let rows: Vec<LinkRow> = res
            .take(0)
            .map_err(|e| db_err("listing edges into an object", e))?;
        Ok(rows.into_iter().map(to_link).collect())
    }

    /// The edges of one relationship into an object: `kind` from objects of
    /// `from_kind`.
    async fn incoming_of(&self, id: &ObjectId, kind: &str, from_kind: &str) -> Result<Vec<Link>> {
        let mut res = self
            .store
            .db()
            .query(
                "SELECT * FROM link
                 WHERE out = type::record($tb, $id) AND kind = $kind AND in.kind = $from_kind",
            )
            .bind(("tb", table::OBJECT))
            .bind(("id", id.0.clone()))
            .bind(("kind", kind.to_string()))
            .bind(("from_kind", from_kind.to_string()))
            .await
            .map_err(|e| db_err("listing edges into an object", e))?;
        let rows: Vec<LinkRow> = res
            .take(0)
            .map_err(|e| db_err("listing edges into an object", e))?;
        Ok(rows.into_iter().map(to_link).collect())
    }

    pub async fn cursor(&self, link: &Link) -> Result<Option<String>> {
        let mut res = self
            .store
            .db()
            .query(
                "SELECT VALUE id FROM link
                 WHERE in = type::record($tb, $from)
                   AND out = type::record($tb, $to)
                   AND kind = $kind LIMIT 1",
            )
            .bind(("tb", table::OBJECT))
            .bind(("from", link.from.0.clone()))
            .bind(("to", link.to.0.clone()))
            .bind(("kind", link.kind.clone()))
            .await
            .map_err(|e| db_err("locating an edge", e))?;
        let ids: Vec<RecordId> = res.take(0).map_err(|e| db_err("locating an edge", e))?;
        Ok(ids.first().map(key_of))
    }

    pub async fn count(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query("SELECT count() AS n FROM link GROUP ALL")
            .await
            .map_err(|e| db_err("counting links", e))?;
        #[derive(SurrealValue)]
        struct CountRow {
            n: i64,
        }
        let row: Option<CountRow> = res.take(0).map_err(|e| db_err("counting links", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }
}

fn to_link(row: LinkRow) -> Link {
    let properties = match crate::dto::value_to_json(row.properties) {
        Some(serde_json::Value::Object(map)) => map
            .into_iter()
            .filter_map(|(k, v)| Some((k, serde_json::from_value(v).ok()?)))
            .collect(),
        _ => BTreeMap::new(),
    };
    Link {
        kind: row.kind,
        from: ObjectId::new(key_of(&row.from)),
        to: ObjectId::new(key_of(&row.to)),
        properties,
    }
}
