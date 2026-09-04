//! Run bookkeeping.
//!
//! The lanes do the work; this task writes down what happened. It subscribes to
//! the event bus rather than being called from the lanes, which keeps every
//! write to a source's outcome fields in one place — so status, failure count
//! and backoff can never be updated from two directions and disagree.
//!
//! What it maintains:
//!
//! * a `run` record per fetch, opened on `RunStarted` and closed on `RunFinished`
//! * each source's `status`, `last_run`, `last_error` and `item_count`
//! * the exponential backoff that stops a broken feed being hammered

use chrono::Utc;
use rssa_core::bus::{Event, EventBus};
use rssa_core::config::BackoffConfig;
use rssa_core::model::{RunStatus, SourceId};
use rssa_store::Store;
use std::collections::HashMap;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Consume events and persist their consequences until cancelled.
pub async fn run(
    store: Store,
    backoff: BackoffConfig,
    events: EventBus,
    cancel: CancellationToken,
) {
    let mut stream = events.subscribe();
    // Engine run id -> the `run` record it opened.
    let mut open: HashMap<Uuid, String> = HashMap::new();

    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            event = stream.recv() => match event {
                Ok(event) => event,
                // We fell behind. The open-run map may now have entries whose
                // completions we missed, so drop it rather than leaking.
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!("bookkeeper missed {n} event(s); dropping partial run state");
                    open.clear();
                    continue;
                }
                Err(RecvError::Closed) => break,
            },
        };

        match event {
            Event::RunStarted {
                run_id,
                source,
                trigger,
                ..
            } => match store.runs().start(&source, trigger).await {
                Ok(record) => {
                    open.insert(run_id, record);
                }
                Err(e) => tracing::warn!(%source, "could not open a run record: {e}"),
            },

            Event::RunFinished {
                run_id,
                source,
                status,
                stats,
                error,
                ..
            } => {
                if let Some(record) = open.remove(&run_id) {
                    if let Err(e) = store
                        .runs()
                        .finish(&record, status, stats.found, stats.stored, error.clone())
                        .await
                    {
                        tracing::warn!(%source, "could not close a run record: {e}");
                    }
                }

                if let Err(e) =
                    record_outcome(&store, &backoff, &source, status, stats.stored, error).await
                {
                    tracing::warn!(%source, "could not record the run outcome: {e}");
                }
            }

            _ => {}
        }
    }
}

/// Update a source's status, counters and backoff from one run's outcome.
async fn record_outcome(
    store: &Store,
    backoff: &BackoffConfig,
    source: &SourceId,
    status: RunStatus,
    new_items: u64,
    error: Option<String>,
) -> rssa_core::Result<()> {
    match status {
        // A 304 is a success: the feed is healthy, it simply had nothing new.
        RunStatus::Ok | RunStatus::Unchanged => {
            store.sources().record_success(source, new_items).await?;
        }

        RunStatus::Failed => {
            let failures = store
                .sources()
                .record_failure(source, error.as_deref().unwrap_or("unknown error"), None)
                .await?;

            // The delay depends on how many times it has failed, which is only
            // known after the write, so the backoff is applied as a second step.
            let delay = backoff.delay(failures);
            if !delay.is_zero() {
                let until = Utc::now() + chrono::Duration::from_std(delay).unwrap_or_default();
                store
                    .sources()
                    .record_failure_backoff(source, until)
                    .await?;
                tracing::info!(
                    %source,
                    failures,
                    "backing off for {}",
                    humantime::format_duration(delay)
                );
            }
        }

        // A dropped job is the engine's fault, not the feed's; it must not
        // count against the source or trigger backoff.
        RunStatus::Skipped | RunStatus::Running => {}
    }

    Ok(())
}
