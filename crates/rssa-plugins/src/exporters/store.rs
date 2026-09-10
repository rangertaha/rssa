//! The SurrealDB exporter — the default destination for events.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::repo::Stored;
use rssa_store::Store;

pub const NAME: &str = "surrealdb";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Exporter,
    version: env!("CARGO_PKG_VERSION"),
    description: "Stores events in the embedded SurrealDB database",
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

        // One event's failure does not throw the batch away. The loop used
        // to `?` on the first error: the events already written stayed
        // written, the report carrying their count was dropped, and every
        // event after the failure was never attempted at all. Nothing
        // retries a batch, so on a fast-rotating feed those were gone by the
        // next poll.
        let mut first_error: Option<rssa_core::Error> = None;
        let mut failed: u64 = 0;

        for event in &batch.events {
            match self.store.events().store(event).await {
                // New to this installation. `Seen` and `Modified` are the
                // same story arriving again — a race between two runs of one
                // URI, or a second feed carrying it — and count as duplicates.
                Ok(Stored::Created) => report.exported += 1,
                Ok(_) => report.duplicates += 1,
                Err(e) => {
                    tracing::warn!(url = %event.url, "storing an event failed: {e}");
                    failed += 1;
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }

        // Every failure is on the report, whatever else happened. Duplicates
        // count as accounted for: a batch of forty-nine of them plus one
        // write conflict has lost nothing.
        if let Some(e) = first_error {
            report.failed = Some(rssa_core::plugin::Failures {
                count: failed,
                first: e.to_string(),
            });
            if report.exported == 0 && report.duplicates == 0 {
                return Err(e);
            }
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
