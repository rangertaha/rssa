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
