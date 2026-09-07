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

        for item in &batch.items {
            // The unique fingerprint index is the last line of defence: the
            // `dedupe` stage removes what it can see, but two runs of the same
            // source can race, and only the database can settle that.
            match self.store.items().insert(item).await {
                Ok(Some(_)) => report.exported += 1,
                Ok(None) => report.duplicates += 1,
                Err(e) => {
                    tracing::warn!(fingerprint = %item.fingerprint, "storing an item failed: {e}");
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
        // — and counted a DUPLICATE as landing, so one item the `dedupe` stage
        // missed could hide forty-nine write conflicts: the run was `Ok` with
        // no error, `record_success` cleared the source's failure count, and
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
            // unique index settling a race between two runs of one source —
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
                of = batch.items.len(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use rssa_core::model::{DomainId, Item, SourceId};

    async fn store() -> Store {
        Store::memory().await.expect("in-memory store")
    }

    fn item(source: &SourceId, fingerprint: &str) -> Item {
        Item {
            id: None,
            source: source.clone(),
            domain: DomainId::new("d1"),
            url: format!("https://example.com/{fingerprint}"),
            guid: None,
            fingerprint: fingerprint.into(),
            title: fingerprint.into(),
            summary: None,
            content: None,
            author: None,
            lang: None,
            published_at: None,
            fetched_at: chrono::Utc::now(),
            categories: Vec::new(),
            topics: Vec::new(),
            media: Vec::new(),
            provenance: Vec::new(),
            read: false,
            starred: false,
            extra: Default::default(),
        }
    }

    /// A store failure in the middle of a batch does not discard the rest.
    #[tokio::test]
    async fn an_item_that_cannot_be_stored_does_not_take_the_batch_with_it() {
        let store = store().await;
        let source = SourceId::new("s1");
        let exporter = StoreExporter::new(store.clone());

        // An item whose source id is not a legal record key: the store refuses
        // it, which is the per-item `Err` the loop used to propagate.
        let mut broken = item(&source, "fp-2");
        broken.source = SourceId::new("");

        let batch = Batch::new(
            uuid::Uuid::new_v4(),
            source.clone(),
            vec![item(&source, "fp-1"), broken, item(&source, "fp-3")],
        );

        let report = exporter.export(&batch).await.expect("a partial report");
        assert_eq!(
            report.exported, 2,
            "the items either side of the failure must be stored and counted"
        );

        let failures = report
            .failed
            .expect("and the failure must be on the report, not only in the log");
        assert_eq!(failures.count, 1);
        assert!(!failures.first.is_empty(), "with a reason to act on");
    }

    /// A duplicate does not hide a failure, even though it does not fail the
    /// batch.
    ///
    /// Both halves matter and they pulled against each other. Returning `Ok`
    /// whenever anything had "landed" let one duplicate disguise forty-nine
    /// write conflicts as a clean success, clearing the source's failure count.
    /// Returning `Err` whenever nothing was newly EXPORTED failed a batch of
    /// forty-nine genuine duplicates plus one conflict — items that are all in
    /// the database — and a run recorded `Failed` with `Fault::Ours` makes the
    /// bookkeeper skip both `record_success` and `record_failure`, so
    /// `last_run` never advances.
    ///
    /// The answer is not in the `Ok`/`Err` boundary at all: the batch succeeds,
    /// and the failure is reported on `report.failed`, which the export lane
    /// folds into the run.
    #[tokio::test]
    async fn a_duplicate_does_not_disguise_a_batch_that_stored_nothing() {
        let store = store().await;
        let source = SourceId::new("s1");
        let exporter = StoreExporter::new(store.clone());

        store
            .items()
            .insert(&item(&source, "fp-1"))
            .await
            .expect("seeding the duplicate");

        let mut broken = item(&source, "fp-2");
        broken.source = SourceId::new("");

        let batch = Batch::new(
            uuid::Uuid::new_v4(),
            source.clone(),
            vec![item(&source, "fp-1"), broken],
        );

        let report = exporter
            .export(&batch)
            .await
            .expect("the duplicate is in the database, so nothing was lost");
        assert_eq!(report.exported, 0);
        assert_eq!(report.duplicates, 1);

        let failures = report
            .failed
            .expect("but the conflict must be reported, or one duplicate hides it");
        assert_eq!(failures.count, 1);
    }

    /// A duplicate is not a failure and must not be reported as one.
    ///
    /// It is `Ok(None)` from `insert` — the unique index settling a race
    /// between two runs of one source — so this pins the counting, not the
    /// error handling. (An earlier version of this test claimed to prove the
    /// short-circuit fix and could not: the pre-fix loop `?`d on `Err`, and a
    /// duplicate never was one, so every assertion here passed against the
    /// code it was written to catch. The test that does bite is above.)
    #[tokio::test]
    async fn a_duplicate_in_the_middle_does_not_cost_the_rest_of_the_batch() {
        let store = store().await;
        let source = SourceId::new("s1");
        let exporter = StoreExporter::new(store.clone());

        // The duplicate is the reachable in-batch failure: two runs of one
        // source racing is what the unique index is there to settle.
        store
            .items()
            .insert(&item(&source, "fp-2"))
            .await
            .expect("seeding the duplicate");

        let batch = Batch::new(
            uuid::Uuid::new_v4(),
            source.clone(),
            vec![
                item(&source, "fp-1"),
                item(&source, "fp-2"),
                item(&source, "fp-3"),
            ],
        );

        let report = exporter.export(&batch).await.expect("a report");
        assert_eq!(report.exported, 2, "the two new items must be stored");
        assert_eq!(report.duplicates, 1);

        // And the item AFTER the failure is really in the database.
        let stored = store
            .items()
            .list(&rssa_store::repo::ItemFilter {
                source: Some(source),
                ..Default::default()
            })
            .await
            .expect("listing");
        assert_eq!(
            stored.len(),
            3,
            "every item the batch could store must be stored: {:?}",
            stored.iter().map(|i| &i.fingerprint).collect::<Vec<_>>()
        );
    }
}
