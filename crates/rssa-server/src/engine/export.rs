//! The Exporters lane.
//!
//! Every merged, pipelined batch goes to every enabled exporter. SurrealDB is
//! one of them and has no privileged status.
//!
//! Exporters run concurrently but their failures are isolated: a NATS broker
//! being down must not stop items reaching the database. Only the outcome of
//! the *store* exporter decides whether the run counts as successful, because
//! that is the one whose failure means the item is genuinely lost.

use chrono::Utc;
use rssa_core::bus::{Event, EventBus};
use rssa_core::model::RunStatus;
use rssa_core::plugin::{Batch, Exporter};
use std::sync::Arc;
use tokio::sync::mpsc;

/// One configured exporter and the name it was registered under.
pub struct Named {
    pub name: String,
    pub exporter: Arc<dyn Exporter>,
    /// True for the exporter that owns the primary store.
    pub is_primary: bool,
}

/// Run the exporter lane until its input closes.
///
/// No cancellation token: exporting a batch already fetched, merged and
/// pipelined is work we always want finished, and the lane's exit is its input
/// closing. See [`super::lane`] for what the token arm here used to lose.
pub async fn run(
    exporters: Arc<Vec<Named>>,
    mut input: mpsc::Receiver<Batch>,
    events: EventBus,
    store: rssa_store::Store,
) {
    while let Some(batch) = input.recv().await {
        export_batch(&exporters, &batch, &events, &store).await;
    }

    // Buffering exporters must be given the chance to write out.
    for named in exporters.iter() {
        if let Err(e) = super::lane::guarded(&named.name, named.exporter.flush()).await {
            tracing::warn!(exporter = %named.name, "flush failed: {e}");
        }
    }
}

async fn export_batch(
    exporters: &[Named],
    batch: &Batch,
    events: &EventBus,
    store: &rssa_store::Store,
) {
    let started = std::time::Instant::now();
    let mut stats = batch.stats.clone();
    let mut primary_error: Option<String> = None;
    // Failures of the exporters that are not the primary store. They do not
    // fail the run — the items ARE stored — but they must be reported, or a
    // webhook that has been rejecting every batch for a week looks like a
    // healthy feed. This is the same reasoning `Batch::partial_error` carries
    // for a downloader that failed alongside one that worked; the export lane
    // was the one place that logged the failure and dropped it.
    let mut also_failed: Vec<String> = Vec::new();

    // Each call through `lane::guarded`: an exporter that panicked used to kill
    // this task, and killing it silently stopped the whole engine storing
    // anything — see `lane::guarded` for the cascade.
    let results = futures::future::join_all(exporters.iter().map(|named| async move {
        (
            named,
            super::lane::guarded(&named.name, named.exporter.export(batch)).await,
        )
    }))
    .await;

    for (named, result) in results {
        match result {
            Ok(report) => {
                if named.is_primary {
                    stats.stored = report.exported;
                    stats.duplicates += report.duplicates;
                }
                // A partial success is still a failure for the items it lost,
                // and the run must say so — otherwise `record_success` clears
                // the source's health and the operator never learns that a
                // slice of every batch is being dropped.
                if let Some(failures) = &report.failed {
                    also_failed.push(format!(
                        "{}: {} item(s) refused: {}",
                        named.name, failures.count, failures.first
                    ));
                }
            }
            Err(e) => {
                tracing::warn!(exporter = %named.name, "export failed: {e}");
                if named.is_primary {
                    primary_error = Some(e.to_string());
                } else {
                    also_failed.push(format!("{}: {e}", named.name));
                }
            }
        }
    }

    // Item ids let the TUI prepend new items without refetching the list.
    let mut ids = Vec::new();
    if primary_error.is_none() && stats.stored > 0 {
        for item in &batch.items {
            if let Ok(Some(id)) = store.item_id_by_fingerprint(&item.fingerprint).await {
                ids.push(id);
            }
        }
    }

    if !ids.is_empty() {
        events.publish(Event::ItemsStored {
            run_id: batch.run_id,
            source: batch.source.clone(),
            items: ids,
            at: Utc::now(),
        });
    }

    // A store failure is the run's failure. A downloader that failed while
    // another produced items is not — the items are real and are now stored —
    // but it still has to be reported, or the bookkeeper's `record_success`
    // clears the source's health and the operator never learns that half of
    // every fetch is failing.
    // Both, when both happened, and the SOURCE's fault first.
    //
    // `also_failed` was put ahead of `partial_error` and masked it: the
    // bookkeeper writes this string as the source's `last_error`, so one dead
    // webhook made every feed in the installation report the webhook — and the
    // one feed whose RSS endpoint had actually gone 404 lost the only notice of
    // it. A run-wide fault must not evict a source-specific one.
    let mut notes = Vec::new();
    if let Some(partial) = &batch.partial_error {
        notes.push(partial.clone());
    }
    if !also_failed.is_empty() {
        notes.push(format!("some exporters failed: {}", also_failed.join("; ")));
    }
    let error = primary_error
        .clone()
        .or_else(|| (!notes.is_empty()).then(|| notes.join(" | ")));

    events.publish(Event::RunFinished {
        run_id: batch.run_id,
        source: batch.source.clone(),
        status: if primary_error.is_some() {
            RunStatus::Failed
        } else {
            RunStatus::Ok
        },
        stats,
        elapsed_ms: started.elapsed().as_millis() as u64,
        error,
        // A store failure is ours. Saying that in a comment — which the line
        // below has said all along — did not stop the bookkeeper charging it to
        // the source: a write conflict during a retention sweep marked every
        // feed mid-flight as failing and backed all of them off for minutes,
        // turning a database hiccup into an outage that outlived it. A partial
        // downloader failure alongside stored items is the publisher's.
        fault: if primary_error.is_some() {
            rssa_core::bus::Fault::Ours
        } else {
            rssa_core::bus::Fault::Publisher
        },
        // A store failure is ours, not the publisher's: worth retrying soon.
        transient: true,
        at: Utc::now(),
    });
}
