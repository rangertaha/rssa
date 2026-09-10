//! Deterministic promotion: the properties that are really other objects.
//!
//! # What it does
//!
//! An article arrives with `author = "Paul Adams"`. That is a string in a
//! column, and a string is not in the graph: "everything by Paul Adams" is a
//! text search rather than a traversal, and the same byline on a second article
//! is an unrelated string that happens to match. Promotion turns it into a
//! `person` object and an `authored_by` edge — the same person object both
//! times, because the key comes from the name.
//!
//! # Why it is here and not in a pipeline stage
//!
//! The plan puts deterministic entity work in the pipeline, and this is that
//! work — but a `link` is `ENFORCED`, so both endpoints must already be rows.
//! The article becomes a row in the store exporter, at the end of the lane, and
//! not one moment earlier. A stage could only record an intention for something
//! later to carry out, which is this code with a queue in front of it.
//!
//! So it runs from the exporter, immediately after the article's insert
//! succeeds and with the id that insert returned.
//!
//! # Why it is allowed on the crawl's budget
//!
//! The rule the engine is built on is that a pipeline stage may do entity work
//! whose worst-case latency can be STATED. This is bounded by the catalog: one
//! `CREATE` and one `RELATE` per promoting relationship per object, and the
//! default catalog declares two. No network, no model call, no scan — the
//! contrast being `mentions`, which comes out of the article's text and is
//! therefore a job that nothing upstream ever waits on.
//!
//! # What it deliberately does not do
//!
//! **It does not merge.** Two spellings of one byline stay two people. The
//! catalog has `same_as` for claiming they are one, with a confidence and an
//! asserter, and that claim is an inference — a job's work, and reversible by
//! deleting an edge. Promotion only ever says what the page said.
//!
//! **It writes no SurrealQL.** Every write here goes through `Objects` or
//! `Links`, which is what `the_catalog_gate_is_the_only_door.rs` requires and
//! what keeps `TypedObject` and `ValidEdge` the only way in.
//!
//! **It does not split.** `author = "Josh Baker, Sara Obeidat"` becomes one
//! person with a comma in their name, and that is the honest reading: rssa was
//! given one string and does not know whether the comma separates two people or
//! sits inside one name ("Smith, Jr."). Splitting on punctuation invents people.

use crate::Store;
use rssa_core::entity::{Promotion, PropertyValue};
use rssa_core::model::ObjectId;
use rssa_core::Result;
use std::collections::BTreeMap;

/// What one object's promotion produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Promoted {
    /// Objects created that did not exist before.
    pub objects_created: u64,
    /// Values that resolved to an object already in the database — the common
    /// case once a publisher's regulars are known, and the whole point of
    /// keying on identity.
    pub objects_reused: u64,
    /// Edges created.
    pub edges_created: u64,
    /// Edges that already existed, which is what a re-crawl of one article
    /// produces.
    pub edges_existing: u64,
    /// Promotions that could not be carried out, with why. Never fatal: an
    /// article that stored is stored, and losing its byline edge is worth a
    /// warning and not a failed run.
    pub refused: Vec<String>,
}

pub struct Promotions<'a> {
    pub(crate) store: &'a Store,
}

impl Promotions<'_> {
    /// Promote every declared property of one stored object.
    ///
    /// `from` is the id the object's own insert returned, so this is only ever
    /// called for an object that really is a row. Nothing here fails the
    /// caller: every refusal is collected on the report.
    pub async fn apply(
        &self,
        from: &ObjectId,
        kind: &str,
        properties: &BTreeMap<String, PropertyValue>,
        about: &crate::repo::Stored<'_>,
    ) -> Promoted {
        let catalog = self.store.types();
        let mut report = Promoted::default();

        for promotion in catalog.promotions() {
            if promotion.from != kind {
                continue;
            }
            let Some(PropertyValue::Text(value)) = properties.get(promotion.from_property) else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() {
                continue;
            }

            if let Err(e) = self
                .one(from, kind, &promotion, value, about, &mut report)
                .await
            {
                report.refused.push(format!(
                    "{} from `{}` = `{value}`: {e}",
                    promotion.relation, promotion.from_property
                ));
            }
        }

        report
    }

    async fn one(
        &self,
        from: &ObjectId,
        from_kind: &str,
        promotion: &Promotion<'_>,
        value: &str,
        about: &crate::repo::Stored<'_>,
        report: &mut Promoted,
    ) -> Result<()> {
        let catalog = self.store.types();

        // Through the catalog gate, exactly as the article was. A promoted
        // object is not a lesser kind of object and does not get a shortcut
        // past the one door — if `person` gains a required property tomorrow,
        // promotion fails loudly here rather than writing rows that no longer
        // satisfy the type.
        let typed = catalog
            .object(
                promotion.to_kind,
                BTreeMap::from([(
                    promotion.to_property.to_string(),
                    PropertyValue::Text(value.to_string()),
                )]),
            )
            .map_err(|e| rssa_core::Error::Invalid(e.to_string()))?;

        let key = typed.identity_key(&catalog).ok_or_else(|| {
            rssa_core::Error::Invalid(format!(
                "`{}` composes no identity, so a promoted object would have no key",
                promotion.to_kind
            ))
        })?;

        // Found by the article's URI: where the name was SEEN, which is all
        // rssa knows about one lifted out of a byline. A person is not
        // published by the feed that mentioned them, and provenance says so;
        // but the feed did find them, and that edge is what keeps the person
        // when one of the sites naming them is deleted and another still does.
        let stored = crate::repo::Stored {
            uri: about.uri,
            key: &key,
            provenance: &[format!("promoted:{}", promotion.relation)],
            property_source: &BTreeMap::from([(
                promotion.to_property.to_string(),
                format!("promotion:{}", promotion.relation),
            )]),
            extra: &BTreeMap::new(),
        };

        // Create, or find the one already there. The unique index on `key` is
        // what settles a race between two runs promoting the same byline at
        // once — asking first and creating second has a window, and this does
        // not.
        let to = match self.store.objects().insert(&typed, &stored).await? {
            Some(id) => {
                report.objects_created += 1;
                id
            }
            None => {
                report.objects_reused += 1;
                let id = self.store.objects().id_by_key(&key).await?.ok_or_else(|| {
                    rssa_core::Error::Invalid(format!(
                        "`{key}` collided on insert and then could not be \
                             found, which means something deleted it in between"
                    ))
                })?;
                // Reached from this URI too — the second site naming the same
                // writer. Without this edge, deleting the first site would
                // take the person with it while the second still linked to
                // them.
                self.store.objects().sight(about.uri, &id).await?;
                id
            }
        };

        let edge = catalog
            .edge(
                promotion.relation,
                from_kind,
                promotion.to_kind,
                BTreeMap::new(),
            )
            .map_err(|e| rssa_core::Error::Invalid(e.to_string()))?;

        if self.store.links().relate(&edge, from, &to).await? {
            report.edges_created += 1;
        } else {
            report.edges_existing += 1;
        }
        Ok(())
    }
}
