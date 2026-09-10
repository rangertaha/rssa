//! Mappings: what each value an item carried was taken to mean.
//!
//! # One table, three jobs
//!
//! A `mapping` row is written the first time a value is seen on a URI —
//! `author = "J. Smith"` on this feed — and records what the classifier did
//! with it: linked it to a stored object, made a new one, or left it as a
//! **proposal** with the nearest candidates attached. That makes the table:
//!
//! - **the review queue** — every row with `valid = NONE`, which a person on
//!   the CLI or an agent over MCP works through, naming what each value means;
//! - **the training set** — every reviewed row, with the features the
//!   decision was scored on, which `Classifiers::train` fits the models to;
//! - **the memory** — a second sighting of the same value on the same URI
//!   looks the row up and applies its reviewed answer without a model at all.
//!
//! # Nothing here knows what an article is
//!
//! There is no rule in this file that says a byline is a person. The candidates
//! come from the vector index, the features from `rssa_core::classify`, the
//! kind and relationship to create from the reviewed neighbours' majority, and
//! an untrained model turns every value into a proposal. The only declared
//! knowledge it consults is what a site's author put on an extraction rule
//! (`ExtractRule::target`), and a reviewer can overrule that too.
//!
//! # Writes go through the same doors as everything else
//!
//! A mapping that creates an object calls `Objects::insert` with a
//! `TypedObject`, and one that links calls `Links::relate` with a
//! `ValidEdge`. The classifier cannot write a kind the catalog does not
//! declare or an edge it forbids, for the same reason nothing else can.

use crate::dto::{from_dt, from_opt_dt, json_to_value, key_of, table, value_to_json};
use crate::repo::{db_err, Stored};
use crate::Store;
use rssa_core::classify::{self, CreateFeatures, MapFeatures};
use rssa_core::entity::{Catalog, PropertyValue};
use rssa_core::model::*;
use rssa_core::vector;
use rssa_core::{Error, Result};
use std::collections::BTreeMap;
use surrealdb::types::{Datetime, RecordId, SurrealValue, Value};

#[derive(Debug, Clone, SurrealValue)]
pub struct MappingRow {
    pub id: RecordId,
    pub property: String,
    pub input: String,
    pub key: String,
    pub source_kind: String,
    pub sources: Vec<RecordId>,
    pub count: i64,
    pub domain: Option<RecordId>,
    pub uri: Option<RecordId>,
    pub topics: Value,
    pub decision: String,
    pub candidates: Value,
    pub target: Option<RecordId>,
    pub kind: Option<String>,
    pub relation: Option<String>,
    pub predicted_kind: Option<String>,
    pub predicted_relation: Option<String>,
    pub score: f64,
    pub features: Vec<f64>,
    pub create_features: Vec<f64>,
    pub valid: Option<bool>,
    pub reviewed_at: Option<Datetime>,
    pub created_at: Datetime,
    pub updated_at: Datetime,
    pub space: String,
    pub vector: Vec<f64>,
}

impl From<MappingRow> for Mapping {
    fn from(r: MappingRow) -> Self {
        Mapping {
            id: MappingId::new(key_of(&r.id)),
            property: r.property,
            input: r.input,
            source_kind: r.source_kind,
            sources: r.sources.iter().map(|s| ObjectId::new(key_of(s))).collect(),
            count: r.count.max(0) as u64,
            domain: r.domain.as_ref().map(|d| DomainId::new(key_of(d))),
            uri: r.uri.as_ref().map(|u| UriId::new(key_of(u))),
            topics: decode(r.topics),
            decision: MappingDecision::parse(&r.decision).unwrap_or(MappingDecision::Proposed),
            candidates: decode(r.candidates),
            target: r.target.as_ref().map(|t| ObjectId::new(key_of(t))),
            kind: r.kind,
            relation: r.relation,
            score: r.score as f32,
            valid: r.valid,
            reviewed_at: from_opt_dt(r.reviewed_at),
            created_at: from_dt(r.created_at),
            updated_at: from_dt(r.updated_at),
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(v: Value) -> Vec<T> {
    value_to_json(v)
        .and_then(|j| serde_json::from_value(j).ok())
        .unwrap_or_default()
}

/// Where a value was seen, for the features that ask.
pub struct Scope<'a> {
    pub uri: &'a UriId,
    pub domain: &'a DomainId,
    /// The site's tags, counted as topics the value was seen with.
    pub tags: &'a [String],
    /// The URI's extraction rules, for the targets their authors declared.
    pub rules: &'a [ExtractRule],
}

/// What one object's values came to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Classified {
    /// Left for a reviewer.
    pub proposed: u64,
    /// Linked to an existing object by a trained model.
    pub mapped: u64,
    /// A new object made and linked by a trained model.
    pub created: u64,
    /// Applied from a reviewed row for the same value on the same URI.
    pub remembered: u64,
    /// Values whose decision could not be applied, in words.
    pub refused: Vec<String>,
}

/// A reviewed row near the value being classified.
struct Neighbour {
    key: String,
    domain: Option<String>,
    uri: Option<String>,
    topics: Vec<(String, u32)>,
    target: Option<String>,
    kind: Option<String>,
    relation: Option<String>,
    decision: String,
    valid: bool,
    similarity: f32,
}

enum Outcome {
    Skipped,
    Seen,
    Remembered,
    Mapped,
    Created,
    Proposed,
}

pub struct Mappings<'a> {
    pub(crate) store: &'a Store,
}

impl Mappings<'_> {
    /// Classify every short-string value of a just-stored object.
    ///
    /// Called by the store exporter once the object exists, because a
    /// mapping that links needs both ends to be rows. Never fails the object:
    /// a value that could not be classified is a line in `refused`.
    pub async fn classify(
        &self,
        source: &ObjectId,
        kind: &str,
        properties: &BTreeMap<String, PropertyValue>,
        scope: &Scope<'_>,
    ) -> Classified {
        let mut out = Classified::default();
        let cfg = self.store.classifier_config();
        if !cfg.enabled {
            return out;
        }
        let catalog = self.store.types();

        // A property a declared promotion resolves is not classified: the
        // catalog's author said what it means, deterministically. Remove the
        // declaration and the classifier learns it instead.
        let promoted: Vec<&str> = catalog
            .promotions()
            .into_iter()
            .filter(|p| p.from == kind)
            .map(|p| p.from_property)
            .collect();
        let values = classify::mappable_values(&catalog, kind, properties, &promoted);
        if values.is_empty() {
            return out;
        }

        let mut topics = classify::topics_of(&catalog, kind, properties);
        for tag in scope.tags {
            let k = vector::key(tag);
            if !k.is_empty() && !topics.iter().any(|(n, _)| *n == k) {
                topics.push((k, 1));
            }
        }

        for (property, value) in values {
            match self
                .one(source, kind, &property, &value, scope, &topics, &catalog)
                .await
            {
                Ok(Outcome::Skipped) | Ok(Outcome::Seen) => {}
                Ok(Outcome::Remembered) => out.remembered += 1,
                Ok(Outcome::Mapped) => out.mapped += 1,
                Ok(Outcome::Created) => out.created += 1,
                Ok(Outcome::Proposed) => out.proposed += 1,
                Err(e) => out.refused.push(format!("`{property}` = `{value}`: {e}")),
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn one(
        &self,
        source: &ObjectId,
        source_kind: &str,
        property: &str,
        value: &str,
        scope: &Scope<'_>,
        topics: &[(String, u32)],
        catalog: &Catalog,
    ) -> Result<Outcome> {
        let key = vector::key(value);
        if key.is_empty() {
            return Ok(Outcome::Skipped);
        }

        // The memory: this value, on this URI, seen before. Whatever answer
        // the row holds — a reviewer's, or the classifier's own, until a
        // reviewer says otherwise — applies to this object too. A row the
        // classifier mapped used to link only the first story that carried
        // the value; every later one on the same feed was counted and
        // silently left unlinked.
        if let Some(row) = self.by_scope(scope.uri, property, &key).await? {
            self.touch(&row.id, source).await?;
            if row.valid != Some(false) {
                if let (Some(target), Some(relation), Some(kind)) =
                    (&row.target, &row.relation, &row.kind)
                {
                    let target = ObjectId::new(key_of(target));
                    self.link(catalog, relation, source_kind, source, &target, kind)
                        .await?;
                    return Ok(Outcome::Remembered);
                }
            }
            return Ok(Outcome::Seen);
        }

        let Some(vec) = self.store.embed_one(value).await else {
            return Ok(Outcome::Skipped);
        };
        let cfg = self.store.classifier_config();
        let models = self.store.models();
        let candidates = self
            .store
            .objects()
            .nearest(&vec, cfg.candidates, Some(source))
            .await?;
        let neighbours = self.labelled_near(&vec, cfg.neighbours).await?;
        let rule = rule_target(scope.rules, property);

        let mut row = NewRow {
            property,
            input: value,
            key: &key,
            source_kind,
            source,
            scope,
            topics,
            decision: MappingDecision::Proposed,
            candidates: &candidates,
            target: None,
            kind: None,
            relation: None,
            predicted_kind: None,
            predicted_relation: None,
            score: 0.0,
            features: Vec::new(),
            create_features: Vec::new(),
            vector: &vec,
        };

        // Map: is the nearest stored object what this value means?
        let mut map_relation = None;
        if let Some(best) = candidates.first() {
            let features = map_features(best, &key, &neighbours, scope, topics, rule.as_ref());
            map_relation = relation_for(catalog, source_kind, best, &neighbours, rule.as_ref());
            let x = features.to_vec();
            row.score = models.map.probability(&x);
            row.features = x.clone();
            if let Some(relation) = &map_relation {
                if models.map.accepts(&x, cfg.min_samples) {
                    self.link(
                        catalog,
                        relation,
                        source_kind,
                        source,
                        &best.object,
                        &best.kind,
                    )
                    .await?;
                    row.decision = MappingDecision::Mapped;
                    row.target = Some(best.object.clone());
                    row.kind = Some(best.kind.clone());
                    row.relation = Some(relation.clone());
                    self.create_row(&row).await?;
                    return Ok(Outcome::Mapped);
                }
            }
        }

        // Create: is it a new object of the kind the reviewed neighbours
        // (or the rule) say values like this are?
        if let Some((kind, relation, features)) =
            predict_creation(&neighbours, rule.as_ref(), &key, scope, topics)
        {
            let x = features.to_vec();
            let p = models.create.probability(&x);
            row.predicted_kind = Some(kind.clone());
            row.predicted_relation = Some(relation.clone());
            row.create_features = x.clone();
            if p > row.score {
                row.score = p;
            }
            if models.create.accepts(&x, cfg.min_samples)
                && catalog
                    .edge(&relation, source_kind, &kind, BTreeMap::new())
                    .is_ok()
            {
                let target = self
                    .create_object(catalog, &kind, &relation, value, scope)
                    .await?;
                self.link(catalog, &relation, source_kind, source, &target, &kind)
                    .await?;
                row.decision = MappingDecision::Created;
                row.target = Some(target);
                row.kind = Some(kind);
                row.relation = Some(relation);
                self.create_row(&row).await?;
                return Ok(Outcome::Created);
            }
        }

        // Propose. The predicted kind and relation, if any, ride on the row
        // as the reviewer's suggestion; the target stays empty.
        row.kind = row.predicted_kind.clone();
        row.relation = row.predicted_relation.clone().or(map_relation);
        self.create_row(&row).await?;
        Ok(Outcome::Proposed)
    }

    async fn by_scope(&self, uri: &UriId, property: &str, key: &str) -> Result<Option<MappingRow>> {
        let mut res = self
            .store
            .db()
            .query(
                "SELECT * FROM mapping WHERE uri = type::record($utb, $uri)
                     AND property = $property AND key = $key LIMIT 1",
            )
            .bind(("utb", table::URI))
            .bind(("uri", uri.0.clone()))
            .bind(("property", property.to_string()))
            .bind(("key", key.to_string()))
            .await
            .map_err(|e| db_err("looking up a mapping", e))?;
        let row: Option<MappingRow> = res.take(0).map_err(|e| db_err("looking up a mapping", e))?;
        Ok(row)
    }

    async fn touch(&self, id: &RecordId, source: &ObjectId) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE $id SET count += 1, updated_at = time::now(),
                     sources = array::distinct(array::append(sources, type::record($otb, $source)))",
            )
            .bind(("id", id.clone()))
            .bind(("otb", table::OBJECT))
            .bind(("source", source.0.clone()))
            .await
            .map_err(|e| db_err("recording a sighting", e))?
            .check()
            .map_err(|e| db_err("recording a sighting", e))?;
        Ok(())
    }

    /// The reviewed rows nearest to a vector — the labelled examples.
    async fn labelled_near(&self, vec: &[f32], k: usize) -> Result<Vec<Neighbour>> {
        #[derive(Debug, SurrealValue)]
        struct Row {
            key: String,
            domain: Option<RecordId>,
            uri: Option<RecordId>,
            topics: Value,
            target: Option<RecordId>,
            kind: Option<String>,
            relation: Option<String>,
            decision: String,
            valid: Option<bool>,
            dist: f64,
        }
        if k == 0 {
            return Ok(Vec::new());
        }
        let ef = (k * 8).max(40);
        let mut res = self
            .store
            .db()
            .query(format!(
                "SELECT key, domain, uri, topics, target, kind, relation, decision, valid,
                        vector::distance::knn() AS dist
                 FROM mapping WHERE vector <|{k},{ef}|> $v AND space = $space AND valid != NONE"
            ))
            .bind(("v", vec.to_vec()))
            .bind(("space", self.store.embedder().space().to_string()))
            .await
            .map_err(|e| db_err("finding reviewed mappings", e))?;
        let rows: Vec<Row> = res
            .take(0)
            .map_err(|e| db_err("finding reviewed mappings", e))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let valid = r.valid?;
                let topics: Vec<TopicFreq> = decode(r.topics);
                Some(Neighbour {
                    key: r.key,
                    domain: r.domain.as_ref().map(key_of),
                    uri: r.uri.as_ref().map(key_of),
                    topics: topics.into_iter().map(|t| (t.name, t.freq)).collect(),
                    target: r.target.as_ref().map(key_of),
                    kind: r.kind,
                    relation: r.relation,
                    decision: r.decision,
                    valid,
                    similarity: (1.0 - r.dist as f32).clamp(0.0, 1.0),
                })
            })
            .collect())
    }

    /// Link the source object to the target, through the catalog gate.
    async fn link(
        &self,
        catalog: &Catalog,
        relation: &str,
        from_kind: &str,
        from: &ObjectId,
        to: &ObjectId,
        to_kind: &str,
    ) -> Result<bool> {
        let edge = catalog
            .edge(relation, from_kind, to_kind, BTreeMap::new())
            .map_err(|e| Error::Invalid(e.to_string()))?;
        self.store.links().relate(&edge, from, to).await
    }

    /// Make the object a value names, of `kind`, through the catalog gate.
    ///
    /// The kind must identify itself by exactly one property — the one the
    /// value fills. That is a fact about the catalog, not about any kind.
    async fn create_object(
        &self,
        catalog: &Catalog,
        kind: &str,
        relation: &str,
        value: &str,
        scope: &Scope<'_>,
    ) -> Result<ObjectId> {
        let def = catalog
            .get_type(kind)
            .ok_or_else(|| Error::Invalid(format!("no type called `{kind}`")))?;
        let [identity] = def.identity.as_slice() else {
            return Err(Error::Invalid(format!(
                "`{kind}` does not identify itself by exactly one property, so a \
                 single value cannot become one"
            )));
        };
        let typed = catalog
            .object(
                kind,
                BTreeMap::from([(identity.clone(), PropertyValue::Text(value.to_string()))]),
            )
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let key = typed
            .identity_key(catalog)
            .ok_or_else(|| Error::Invalid(format!("`{kind}` composes no identity key")))?;
        let stored = Stored {
            uri: scope.uri,
            key: &key,
            provenance: &[format!("classified:{relation}")],
            property_source: &BTreeMap::from([(identity.clone(), "classifier".to_string())]),
            extra: &BTreeMap::new(),
        };
        match self.store.objects().insert(&typed, &stored).await? {
            Some(id) => Ok(id),
            None => {
                let id = self.store.objects().id_by_key(&key).await?.ok_or_else(|| {
                    Error::Invalid(format!("`{key}` collided on insert and then vanished"))
                })?;
                self.store.objects().sight(scope.uri, &id).await?;
                Ok(id)
            }
        }
    }

    async fn create_row(&self, row: &NewRow<'_>) -> Result<MappingId> {
        #[derive(Debug, SurrealValue)]
        struct IdRow {
            id: RecordId,
        }
        let topics: Vec<TopicFreq> = row
            .topics
            .iter()
            .map(|(name, freq)| TopicFreq {
                name: name.clone(),
                freq: *freq,
            })
            .collect();
        let mut res = self
            .store
            .db()
            .query(
                "CREATE mapping SET
                     property = $property, input = $input, key = $key,
                     source_kind = $source_kind, sources = [type::record($otb, $source)],
                     count = 1, domain = type::record($dtb, $domain), uri = type::record($utb, $uri),
                     topics = $topics, decision = $decision, candidates = $candidates,
                     target = $target, kind = $kind, relation = $relation,
                     predicted_kind = $predicted_kind, predicted_relation = $predicted_relation,
                     score = $score, features = $features, create_features = $create_features,
                     space = $space, vector = $vector
                 RETURN id",
            )
            .bind(("property", row.property.to_string()))
            .bind(("input", row.input.to_string()))
            .bind(("key", row.key.to_string()))
            .bind(("source_kind", row.source_kind.to_string()))
            .bind(("otb", table::OBJECT))
            .bind(("source", row.source.0.clone()))
            .bind(("dtb", table::DOMAIN))
            .bind(("domain", row.scope.domain.0.clone()))
            .bind(("utb", table::URI))
            .bind(("uri", row.scope.uri.0.clone()))
            .bind((
                "topics",
                json_to_value(&serde_json::to_value(&topics).unwrap_or_default()),
            ))
            .bind(("decision", row.decision.as_str().to_string()))
            .bind((
                "candidates",
                json_to_value(&serde_json::to_value(row.candidates).unwrap_or_default()),
            ))
            .bind((
                "target",
                row.target
                    .as_ref()
                    .map(|t| RecordId::new(table::OBJECT, t.0.clone())),
            ))
            .bind(("kind", row.kind.clone()))
            .bind(("relation", row.relation.clone()))
            .bind(("predicted_kind", row.predicted_kind.clone()))
            .bind(("predicted_relation", row.predicted_relation.clone()))
            .bind(("score", row.score as f64))
            .bind(("features", row.features.clone()))
            .bind(("create_features", row.create_features.clone()))
            .bind(("space", self.store.embedder().space().to_string()))
            .bind(("vector", row.vector.to_vec()))
            .await
            .map_err(|e| db_err("recording a mapping", e))?;
        let ids: Vec<IdRow> = res.take(0).map_err(|e| db_err("recording a mapping", e))?;
        ids.into_iter()
            .next()
            .map(|r| MappingId::new(key_of(&r.id)))
            .ok_or_else(|| Error::store("recording a mapping returned nothing"))
    }

    // ---- reading ---------------------------------------------------------

    pub async fn get(&self, id: &MappingId) -> Result<Option<Mapping>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $id)")
            .bind(("tb", table::MAPPING))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching a mapping", e))?;
        let row: Option<MappingRow> = res.take(0).map_err(|e| db_err("fetching a mapping", e))?;
        Ok(row.map(Mapping::from))
    }

    /// One page of the queue, most recently touched first.
    ///
    /// `status` is `unreviewed`, `valid` or `invalid`; each is one equality
    /// on the `(valid, updated_at)` index rather than an optional filter
    /// folded into an `OR`.
    pub async fn list(&self, filter: &MappingFilter) -> Result<Vec<Mapping>> {
        let mut clauses: Vec<&str> = Vec::new();
        match filter.status.as_deref() {
            Some("unreviewed") => clauses.push("valid = NONE"),
            Some("valid") => clauses.push("valid = true"),
            Some("invalid") => clauses.push("valid = false"),
            Some(other) => {
                return Err(Error::Invalid(format!(
                    "status must be `unreviewed`, `valid` or `invalid`, not `{other}`"
                )))
            }
            None => {}
        }
        if filter.decision.is_some() {
            clauses.push("decision = $decision");
        }
        if filter.property.is_some() {
            clauses.push("property = $property");
        }
        let where_ = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let limit = if filter.limit == 0 { 50 } else { filter.limit };
        let mut res = self
            .store
            .db()
            .query(format!(
                "SELECT * FROM mapping {where_}
                 ORDER BY updated_at DESC, id DESC LIMIT $limit START $offset"
            ))
            .bind(("decision", filter.decision.map(|d| d.as_str().to_string())))
            .bind(("property", filter.property.clone()))
            .bind(("limit", limit as i64))
            .bind(("offset", filter.offset as i64))
            .await
            .map_err(|e| db_err("listing mappings", e))?;
        let rows: Vec<MappingRow> = res.take(0).map_err(|e| db_err("listing mappings", e))?;
        Ok(rows.into_iter().map(Mapping::from).collect())
    }

    /// How many rows are unreviewed, valid and invalid.
    pub async fn counts(&self) -> Result<(u64, u64, u64)> {
        #[derive(Debug, SurrealValue)]
        struct CountRow {
            n: i64,
        }
        let mut res = self
            .store
            .db()
            .query(
                "SELECT count() AS n FROM mapping WHERE valid = NONE GROUP ALL;
                 SELECT count() AS n FROM mapping WHERE valid = true GROUP ALL;
                 SELECT count() AS n FROM mapping WHERE valid = false GROUP ALL;",
            )
            .await
            .map_err(|e| db_err("counting mappings", e))?;
        let mut out = [0u64; 3];
        for (i, slot) in out.iter_mut().enumerate() {
            let row: Option<CountRow> = res.take(i).map_err(|e| db_err("counting mappings", e))?;
            *slot = row.map(|r| r.n.max(0) as u64).unwrap_or(0);
        }
        Ok((out[0], out[1], out[2]))
    }

    /// Every reviewed row, for training.
    pub(crate) async fn reviewed(&self) -> Result<Vec<MappingRow>> {
        let mut res = self
            .store
            .db()
            .query(
                "SELECT * FROM mapping WHERE valid = true;
                 SELECT * FROM mapping WHERE valid = false;",
            )
            .await
            .map_err(|e| db_err("reading reviewed mappings", e))?;
        let mut yes: Vec<MappingRow> = res
            .take(0)
            .map_err(|e| db_err("reading reviewed mappings", e))?;
        let no: Vec<MappingRow> = res
            .take(1)
            .map_err(|e| db_err("reading reviewed mappings", e))?;
        yes.extend(no);
        Ok(yes)
    }

    /// Rows whose vector is in another space, for a reindex.
    pub(crate) async fn unembedded(&self, limit: usize) -> Result<Vec<MappingRow>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM mapping WHERE space != $space ORDER BY id LIMIT $limit")
            .bind(("space", self.store.embedder().space().to_string()))
            .bind(("limit", limit as i64))
            .await
            .map_err(|e| db_err("listing unembedded mappings", e))?;
        let rows: Vec<MappingRow> = res
            .take(0)
            .map_err(|e| db_err("listing unembedded mappings", e))?;
        Ok(rows)
    }

    pub(crate) async fn set_vector(&self, id: &RecordId, vector: &[f32]) -> Result<()> {
        self.store
            .db()
            .query("UPDATE $id SET vector = $vector, space = $space")
            .bind(("id", id.clone()))
            .bind(("vector", vector.to_vec()))
            .bind(("space", self.store.embedder().space().to_string()))
            .await
            .map_err(|e| db_err("setting a mapping's vector", e))?
            .check()
            .map_err(|e| db_err("setting a mapping's vector", e))?;
        Ok(())
    }

    // ---- review ----------------------------------------------------------

    /// Record a reviewer's verdict, and apply it.
    ///
    /// Valid with a `target` links every source object to it; valid with a
    /// `kind` and `relation` and no target creates the object first. Either
    /// way the row ends up holding what the value means, which is what the
    /// memory replays and the trainer learns from. Invalid on a row the
    /// classifier had applied removes the edge it made.
    ///
    /// Refused, not stored, when the verdict cannot be applied: a target whose
    /// kind the catalog allows no relationship to from the source's kind, or
    /// an ambiguous one with no relation named. A row that could not be
    /// applied would only teach the classifier to propose it again.
    pub async fn review(&self, id: &MappingId, review: &Review) -> Result<Mapping> {
        let row = self
            .get(id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("mapping `{id}`")))?;
        let catalog = self.store.types();

        let mut target = row.target.clone();
        let mut kind = row.kind.clone();
        let mut relation = row.relation.clone();
        let mut decision = row.decision;

        if review.valid {
            // A verdict that names something else than what the row holds
            // replaces it: the edges to the old target go, or the reviewer's
            // correction would sit beside the classifier's mistake and the
            // object would carry both.
            // Decide everything before writing anything. The old edges are
            // taken back only once the new answer is known to be applicable;
            // the first version unrelated first and then could refuse the
            // target, leaving the row saying one thing and the objects
            // another.
            enum Plan {
                Map {
                    chosen: ObjectId,
                    kind: String,
                    rel: String,
                },
                Create {
                    kind: String,
                    rel: String,
                    uri: UriId,
                },
                Confirm,
            }
            let plan = match (&review.target, &review.kind) {
                (Some(chosen), _) => {
                    let object = self
                        .store
                        .objects()
                        .get(chosen)
                        .await?
                        .ok_or_else(|| Error::NotFound(format!("object `{chosen}`")))?;
                    let rel = pick_relation(
                        &catalog,
                        &row.source_kind,
                        &object.kind,
                        review.relation.as_deref(),
                    )?;
                    Plan::Map {
                        chosen: chosen.clone(),
                        kind: object.kind,
                        rel,
                    }
                }
                (None, Some(new_kind)) => {
                    let rel = pick_relation(
                        &catalog,
                        &row.source_kind,
                        new_kind,
                        review.relation.as_deref(),
                    )?;
                    let uri = row.uri.clone().ok_or_else(|| {
                        Error::Invalid(
                            "this row's URI is gone, so there is nothing to find the new \
                             object from; name an existing target instead"
                                .into(),
                        )
                    })?;
                    Plan::Create {
                        kind: new_kind.clone(),
                        rel,
                        uri,
                    }
                }
                (None, None) => {
                    if row.target.is_none() || row.relation.is_none() || row.kind.is_none() {
                        return Err(Error::Invalid(
                            "a valid review names what the value means: a `target` object, \
                             or a `kind` and `relation` to create one"
                                .into(),
                        ));
                    }
                    Plan::Confirm
                }
            };

            // A verdict that names something else than what the row holds
            // replaces it: the edges to the old target go, or the reviewer's
            // correction would sit beside the classifier's mistake and the
            // object would carry both.
            let names_another = match &plan {
                Plan::Map { chosen, .. } => row.target.as_ref() != Some(chosen),
                Plan::Create { .. } => true,
                Plan::Confirm => false,
            };
            if names_another {
                if let (Some(old), Some(rel)) = (&row.target, &row.relation) {
                    for source in &row.sources {
                        self.store.links().unrelate(rel, source, old).await?;
                    }
                }
            }

            match plan {
                Plan::Map {
                    chosen,
                    kind: k,
                    rel,
                } => {
                    for source in &row.sources {
                        if *source == chosen {
                            continue;
                        }
                        self.link(&catalog, &rel, &row.source_kind, source, &chosen, &k)
                            .await?;
                    }
                    target = Some(chosen);
                    kind = Some(k);
                    relation = Some(rel);
                    // Picking an existing object is a mapping, whatever the
                    // classifier had done — a `created` that stayed `created`
                    // after the reviewer pointed elsewhere trained the create
                    // model that creating had been right.
                    decision = MappingDecision::Mapped;
                }
                Plan::Create { kind: k, rel, uri } => {
                    let domain = row.domain.clone().unwrap_or_else(|| DomainId::new(""));
                    let scope = Scope {
                        uri: &uri,
                        domain: &domain,
                        tags: &[],
                        rules: &[],
                    };
                    let made = self
                        .create_object(&catalog, &k, &rel, &row.input, &scope)
                        .await?;
                    for source in &row.sources {
                        self.link(&catalog, &rel, &row.source_kind, source, &made, &k)
                            .await?;
                    }
                    target = Some(made);
                    kind = Some(k);
                    relation = Some(rel);
                    decision = MappingDecision::Created;
                }
                Plan::Confirm => {
                    // Re-linking is idempotent and makes the row true for
                    // every source, including one that arrived while the row
                    // was unreviewed.
                    if let (Some(t), Some(rel), Some(k)) = (&row.target, &row.relation, &row.kind) {
                        for source in &row.sources {
                            self.link(&catalog, rel, &row.source_kind, source, t, k)
                                .await?;
                        }
                    }
                }
            }
        } else {
            // The value names nothing, or what the classifier did was wrong:
            // the edges go, and so does the answer. Keeping the target on an
            // invalid row let a later bare `valid` accept it as confirmed
            // while the edge it referred to had already been removed.
            if let (Some(t), Some(rel)) = (&row.target, &row.relation) {
                for source in &row.sources {
                    self.store.links().unrelate(rel, source, t).await?;
                }
            }
            target = None;
            kind = None;
            relation = None;
            decision = MappingDecision::None;
        }

        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) SET
                     valid = $valid, reviewed_at = time::now(), updated_at = time::now(),
                     target = $target, kind = $kind, relation = $relation, decision = $decision",
            )
            .bind(("tb", table::MAPPING))
            .bind(("id", id.0.clone()))
            .bind(("valid", review.valid))
            .bind((
                "target",
                target
                    .as_ref()
                    .map(|t| RecordId::new(table::OBJECT, t.0.clone())),
            ))
            .bind(("kind", kind))
            .bind(("relation", relation))
            .bind(("decision", decision.as_str().to_string()))
            .await
            .map_err(|e| db_err("recording a review", e))?
            .check()
            .map_err(|e| db_err("recording a review", e))?;

        self.get(id)
            .await?
            .ok_or_else(|| Error::store("the reviewed mapping vanished"))
    }
}

/// The values a new row is written from.
struct NewRow<'a> {
    property: &'a str,
    input: &'a str,
    key: &'a str,
    source_kind: &'a str,
    source: &'a ObjectId,
    scope: &'a Scope<'a>,
    topics: &'a [(String, u32)],
    decision: MappingDecision,
    candidates: &'a [Candidate],
    target: Option<ObjectId>,
    kind: Option<String>,
    relation: Option<String>,
    predicted_kind: Option<String>,
    predicted_relation: Option<String>,
    score: f32,
    features: Vec<f32>,
    create_features: Vec<f32>,
    vector: &'a [f32],
}

/// The relationship a review needs: the one named, checked; or the only one
/// the catalog has from the source's kind to the target's; or an error that
/// lists the choices.
fn pick_relation(
    catalog: &Catalog,
    from_kind: &str,
    to_kind: &str,
    named: Option<&str>,
) -> Result<String> {
    let options: Vec<&str> = catalog
        .relations()
        .iter()
        .filter(|r| r.from == from_kind && r.object == to_kind)
        .map(|r| r.name.as_str())
        .collect();
    match named {
        Some(name) => {
            catalog
                .edge(name, from_kind, to_kind, BTreeMap::new())
                .map_err(|e| Error::Invalid(e.to_string()))?;
            Ok(name.to_string())
        }
        None => match options.as_slice() {
            [only] => Ok(only.to_string()),
            [] => Err(Error::Invalid(format!(
                "the catalog has no relationship from `{from_kind}` to `{to_kind}`; declare \
                 one before mapping values to it"
            ))),
            many => Err(Error::Invalid(format!(
                "`{from_kind}` has several relationships to `{to_kind}` — name one with \
                 `relation`: {}",
                many.join(", ")
            ))),
        },
    }
}

/// The target a rule on the URI declares for values of `property`, if any.
fn rule_target(rules: &[ExtractRule], property: &str) -> Option<RuleTarget> {
    for rule in rules {
        if rule.field.as_deref() == Some(property) {
            if let Some(t) = &rule.target {
                return Some(t.clone());
            }
        }
        if let Some(t) = rule_target(&rule.rules, property) {
            return Some(t);
        }
    }
    None
}

fn map_features(
    best: &Candidate,
    key: &str,
    neighbours: &[Neighbour],
    scope: &Scope<'_>,
    topics: &[(String, u32)],
    rule: Option<&RuleTarget>,
) -> MapFeatures {
    let total: f32 = neighbours.iter().map(|n| n.similarity).sum();
    let agree: Vec<&Neighbour> = neighbours
        .iter()
        .filter(|n| n.valid && n.target.as_deref() == Some(best.object.as_str()))
        .collect();
    let disagree: f32 = neighbours
        .iter()
        .filter(|n| !n.valid && n.target.as_deref() == Some(best.object.as_str()))
        .map(|n| n.similarity)
        .sum();
    let agreeing: f32 = agree.iter().map(|n| n.similarity).sum();
    MapFeatures {
        similarity: best.score,
        exact: flag(agree.iter().any(|n| n.key == key)),
        same_domain: flag(
            agree
                .iter()
                .any(|n| n.domain.as_deref() == Some(scope.domain.as_str())),
        ),
        same_uri: flag(
            agree
                .iter()
                .any(|n| n.uri.as_deref() == Some(scope.uri.as_str())),
        ),
        topic_overlap: agree
            .iter()
            .map(|n| classify::topic_overlap(topics, &n.topics))
            .fold(0.0, f32::max),
        vote: if total > 0.0 {
            ((agreeing - disagree) / total).clamp(0.0, 1.0)
        } else {
            0.0
        },
        rule_kind: flag(rule.is_some_and(|r| r.kind == best.kind)),
    }
}

/// Which relationship a mapping to `best` would use: what agreeing reviews
/// used, else what the rule declared, else the only one the catalog has.
fn relation_for(
    catalog: &Catalog,
    source_kind: &str,
    best: &Candidate,
    neighbours: &[Neighbour],
    rule: Option<&RuleTarget>,
) -> Option<String> {
    let mut votes: BTreeMap<&str, usize> = BTreeMap::new();
    for n in neighbours
        .iter()
        .filter(|n| n.valid && n.target.as_deref() == Some(best.object.as_str()))
    {
        if let Some(r) = &n.relation {
            *votes.entry(r).or_default() += 1;
        }
    }
    let voted = votes
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(r, _)| r.to_string());
    let chosen = voted
        .or_else(|| {
            rule.filter(|r| r.kind == best.kind)
                .map(|r| r.relation.clone())
        })
        .or_else(|| pick_relation(catalog, source_kind, &best.kind, None).ok())?;
    catalog
        .edge(&chosen, source_kind, &best.kind, BTreeMap::new())
        .ok()
        .map(|_| chosen)
}

/// The kind and relationship reviewed neighbours say values like this become,
/// with the features saying how far to trust it.
fn predict_creation(
    neighbours: &[Neighbour],
    rule: Option<&RuleTarget>,
    key: &str,
    scope: &Scope<'_>,
    topics: &[(String, u32)],
) -> Option<(String, String, CreateFeatures)> {
    let total: f32 = neighbours.iter().map(|n| n.similarity).sum();
    let mut groups: BTreeMap<(String, String), f32> = BTreeMap::new();
    for n in neighbours
        .iter()
        .filter(|n| n.valid && n.decision == "created")
    {
        if let (Some(k), Some(r)) = (&n.kind, &n.relation) {
            *groups.entry((k.clone(), r.clone())).or_default() += n.similarity;
        }
    }
    let (kind, relation, weight) = match groups.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)) {
        Some(((k, r), w)) => (k, r, w),
        None => {
            let r = rule?;
            (r.kind.clone(), r.relation.clone(), 0.0)
        }
    };
    let group: Vec<&Neighbour> = neighbours
        .iter()
        .filter(|n| {
            n.valid
                && n.decision == "created"
                && n.kind.as_deref() == Some(&kind)
                && n.relation.as_deref() == Some(&relation)
        })
        .collect();
    let features = CreateFeatures {
        vote: if total > 0.0 { weight / total } else { 0.0 },
        exact: flag(group.iter().any(|n| n.key == key)),
        same_domain: flag(
            group
                .iter()
                .any(|n| n.domain.as_deref() == Some(scope.domain.as_str())),
        ),
        same_uri: flag(
            group
                .iter()
                .any(|n| n.uri.as_deref() == Some(scope.uri.as_str())),
        ),
        topic_overlap: group
            .iter()
            .map(|n| classify::topic_overlap(topics, &n.topics))
            .fold(0.0, f32::max),
        rule_kind: flag(rule.is_some_and(|r| r.kind == kind && r.relation == relation)),
    };
    Some((kind, relation, features))
}

fn flag(b: bool) -> f32 {
    if b {
        1.0
    } else {
        0.0
    }
}
