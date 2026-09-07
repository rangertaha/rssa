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
use rssa_core::bus::{Event, Fault};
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
/// Takes the receiver, not the bus.
///
/// Two reasons, and the second is why it is a parameter rather than something
/// this function makes for itself.
///
/// **It must not hold a sender.** An `EventBus` is one, so holding it kept the
/// sender count above zero for ever and `RecvError::Closed` — the only
/// self-terminating exit — became dead code. A task that can only be stopped by
/// its token then outlives anything that forgets to cancel it: `Server::serve`
/// returning `Err` from `axum::serve` skips `lanes_finished()`, and this task
/// went on running with a `Store` handle and an `open` map whose rows stay
/// `status = running` until retention deletes them.
///
/// **It must subscribe before the lanes start.** A broadcast receiver sees only
/// what is sent after it subscribes, and `subscribe()` on the first poll of a
/// spawned task happens after every lane has been spawned — so a startup
/// catch-up job could publish `RunStarted` into a bus nobody was reading yet,
/// and its `run` row would never be written at all. `Engine::start` subscribes
/// on its own thread of control and hands the receiver over.
pub async fn run(
    store: Store,
    backoff: BackoffConfig,
    mut stream: tokio::sync::broadcast::Receiver<rssa_core::bus::Event>,
    lanes_done: CancellationToken,
) {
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
                    tracing::warn!("bookkeeper missed {n} event(s); closing the runs it was holding");
                    abandon_open_runs(&store, &mut open, n).await;
                    continue;
                }
                // The bus is gone; nothing else is coming for the runs we
                // still hold. Closing them is the same decision as on a lag.
                Err(RecvError::Closed) => {
                    abandon_open_runs(&store, &mut open, 0).await;
                    break;
                }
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
                // The drain has a five-second budget, and a busy daemon can
                // exhaust it with completions still arriving — a few hundred
                // in-flight fetches at two store round-trips each is more than
                // five seconds against a file-backed store. Whatever is left in
                // the map at that point never gets a `RunFinished`, and dropping
                // it here leaves exactly the `status = running, finished_at =
                // NONE` rows that this lane's whole ordering exists to prevent.
                //
                // So the map is emptied deliberately rather than by falling out
                // of scope. Every exit from this task closes what it holds.
                abandon_open_runs(&store, &mut open, 0).await;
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
            fault,
            transient,
            ..
        } => {
            // The handle is dropped only once the row is actually closed.
            //
            // `open.remove` used to run first, so a single failed `finish` — a
            // write conflict with the retention sweep's `DELETE run`, a
            // momentary `ws://` blip — lost the only handle to that row and it
            // stayed `status = running, finished_at = NONE` until retention
            // deleted it a month later, showing in `rssa feed runs` and the TUI
            // as a fetch still in flight. Keeping it means the shutdown path's
            // `abandon_open_runs` closes it as abandoned, which is true and
            // finite, rather than leaving it open for ever.
            if let Some(record) = open.get(&run_id) {
                match store
                    .runs()
                    .finish(record, status, stats.found, stats.stored, error.clone())
                    .await
                {
                    Ok(()) => {
                        open.remove(&run_id);
                    }
                    Err(e) => {
                        tracing::warn!(%source, "could not close a run record: {e}");
                    }
                }
            }

            if let Err(e) = record_outcome(
                store,
                backoff,
                &source,
                status,
                stats.stored,
                error,
                fault,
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
                abandon_open_runs(store, open, n).await;
            }
            // The bus closed, or nothing more is coming.
            Err(_) | Ok(Err(RecvError::Closed)) => break,
        }
    }
}

/// Close every run we are still holding a handle for, because we have lost the
/// ability to close them correctly.
///
/// The bus is lossy by design, so a burst can outrun this task and the
/// `RunFinished` for a run in flight is simply gone. Dropping the handles —
/// which is what `open.clear()` did — leaves those rows at `status = running`
/// with `finished_at = NONE` until retention deletes them a month later. That
/// is the exact failure the shutdown ordering, the drain and `engine::lane`
/// were all written to prevent, reached by a different road.
///
/// `Skipped` is the honest status: the run happened, and we cannot say how it
/// went. It is also the status that costs nothing — the bookkeeper's
/// `record_outcome` ignores it, so no backoff is applied and no failure
/// counted. If the real `RunFinished` arrives afterwards it finds no handle and
/// leaves the row alone, but still updates the SOURCE, so the feed's own health
/// is unaffected by any of this.
async fn abandon_open_runs(store: &Store, open: &mut HashMap<Uuid, String>, missed: u64) {
    if open.is_empty() {
        return;
    }
    for (_, record) in open.drain() {
        if let Err(e) = store
            .runs()
            .finish(
                &record,
                RunStatus::Skipped,
                0,
                0,
                Some(if missed > 0 {
                    format!("the bookkeeper missed {missed} event(s) and lost this run's outcome")
                } else {
                    "the daemon stopped before this run's outcome arrived".to_string()
                }),
            )
            .await
        {
            tracing::warn!("could not close a run whose outcome was missed: {e}");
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
    fault: Fault,
    transient: bool,
) -> rssa_core::Result<()> {
    // A failure of ours is recorded on the run and costs the feed nothing.
    //
    // The source did nothing wrong: a store write conflict, a stage that
    // panicked, a lane that had already gone. Charging it a failure means a
    // longer backoff each time and a `status = error` an operator sees — so a
    // database stutter during a retention sweep used to mark every feed
    // mid-flight as failing and hold all of them off for minutes to hours,
    // long after the stutter was over, with nothing to clear it but time.
    if status == RunStatus::Failed && fault == Fault::Ours {
        tracing::warn!(
            %source,
            "a run failed through no fault of the source: {}",
            error.as_deref().unwrap_or("unknown error")
        );
        return Ok(());
    }

    match status {
        // A 304 is a success: the feed is healthy, it simply had nothing new.
        RunStatus::Ok | RunStatus::Unchanged => {
            // `error` on a successful run is a partial failure: some downloader
            // did not work while another did. The source is healthy enough to
            // keep polling on schedule, so the counters are cleared — but the
            // note is kept, because clearing it too made a half-broken feed
            // indistinguishable from a working one.
            store
                .sources()
                .record_success(source, new_items, error.as_deref())
                .await?;
        }

        RunStatus::Failed => {
            let failures = store
                .sources()
                .record_failure(source, error.as_deref().unwrap_or("unknown error"))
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

    /// A lag must not leave a run row open forever.
    ///
    /// The bus is lossy by design, so the `RunFinished` for a run in flight can
    /// simply be gone. The old handling dropped the handles for every open run,
    /// which meant those rows sat at `status = running, finished_at = NONE`
    /// until retention removed them a month later — the same failure the
    /// shutdown ordering and `engine::lane` exist to prevent, reached by a
    /// different road.
    ///
    /// The lag is forced rather than hoped for: a capacity-1 bus and a
    /// current-thread runtime mean that publishing several events without an
    /// await in between cannot be consumed as it goes.
    #[tokio::test]
    async fn a_lagging_bookkeeper_closes_the_runs_it_can_no_longer_account_for() {
        use rssa_core::bus::{Event, EventBus};
        use rssa_core::model::{SourceId, Trigger};

        let store = rssa_store::Store::memory().await.unwrap();
        let _ = store
            .domains()
            .ensure(
                &rssa_store::repo::DomainKey::of(&url::Url::parse("https://example.com/").unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        let source = store
            .sources()
            .create(
                &rssa_core::model::FetchableUrl::parse("https://example.com/feed.xml").unwrap(),
                vec!["feed".to_string()],
                vec!["@hourly".to_string()],
                None,
                Default::default(),
            )
            .await
            .unwrap();

        let events = EventBus::new(1);
        let lanes_done = CancellationToken::new();
        // Subscribed here, before the spawn, exactly as `Engine::start` does —
        // a broadcast receiver sees only what is sent after it subscribes, and
        // a task's first poll happens after the spawn returns. This test used
        // to spin waiting for the subscription to appear, which is the shape of
        // the race the engine had.
        let stream = events.subscribe();
        let book = tokio::spawn(run(store.clone(), backoff(), stream, lanes_done.clone()));

        while events.subscriber_count() == 0 {
            tokio::task::yield_now().await;
        }

        let run_id = Uuid::new_v4();
        events.publish(Event::RunStarted {
            run_id,
            source: SourceId::new(source.id.as_str()),
            url: source.url.to_string(),
            trigger: Trigger::Manual,
            at: chrono::Utc::now(),
        });

        // Wait until the row exists, which proves the handle is open.
        let started = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let runs = store.runs().recent(None, 10).await.unwrap();
                if let Some(r) = runs.first() {
                    return r.id.clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the bookkeeper opens a run record");

        // Outrun it. No await between these, so nothing is consumed as it goes.
        for _ in 0..8 {
            events.publish(Event::Metrics(Default::default()));
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let runs = store.runs().recent(None, 10).await.unwrap();
                if runs
                    .iter()
                    .any(|r| r.id == started && r.finished_at.is_some())
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(
            "a run whose completion was lost to a lag must be closed, not left \
             at `running` until retention deletes it a month later",
        );

        lanes_done.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), book).await;
    }

    /// A failure of ours must not be charged to the source.
    ///
    /// The bookkeeper is the only writer of source health, and until this
    /// existed it charged every `Failed` run alike — so a store write conflict
    /// during a retention sweep marked every feed mid-flight as failing and
    /// held all of them off for minutes to hours, long after the conflict was
    /// over and with nothing but time to clear it. Both lanes that can fail on
    /// our behalf said so in a comment; neither said it in a way the bookkeeper
    /// could read.
    #[tokio::test]
    async fn a_failure_of_ours_costs_the_source_nothing() {
        use rssa_core::bus::Fault;
        use rssa_core::model::RunStatus;

        let store = rssa_store::Store::memory().await.unwrap();
        let _ = store
            .domains()
            .ensure(
                &rssa_store::repo::DomainKey::of(&url::Url::parse("https://example.com/").unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        let source = store
            .sources()
            .create(
                &rssa_core::model::FetchableUrl::parse("https://example.com/feed.xml").unwrap(),
                vec!["feed".to_string()],
                vec!["@hourly".to_string()],
                None,
                Default::default(),
            )
            .await
            .unwrap();

        record_outcome(
            &store,
            &backoff(),
            &source.id,
            RunStatus::Failed,
            0,
            Some("storage error: write conflict".into()),
            Fault::Ours,
            true,
        )
        .await
        .unwrap();

        let after = store.sources().get(&source.id).await.unwrap().unwrap();
        assert_eq!(after.failure_count, 0, "the source did nothing wrong");
        assert!(
            after.backoff_until.is_none(),
            "and must not be held off for a fault of ours"
        );

        // A publisher's failure still counts, or the backoff machinery is dead.
        record_outcome(
            &store,
            &backoff(),
            &source.id,
            RunStatus::Failed,
            0,
            Some("404".into()),
            Fault::Publisher,
            true,
        )
        .await
        .unwrap();

        let after = store.sources().get(&source.id).await.unwrap().unwrap();
        assert_eq!(after.failure_count, 1);
        assert!(after.backoff_until.is_some());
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
