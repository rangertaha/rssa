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
use tokio_util::sync::CancellationToken;

/// One configured exporter and the name it was registered under.
pub struct Named {
    pub name: String,
    pub exporter: Arc<dyn Exporter>,
    /// True for the exporter that owns the primary store.
    pub is_primary: bool,
}

/// Run the exporter lane until its input closes or it is cancelled.
pub async fn run(
    exporters: Arc<Vec<Named>>,
    mut input: mpsc::Receiver<Batch>,
    events: EventBus,
    store: rssa_store::Store,
    cancel: CancellationToken,
) {
    loop {
        // recv first, so a batch already exported-bound is not thrown away by
        // a shutdown that arrived a microsecond later. Items that reached this
        // lane have been fetched, merged and pipelined; dropping them loses
        // work no retry will redo, because their run is already recorded.
        let batch = tokio::select! {
            biased;
            b = input.recv() => match b {
                Some(b) => b,
                None => break,
            },
            _ = cancel.cancelled() => {
                while let Ok(pending) = input.try_recv() {
                    export_batch(&exporters, &pending, &events, &store).await;
                }
                break;
            }
        };

        export_batch(&exporters, &batch, &events, &store).await;
    }

    // Buffering exporters must be given the chance to write out.
    for named in exporters.iter() {
        if let Err(e) = named.exporter.flush().await {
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

    let results = futures::future::join_all(
        exporters
            .iter()
            .map(|named| async move { (named, named.exporter.export(batch).await) }),
    )
    .await;

    for (named, result) in results {
        match result {
            Ok(report) => {
                if named.is_primary {
                    stats.stored = report.exported;
                    stats.duplicates += report.duplicates;
                }
            }
            Err(e) => {
                tracing::warn!(exporter = %named.name, "export failed: {e}");
                if named.is_primary {
                    primary_error = Some(e.to_string());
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
        error: primary_error,
        // A store failure is ours, not the publisher's: worth retrying soon.
        transient: true,
        at: Utc::now(),
    });
}
