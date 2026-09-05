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

/// How many backoff steps a permanent failure skips.
///
/// With the default 1m base and factor 2, this starts a permanently broken feed
/// at roughly half an hour rather than one minute — still retried, since
/// robots.txt and 404s do get fixed, but not hammered meanwhile.
const PERMANENT_HEAD_START: u32 = 5;

/// Consume events and persist their consequences until cancelled.
pub async fn run(
    store: Store,
    backoff: BackoffConfig,
    events: EventBus,
    lanes_done: CancellationToken,
) {
    let mut stream = events.subscribe();
    // Engine run id -> the `run` record it opened.
    let mut open: HashMap<Uuid, String> = HashMap::new();

    loop {
        // recv FIRST, like the lanes upstream.
        //
        // This is the one task that persists `RunFinished`, and it used to exit
        // on the first poll after cancellation — before the lanes downstream had
        // drained. Their drains then published run completions to a bus nobody
        // was reading, so the run rows stayed `status = running` forever: exactly
        // the defect the drain change set out to fix, still live because this
        // lane was not part of it.
        //
        // On cancel it keeps reading until the bus goes quiet, so the events
        // those drains publish are recorded before it stops.
        let event = tokio::select! {
            biased;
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
            // Not the engine's cancel token: this task must OUTLIVE the lanes
            // it records for. `lanes_done` is cancelled once they have all
            // finished draining, so every completion they published on the way
            // out has been recorded before this stops.
            //
            // A quiet-window guess was tried and could not work: in-flight
            // fetches are deliberately allowed to finish, so the bus falls
            // silent for seconds while a run is still coming.
            _ = lanes_done.cancelled() => {
                drain_remaining(&mut stream, &store, &backoff, &mut open).await;
                break;
            }
        };

        record(&store, &backoff, &mut open, event).await;
    }
}

/// Persist what one event implies.
///
/// Shared by the steady loop and the shutdown drain, so a completion recorded
/// during shutdown gets exactly the treatment a normal one would rather than a
/// second copy that drifts.
async fn record(
    store: &Store,
    backoff: &BackoffConfig,
    open: &mut HashMap<Uuid, String>,
    event: Event,
) {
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
            transient,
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

            if let Err(e) = record_outcome(
                store,
                backoff,
                &source,
                status,
                stats.stored,
                error,
                transient,
            )
            .await
            {
                tracing::warn!(%source, "could not record the run outcome: {e}");
            }
        }

        _ => {}
    }
}

/// Keep recording until the bus has been quiet for a moment.
///
/// The lanes upstream drain after cancellation and publish as they go, so
/// exiting the instant the token fires would discard exactly the completions
/// that matter. A short idle timeout bounds this: it ends when nothing more
/// arrives, not after a fixed wait.
async fn drain_remaining(
    stream: &mut tokio::sync::broadcast::Receiver<Event>,
    store: &Store,
    backoff: &BackoffConfig,
    open: &mut HashMap<Uuid, String>,
) {
    const QUIET: std::time::Duration = std::time::Duration::from_millis(500);
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

    let deadline = std::time::Instant::now() + LIMIT;

    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(QUIET, stream.recv()).await {
            Ok(Ok(event)) => record(store, backoff, open, event).await,
            // Falling behind is the LIKELIEST thing to happen while several
            // lanes drain at once, and the steady loop treats it as "keep
            // going". Treating it as "stop" here discarded every remaining
            // completion in the same burst.
            Ok(Err(RecvError::Lagged(n))) => {
                tracing::warn!("bookkeeper missed {n} event(s) while draining");
                open.clear();
            }
            // The bus closed, or nothing more is coming.
            Err(_) | Ok(Err(RecvError::Closed)) => break,
        }
    }
}

/// Update a source's status, counters and backoff from one run's outcome.
#[allow(clippy::too_many_arguments)]
async fn record_outcome(
    store: &Store,
    backoff: &BackoffConfig,
    source: &SourceId,
    status: RunStatus,
    new_items: u64,
    error: Option<String>,
    transient: bool,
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
            //
            // A permanent failure — a URL robots.txt disallows, a document that
            // is not a feed — will not fix itself in a minute, so it starts
            // further up the curve instead of walking the whole ramp first.
            let effective = if transient {
                failures
            } else {
                failures + PERMANENT_HEAD_START
            };
            let delay = backoff.delay(effective);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn backoff() -> BackoffConfig {
        BackoffConfig {
            base: Duration::from_secs(60),
            max: Duration::from_secs(6 * 3600),
            factor: 2.0,
        }
    }

    #[test]
    fn a_permanent_failure_starts_further_up_the_backoff_curve() {
        let b = backoff();

        // A transient first failure is retried in a minute.
        assert_eq!(b.delay(1), Duration::from_secs(60));

        // A permanent one skips ahead, so an unparseable document or a
        // robots-disallowed URL is not re-requested a minute later.
        let permanent = b.delay(1 + PERMANENT_HEAD_START);
        assert!(
            permanent >= Duration::from_secs(30 * 60),
            "a permanent failure should wait at least half an hour, got {permanent:?}"
        );
        assert!(permanent > b.delay(1));
    }

    #[test]
    fn both_kinds_still_saturate_at_the_configured_maximum() {
        let b = backoff();
        assert_eq!(b.delay(50), b.max);
        assert_eq!(b.delay(50 + PERMANENT_HEAD_START), b.max);
    }
}
