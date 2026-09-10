//! The SurrealDB exporter — the default destination for items.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::Store;

pub const NAME: &str = "surrealdb";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Exporter,
    version: env!("CARGO_PKG_VERSION"),
    description: "Stores items in the embedded SurrealDB database",
};

pub struct StoreExporter {
    store: Store,
}

impl StoreExporter {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Exporter for StoreExporter {
    async fn export(&self, batch: &Batch) -> Result<ExportReport> {
        let mut report = ExportReport::default();

        // One item's failure does not throw the batch away.
        //
        // The loop used to `?` on the first error, which is worse than it
        // looks: the items already written stayed written, the report carrying
        // their count was dropped, and the run was recorded `Failed` with
        // `stored = 0` — the database and the run record disagreeing — while
        // every item after the failure was never attempted at all. Nothing
        // retries a batch, so on a fast-rotating feed those were gone by the
        // next poll. A write conflict on item three is a thing that happens
        // (the retention sweep contends for the same rows); losing forty-seven
        // stories to it is not.
        let mut first_error: Option<rssa_core::Error> = None;
        let mut failed: u64 = 0;

        let catalog = self.store.types();

        // Where this batch came from, read once: the classifier scopes what
        // it learns by site and URI, and reads the rules the site's author
        // put on the URI for the targets they declared.
        let scope = if self.store.classifier_config().enabled {
            match self.store.uris().get(&batch.uri).await {
                Ok(Some(uri)) => {
                    let tags = match self.store.domains().get(&uri.domain).await {
                        Ok(Some(domain)) => domain.tags,
                        _ => Vec::new(),
                    };
                    Some((uri, tags))
                }
                Ok(None) => None,
                Err(e) => {
                    tracing::warn!("could not read the batch's URI, not classifying: {e}");
                    None
                }
            }
        } else {
            None
        };

        for object in &batch.objects {
            // THE CATALOG GATE. `Catalog::object` is the only constructor of a
            // `TypedObject`, and `Objects::insert` takes nothing else — so a
            // property no type declares cannot reach the database because it
            // cannot be built. It is checked HERE, at the last point anything
            // can be written, rather than in the merge lane: the pipeline is
            // still rewriting properties until this moment, and validating a
            // half-made object would only check a state nothing stores.
            let typed = match catalog.object(&object.kind, object.properties.clone()) {
                Ok(typed) => typed,
                Err(e) => {
                    // Not a storage failure — a rule produced something the type
                    // does not describe. Named as such, because "invalid object"
                    // and "the database is unhappy" send an operator to entirely
                    // different places.
                    tracing::warn!(kind = %object.kind, key = %object.key, "refusing an object: {e}");
                    failed += 1;
                    if first_error.is_none() {
                        first_error = Some(rssa_core::Error::Invalid(e.to_string()));
                    }
                    continue;
                }
            };

            // `upsert`, not `insert`: a key that is already stored is not
            // necessarily a duplicate. The assembly has already dropped what THIS
            // source said before; anything reaching here with a stored key is
            // either a race between two runs of one URI, or a second source
            // contributing to the same object — an article page fetched
            // because a feed linked to it. Skipping the second keeps whichever
            // arrived first, which on most sites is the feed's teaser.
            //
            // The fold is the merge policy, so nothing is lost either way.
            match self
                .store
                .objects()
                .upsert(
                    &typed,
                    &rssa_store::repo::Stored {
                        uri: &batch.uri,
                        key: &object.key,
                        provenance: &object.provenance,
                        property_source: &object.property_source,
                        extra: &object.extra,
                    },
                )
                .await
            {
                Ok((id, outcome, newly_found)) => {
                    use rssa_store::repo::Upserted;
                    // New TO THIS URI, not new to the database. A story the
                    // section feed carries after the main feed stored it is
                    // `Unchanged` for the object and new for the section feed
                    // — it appears in that feed's listing, and it is what the
                    // feed's `object_count` counts, since retention brings
                    // the counter down by exactly the objects the feed found.
                    // Counting only creations left that counter short.
                    if newly_found {
                        report.exported += 1;
                    } else {
                        report.duplicates += 1;
                    }

                    // Nothing changed, so nothing to promote. Skipping this is
                    // the difference between a re-poll costing one read and
                    // costing two lookups and two no-op relates per item.
                    if outcome == Upserted::Unchanged {
                        continue;
                    }

                    // Deterministic promotion, HERE and not in a stage: a
                    // `link` is ENFORCED, so both endpoints must be rows, and
                    // the article becomes one on the line above and not a
                    // moment earlier. See `rssa_store::repo::promote`.
                    //
                    // Only on a real insert. A merge is a second contribution
                    // to an article that was promoted when it was first
                    // stored — doing it again would be two lookups and two
                    // no-op relates per contribution, on the crawl's budget,
                    // to reach the state it is already in.
                    let promoted = self
                        .store
                        .promotions()
                        .apply(
                            &id,
                            &object.kind,
                            &object.properties,
                            &rssa_store::repo::Stored {
                                uri: &batch.uri,
                                key: &object.key,
                                provenance: &object.provenance,
                                property_source: &object.property_source,
                                extra: &object.extra,
                            },
                        )
                        .await;

                    // Logged, never counted as a failure. The article is
                    // stored; a byline that could not be turned into a person
                    // has cost the graph an edge and cost the reader nothing,
                    // and failing the run over it would drive the publisher up
                    // the backoff curve for a catalog problem of ours.
                    for why in &promoted.refused {
                        tracing::warn!(key = %object.key, "a promotion was refused: {why}");
                    }
                    if promoted.edges_created > 0 || promoted.objects_created > 0 {
                        tracing::debug!(
                            key = %object.key,
                            objects = promoted.objects_created,
                            reused = promoted.objects_reused,
                            edges = promoted.edges_created,
                            "promoted"
                        );
                    }

                    // Learned mapping, after promotion: every short-string
                    // value a declared promotion did not resolve is matched
                    // against stored objects and reviewed rows, and either
                    // linked, made into an object, or queued for review.
                    // See `rssa_store::repo::Mappings`. Like promotion,
                    // never a failure of the object.
                    if let Some((uri, tags)) = &scope {
                        let classified = self
                            .store
                            .mappings()
                            .classify(
                                &id,
                                &object.kind,
                                &object.properties,
                                &rssa_store::repo::Scope {
                                    uri: &batch.uri,
                                    domain: &uri.domain,
                                    tags,
                                    rules: &uri.extract_rules,
                                },
                            )
                            .await;
                        for why in &classified.refused {
                            tracing::warn!(key = %object.key, "a mapping was refused: {why}");
                        }
                        if classified.proposed + classified.mapped + classified.created > 0 {
                            tracing::debug!(
                                key = %object.key,
                                proposed = classified.proposed,
                                mapped = classified.mapped,
                                created = classified.created,
                                remembered = classified.remembered,
                                "classified"
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(key = %object.key, "storing an object failed: {e}");
                    failed += 1;
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }

        // Every failure is on the report, whatever else happened.
        //
        // The first version returned `Ok` whenever anything at all had landed
        // — and counted a DUPLICATE as landing, so one item the item check
        // missed could hide forty-nine write conflicts: the run was `Ok` with
        // no error, `record_success` cleared the URI's failure count, and
        // forty-nine stories were lost with nothing but a log line. Whether the
        // run fails is the lane's decision; whether anything failed is this
        // exporter's, and it is now always told.
        if let Some(e) = first_error {
            report.failed = Some(rssa_core::plugin::Failures {
                count: failed,
                first: e.to_string(),
            });

            // Nothing at all was accounted for: the batch is a failure, not a
            // partial one.
            //
            // Duplicates count as accounted for. They are `Ok(None)` — the
            // unique index settling a race between two runs of one URI —
            // and a batch of forty-nine of them plus one write conflict has
            // lost nothing: every item is in the database. Failing it recorded
            // the run `Failed` with `Fault::Ours`, which makes the bookkeeper
            // skip BOTH `record_success` and `record_failure`, so `last_run`
            // never advanced. The one conflict is still reported, on
            // `report.failed`, which is what that field is for.
            if report.exported == 0 && report.duplicates == 0 {
                return Err(e);
            }

            tracing::warn!(
                stored = report.exported,
                failed,
                of = batch.objects.len(),
                "part of a batch could not be stored: {e}"
            );
        }

        Ok(report)
    }
}

pub struct StoreExporterFactory {
    store: Store,
}

impl StoreExporterFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl ExporterFactory for StoreExporterFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Exporter>> {
        Ok(std::sync::Arc::new(StoreExporter::new(self.store.clone())))
    }
}
