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

        for item in &batch.items {
            // The unique fingerprint index is the last line of defence: the
            // `dedupe` stage removes what it can see, but two runs of the same
            // source can race, and only the database can settle that.
            match self.store.items().insert(item).await {
                Ok(Some(_)) => report.exported += 1,
                Ok(None) => report.duplicates += 1,
                Err(e) => {
                    tracing::warn!(fingerprint = %item.fingerprint, "storing an item failed: {e}");
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }

        // Reported only if NOTHING landed. A batch that stored most of itself
        // is a partial success, and saying so keeps `stats.stored` true; the
        // failures are in the log with the fingerprints that hit them.
        match first_error {
            Some(e) if report.exported == 0 && report.duplicates == 0 => Err(e),
            Some(e) => {
                tracing::warn!(
                    stored = report.exported,
                    of = batch.items.len(),
                    "part of a batch could not be stored: {e}"
                );
                Ok(report)
            }
            None => Ok(report),
        }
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
    }

    /// What a batch stored is reported even when part of it did not.
    ///
    /// The loop used to `?` on the first failure: the items already written
    /// stayed written, their count was thrown away, and the run was recorded
    /// `Failed` with `stored = 0` while the rest of the batch was never
    /// attempted. Nothing retries a batch, so those items were simply lost.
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
