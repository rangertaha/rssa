//! The Scheduler lane.
//!
//! A source can carry several cron expressions, so the unit of scheduling is a
//! **(source, schedule) pair**, not a source: `-s '@hourly' -s '@daily'` is two
//! entries in one heap, and whichever comes first fires first.
//!
//! The loop is hand-rolled over `croner` rather than delegated to a job-store
//! crate. Owning it is what makes the three requirements cheap: multiple
//! schedules per source, live add and remove without a restart, and a
//! deterministic clock that `tokio::time::pause()` can drive in tests.

use chrono::{DateTime, Utc};
use rssa_core::bus::{Channels, Event, FetchJob, SchedulerCmd};
use rssa_core::config::SchedulerConfig;
use rssa_core::model::{Source, SourceId, Trigger};
use rssa_core::schedule::{jitter_for, Schedule};
use rssa_core::Result;
use rssa_store::Store;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// One timer: a source, one of its schedule expressions, and when it next fires.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// When this timer fires: the schedule's own time plus the source's jitter.
    at: DateTime<Utc>,
    /// The schedule's own time, before jitter — and what the NEXT one is
    /// computed from.
    ///
    /// Keeping both is the whole point. Rescheduling from `at` fed the jittered
    /// time back into the schedule and then added the jitter again, so every
    /// hop grew by one jitter: with the stock 30s jitter, `@every 1m` polled
    /// every 90 seconds, permanently, while `schedule.rs` and
    /// `docs/scheduler.md` both say `@every` is a fixed period from the last
    /// fire. Jitter is meant to be a constant offset that spreads sources
    /// apart, not an addition to everyone's interval.
    base: DateTime<Utc>,
    source: SourceId,
    /// Index into the source's `schedules`, so a source with two identical
    /// expressions still gets two independent timers.
    slot: usize,
}

// Ordered by fire time so `BinaryHeap<Reverse<Entry>>` yields the soonest first.
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.at
            .cmp(&other.at)
            .then_with(|| self.source.cmp(&other.source))
            .then_with(|| self.slot.cmp(&other.slot))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// What the planner keeps for one source: its parsed schedules, and nothing
/// else.
///
/// Deliberately NOT the `Source` record. The planner used to hold an
/// `Arc<Source>` snapshotted at startup and refreshed only when the API said
/// so — but the bookkeeper, which is the sole author of `status`,
/// `failure_count` and `backoff_until`, has no way to tell the scheduler
/// anything. So a feed put into backoff kept being fetched on schedule
/// forever: the backoff was computed, persisted and displayed, and had no
/// effect. Stored ETags went the same way, so scheduled fetches were never
/// conditional.
///
/// Keeping only timing here makes that staleness unexpressible rather than
/// merely fixed. Anything about a source that can change while it is tracked
/// is read from the store at the moment it is needed.
struct Tracked {
    schedules: Vec<Schedule>,
}

/// A timer that has come due: which source, and which of its schedules fired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub source: SourceId,
    pub schedule: String,
}

/// Computes fire times and emits [`FetchJob`]s. Pure with respect to the clock,
/// so its timing behaviour is testable without a database or a network.
pub struct Planner {
    config: SchedulerConfig,
    tracked: HashMap<SourceId, Tracked>,
    heap: BinaryHeap<Reverse<Entry>>,
}

impl Planner {
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            config,
            tracked: HashMap::new(),
            heap: BinaryHeap::new(),
        }
    }

    /// Add or replace a source, planning a timer for each of its schedules.
    ///
    /// Unparseable expressions are skipped with a warning rather than rejected:
    /// one bad expression must not stop a source's other schedules from running.
    pub fn upsert(&mut self, source: &Source, now: DateTime<Utc>) {
        let id = source.id.clone();
        self.remove(&id);

        if !source.enabled {
            return;
        }

        let mut schedules = Vec::new();
        for expr in &source.schedules {
            match Schedule::parse(expr) {
                Ok(s) => schedules.push(s),
                Err(e) => {
                    tracing::warn!(source = %id, expr = %expr, "ignoring an invalid schedule: {e}");
                }
            }
        }
        if schedules.is_empty() {
            return;
        }

        for (slot, schedule) in schedules.iter().enumerate() {
            if let Some((at, base)) = self.next_fire(&id, schedule, now) {
                self.heap.push(Reverse(Entry {
                    at,
                    base,
                    source: id.clone(),
                    slot,
                }));
            }
        }

        self.tracked.insert(id, Tracked { schedules });
    }

    pub fn remove(&mut self, id: &SourceId) {
        if self.tracked.remove(id).is_some() {
            // Stale heap entries are cheaper to skip on pop than to extract here.
            self.heap.retain(|Reverse(e)| &e.source != id);
        }
    }

    pub fn contains(&self, id: &SourceId) -> bool {
        self.tracked.contains_key(id)
    }

    pub fn tracked_count(&self) -> usize {
        self.tracked.len()
    }

    /// When the next timer fires, if any.
    pub fn next_deadline(&self) -> Option<DateTime<Utc>> {
        self.heap.peek().map(|Reverse(e)| e.at)
    }

    /// The next scheduled run of every tracked source, in one pass over the
    /// heap.
    ///
    /// [`next_run_of`](Self::next_run_of) scans the whole heap for one source,
    /// so asking it about every source in turn is quadratic — which is what
    /// persisting `next_run` for a 2000-source daemon used to do, on every
    /// single-source upsert.
    fn next_runs(&self) -> HashMap<SourceId, DateTime<Utc>> {
        let mut earliest: HashMap<SourceId, DateTime<Utc>> = HashMap::new();
        for Reverse(entry) in self.heap.iter() {
            earliest
                .entry(entry.source.clone())
                .and_modify(|at| {
                    if entry.at < *at {
                        *at = entry.at;
                    }
                })
                .or_insert(entry.at);
        }
        earliest
    }

    /// The next scheduled run of a source across all of its schedules — what
    /// `rssa feed list` shows in its NEXT column.
    pub fn next_run_of(&self, id: &SourceId) -> Option<DateTime<Utc>> {
        self.heap
            .iter()
            .filter(|Reverse(e)| &e.source == id)
            .map(|Reverse(e)| e.at)
            .min()
    }

    /// Take every timer due at `now` and reschedule each.
    ///
    /// Returns which timers fired, not what to do about them. Whether a source
    /// is actually fetched depends on its current `enabled`/`backoff_until`,
    /// which the caller reads from the store — see `Tracked` for why this
    /// type refuses to remember them.
    pub fn take_due(&mut self, now: DateTime<Utc>) -> Vec<Due> {
        let mut due = Vec::new();

        while let Some(Reverse(entry)) = self.heap.peek().cloned() {
            if entry.at > now {
                break;
            }
            self.heap.pop();

            let Some(tracked) = self.tracked.get(&entry.source) else {
                continue; // removed while queued
            };
            let Some(schedule) = tracked.schedules.get(entry.slot) else {
                continue; // schedules changed under us
            };
            let expr = schedule.expr().to_string();

            // Reschedule from the planned time, not from `now`, so a late tick
            // does not make every subsequent fire drift later — and from the
            // UNJITTERED time, so the jitter stays an offset instead of being
            // added to the interval again on every hop.
            //
            // Anchoring is a two-step decision, and writing it as
            // `entry.base.max(now - jitter)` did not work: an entry only
            // reaches here when `entry.at <= now`, and `entry.at` is
            // `base + jitter`, so `base <= now - jitter` for every entry that
            // gets this far. The `max` could only ever tie, never win, and
            // every reschedule silently anchored on the wake time. A tick that
            // woke 400ms late — normal, since the previous batch's store reads
            // and writes run first — baked that 400ms into `@every` for good,
            // which is minutes of drift a day, growing without bound.
            //
            // So: anchor on the base, and only if that lands in the past — a
            // daemon that actually stalled — skip the missed occurrences in one
            // step.
            let jitter = self.jitter_of(&entry.source);
            let planned = self.next_fire(&entry.source, schedule, entry.base);
            let next = match planned {
                Some((at, _)) if at <= now => self.next_fire(&entry.source, schedule, now - jitter),
                other => other,
            };
            if let Some((at, base)) = next {
                self.heap.push(Reverse(Entry {
                    at,
                    base,
                    ..entry.clone()
                }));
            }

            due.push(Due {
                source: entry.source.clone(),
                schedule: expr,
            });
        }

        due
    }

    /// This source's stable jitter: the same value every time, derived from its
    /// id, so two feeds on one schedule are spread apart but neither wanders.
    fn jitter_of(&self, id: &SourceId) -> chrono::Duration {
        chrono::Duration::from_std(jitter_for(id.as_str(), self.config.jitter)).unwrap_or_default()
    }

    /// The next fire time and the schedule time it came from.
    ///
    /// Both are returned because the caller needs both: the jittered one to
    /// sleep until, and the plain one to compute the hop after this. Returning
    /// only the jittered time is what let it compound.
    fn next_fire(
        &self,
        id: &SourceId,
        schedule: &Schedule,
        after: DateTime<Utc>,
    ) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let base = schedule.next_after(after)?;
        let at = base.checked_add_signed(self.jitter_of(id))?;
        Some((at, base))
    }
}

/// Run the scheduler until cancelled.
pub async fn run(
    store: Store,
    config: SchedulerConfig,
    channels: Channels,
    mut commands: mpsc::Receiver<SchedulerCmd>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut planner = Planner::new(config.clone());
    let now = Utc::now();

    // Load every source at startup, waiting for the database if we must.
    //
    // This used to be one `?`. A blip on the first read — a `ws://` database
    // still coming up, a write conflict — returned from `run`, and the lane is
    // spawned into a `JoinSet` that nothing drains until shutdown: the process
    // stayed up, `/healthz` answered `ok`, every other lane sat idle, and NO
    // SOURCE WAS EVER FETCHED AGAIN. The dropped command receiver then made
    // `Engine::notify` fail silently, so `POST /feeds/{id}/fetch` went on
    // answering `{"queued": true}` for work nobody would do.
    let sources = match load_sources(&store, &cancel).await {
        Some(sources) => sources,
        // Cancelled while waiting: a clean stop, not a failure.
        None => return Ok(()),
    };
    let mut startup_jobs = Vec::new();
    for source in sources {
        // A source whose schedule elapsed while the daemon was stopped is run
        // once immediately, rather than waiting for the next occurrence — which
        // for an `@daily` feed could be most of a day away.
        if config.catch_up_on_start
            && source.is_runnable(now)
            && source.next_run.is_some_and(|next| next <= now)
        {
            startup_jobs.push(FetchJob::new(
                Arc::new(source.clone()),
                Trigger::Startup,
                None,
            ));
        }

        planner.upsert(&source, now);
    }

    tracing::info!(
        sources = planner.tracked_count(),
        catch_up = startup_jobs.len(),
        "scheduler started"
    );

    for job in startup_jobs {
        dispatch(&channels, job).await;
    }
    persist_next_runs(&store, &planner).await;

    // Sources whose reload failed. Retried on a tick, no more often than
    // `STALE_RETRY_SECS` — see the `Upsert` error arm.
    let mut stale: std::collections::HashSet<SourceId> = std::collections::HashSet::new();
    let mut stale_next_attempt = Utc::now();

    loop {
        let deadline = next_wake(
            planner.next_deadline(),
            (!stale.is_empty()).then_some(stale_next_attempt),
        );

        tokio::select! {
            biased;

            _ = cancel.cancelled() => {
                tracing::info!("scheduler stopping");
                return Ok(());
            }

            command = commands.recv() => {
                match command {
                    Some(cmd) => {
                        handle_command(&store, &mut planner, &channels, &mut stale, cmd).await
                    }
                    None => return Ok(()),
                }
            }

            _ = sleep_until(deadline) => {
                // Rate-limited, and not merely woken for.
                //
                // `STALE_RETRY_SECS` only pulled the DEADLINE forward, while
                // the body ran on every wake: on a busy daemon the planner
                // fires every second or two, so two hundred ids left by a
                // store outage meant four hundred failing reads a minute —
                // sequentially, inside this arm, during which the scheduler
                // services no commands and cannot see cancellation. That is
                // the budget `read_source` declines to sleep in order to
                // protect.
                let now = Utc::now();
                if !stale.is_empty() && now >= stale_next_attempt {
                    stale_next_attempt = now + chrono::Duration::seconds(STALE_RETRY_SECS);
                    retry_stale(&store, &mut planner, &mut stale).await;
                }
                let now = Utc::now();
                // Only the timers that just fired have a new `next_run`.
                let fired = planner.take_due(now);
                let moved: Vec<SourceId> = fired.iter().map(|d| d.source.clone()).collect();
                for due in fired {
                    dispatch_due(&store, &channels, due, now).await;
                }
                persist_next_runs_of(&store, &planner, moved.iter()).await;
            }
        }
    }
}

/// How long to wait before retrying a source whose reload failed.
const STALE_RETRY_SECS: i64 = 30;

/// When to wake next: the planner's own deadline, brought forward when a
/// source is waiting to be re-planned.
///
/// A stale entry needs a wake of its own. `next_deadline()` is `None` when
/// nothing is planned, and the source that failed to load may be the only one
/// there is — a brand-new feed whose first `Upsert` hit a blip — so without
/// this the retry would be waiting for a timer that does not exist, and the
/// only other thing that wakes the loop is the next command.
fn next_wake(
    planned: Option<DateTime<Utc>>,
    retry_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    match (planned, retry_at) {
        (planned, None) => planned,
        (None, Some(retry)) => Some(retry),
        (Some(at), Some(retry)) => Some(at.min(retry)),
    }
}

/// The startup source list, retried until the database answers.
///
/// Returns `None` only when the engine is stopping.
async fn load_sources(
    store: &Store,
    cancel: &CancellationToken,
) -> Option<Vec<rssa_core::model::Source>> {
    let mut wait = std::time::Duration::from_millis(200);

    loop {
        match store.sources().list().await {
            Ok(sources) => return Some(sources),
            Err(e) => {
                tracing::error!(
                    "could not read the sources to schedule ({e}); retrying in {wait:?}"
                );
                tokio::select! {
                    _ = cancel.cancelled() => return None,
                    _ = tokio::time::sleep(wait) => {}
                }
                wait = (wait * 2).min(std::time::Duration::from_secs(30));
            }
        }
    }
}

/// Re-plan the sources whose reload failed.
///
/// Without this a single failed read left the plan wrong for ever: a new feed
/// was never planned at all, and one whose schedules had been replaced kept the
/// old timers while every client showed the new ones. There is no periodic
/// reload to fall back on, and `Upsert` is sent only when something changes.
async fn retry_stale(
    store: &Store,
    planner: &mut Planner,
    stale: &mut std::collections::HashSet<SourceId>,
) {
    let pending: Vec<SourceId> = stale.iter().cloned().collect();
    for id in pending {
        match read_source(store, &id).await {
            Ok(Some(source)) => {
                planner.upsert(&source, Utc::now());
                persist_next_runs_of(store, planner, std::iter::once(&id)).await;
                stale.remove(&id);
                tracing::info!(source = %id, "re-planned a source after a failed reload");
            }
            Ok(None) => {
                planner.remove(&id);
                stale.remove(&id);
            }
            // Still failing. Keep it and try again on the next tick.
            Err(e) => tracing::debug!(source = %id, "re-planning still failing: {e}"),
        }
    }
}

/// Sleep until a deadline, or forever when there is nothing scheduled — the
/// command channel is what wakes us in that case.
async fn sleep_until(deadline: Option<DateTime<Utc>>) {
    match deadline {
        Some(at) => {
            let delay = (at - Utc::now())
                .to_std()
                .unwrap_or(std::time::Duration::ZERO);
            tokio::time::sleep(delay).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Read one source, with a single immediate retry.
///
/// **Every scheduler read goes through this.** A read that fails here is not
/// like a read that fails in a handler: there is no caller to tell, and the
/// consequence outlives the error. A dropped read in `dispatch_due` means that
/// occurrence never happens — a whole day for an `@daily` source — and a
/// dropped read in `Upsert` means the plan keeps the schedules the source no
/// longer has, for ever, because nothing re-plans it afterwards.
///
/// The retry does NOT sleep. Dispatch runs sequentially inside the tick, so
/// 200 sources due together would turn a database blip into 50 seconds during
/// which the scheduler could service no commands and could not observe
/// cancellation — blowing straight past the shutdown budget. An immediate
/// second attempt catches the blip that matters without holding the loop.
async fn read_source(store: &Store, id: &SourceId) -> Result<Option<rssa_core::model::Source>> {
    match store.sources().get(id).await {
        Ok(found) => Ok(found),
        Err(first) => {
            tracing::debug!(source = %id, "retrying a failed source read: {first}");
            store.sources().get(id).await
        }
    }
}

/// Load a due source and dispatch it, if it is still worth fetching.
///
/// Reading the source here rather than from a cached copy is what makes
/// backoff and stored ETags actually apply to scheduled runs — see
/// [`Tracked`]. It costs one point read per fire, which is nothing beside the
/// HTTP request it is deciding about.
async fn dispatch_due(store: &Store, channels: &Channels, due: Due, now: DateTime<Utc>) {
    let source = match read_source(store, &due.source).await {
        Ok(Some(source)) => source,
        // Deleted between the timer being planned and firing.
        Ok(None) => return,
        Err(e) => {
            // Say so where an operator will see it, not only in the log: this
            // is a scheduled run that did not happen.
            tracing::error!(source = %due.source, "could not load a due source: {e}");
            channels.events.publish(Event::JobDropped {
                source: due.source.clone(),
                reason: rssa_core::bus::DropReason::SourceUnreadable,
                at: Utc::now(),
            });
            return;
        }
    };

    // Disabled, or still inside a backoff window earned by earlier failures.
    if !source.is_runnable(now) {
        tracing::debug!(source = %due.source, "skipping: not runnable");
        return;
    }

    let job = FetchJob::new(Arc::new(source), Trigger::Schedule, Some(due.schedule));
    dispatch(channels, job).await;
}

/// Hand a job to the downloader pool.
///
/// `try_send`, not `send().await`: a cron tick must never block on a full
/// queue, because blocking here would delay every other source's fire time. An
/// overloaded engine drops the job loudly instead.
async fn dispatch(channels: &Channels, job: FetchJob) {
    let source = job.source.id.clone();
    match channels.jobs.try_send(job) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!(%source, "fetch queue is full; dropping this run");
            channels.events.publish(Event::JobDropped {
                source,
                reason: rssa_core::bus::DropReason::QueueFull,
                at: Utc::now(),
            });
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            tracing::debug!(%source, "fetch queue closed; engine is shutting down");
        }
    }
}

async fn handle_command(
    store: &Store,
    planner: &mut Planner,
    channels: &Channels,
    stale: &mut std::collections::HashSet<SourceId>,
    cmd: SchedulerCmd,
) {
    match cmd {
        SchedulerCmd::Upsert(id) => match read_source(store, &id).await {
            Ok(Some(source)) => {
                planner.upsert(&source, Utc::now());
                persist_next_runs_of(store, planner, std::iter::once(&id)).await;
                stale.remove(&id);
            }
            Ok(None) => {
                planner.remove(&id);
                stale.remove(&id);
            }
            // The plan is now out of date for this source and nothing else
            // will notice: there is no periodic reload, and `Upsert` is only
            // sent when something changes. A new feed would never be planned
            // and a rescheduled one would keep its old timers for ever, while
            // `rssa feed list` showed the new ones. So it is remembered and
            // retried on the next tick.
            Err(e) => {
                tracing::error!(source = %id, "reloading a source failed: {e}");
                stale.insert(id);
            }
        },

        SchedulerCmd::Remove(id) => planner.remove(&id),

        SchedulerCmd::FetchNow(id) => {
            // Load fresh rather than trusting the planner's copy: the source may
            // have been created moments ago by the same API call.
            match read_source(store, &id).await {
                Ok(Some(source)) => {
                    let job = FetchJob::new(Arc::new(source), Trigger::Manual, None);
                    dispatch(channels, job).await;
                }
                Ok(None) => tracing::warn!(source = %id, "fetch requested for an unknown source"),
                Err(e) => tracing::error!(source = %id, "loading a source failed: {e}"),
            }
        }

        SchedulerCmd::Reload => match store.sources().list().await {
            Ok(sources) => {
                let now = Utc::now();
                *planner = Planner::new(planner.config.clone());
                for source in &sources {
                    planner.upsert(source, now);
                }
                persist_next_runs(store, planner).await;
                tracing::info!(sources = planner.tracked_count(), "scheduler reloaded");
            }
            Err(e) => tracing::error!("reloading sources failed: {e}"),
        },
    }
}

/// Write each source's next fire time back, so `rssa feed list` and the TUI can
/// show a NEXT column without asking the scheduler.
/// Store `next_run` for every tracked source.
///
/// Only for the two moments when every source's timer really did change:
/// startup and `Reload`. Everywhere else, write just the sources that moved —
/// see [`persist_next_runs_of`]. Doing this on each single-source `Upsert`
/// meant one `rssa feed scan` that discovered a hundred feeds issued a hundred
/// times as many writes as there are sources, sequentially, inside the
/// scheduler's own `select!` — so no timer fired for the duration and the
/// command queue backed up behind it.
async fn persist_next_runs(store: &Store, planner: &Planner) {
    let next = planner.next_runs();
    for id in planner.tracked.keys() {
        if let Err(e) = store
            .sources()
            .set_next_run(id, next.get(id).copied())
            .await
        {
            tracing::debug!(source = %id, "could not store the next run time: {e}");
        }
    }
}

/// Store `next_run` for the named sources only.
async fn persist_next_runs_of<'a>(
    store: &Store,
    planner: &Planner,
    ids: impl IntoIterator<Item = &'a SourceId>,
) {
    for id in ids {
        let next = planner.next_run_of(id);
        if let Err(e) = store.sources().set_next_run(id, next).await {
            tracing::debug!(source = %id, "could not store the next run time: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rssa_core::model::{DomainId, SourceStatus};

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn source(id: &str, schedules: &[&str]) -> Source {
        Source {
            id: SourceId::new(id),
            domain: DomainId::new("d1"),
            parent: None,
            url: url::Url::parse("https://example.com/feed.xml").unwrap(),
            title: None,
            downloaders: vec!["feed".into()],
            schedules: schedules.iter().map(|s| s.to_string()).collect(),
            config: Default::default(),
            extract_rules: Vec::new(),
            enabled: true,
            stored_status: SourceStatus::Ok,
            etag: None,
            last_modified: None,
            last_run: None,
            next_run: None,
            last_error: None,
            failure_count: 0,
            backoff_until: None,
            item_count: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// No jitter, so fire times are exact and assertions can be precise.
    fn planner() -> Planner {
        Planner::new(SchedulerConfig {
            jitter: std::time::Duration::ZERO,
            ..Default::default()
        })
    }

    #[test]
    fn a_source_with_two_schedules_gets_two_independent_timers() {
        // The `-s '@hourly' -s '@daily'` case from the README.
        let mut p = planner();
        let now = at("2026-09-04T10:17:00Z");
        p.upsert(&source("s1", &["@hourly", "@daily"]), now);

        // The hourly one is next.
        assert_eq!(p.next_deadline(), Some(at("2026-09-04T11:00:00Z")));

        let due = p.take_due(at("2026-09-04T11:00:00Z"));
        assert_eq!(due.len(), 1, "only the hourly schedule is due");

        // ...and the daily one is still pending, unaffected.
        assert_eq!(p.next_deadline(), Some(at("2026-09-04T12:00:00Z")));
        let due = p.take_due(at("2026-09-05T00:00:00Z"));
        assert!(
            due.len() >= 2,
            "both schedules have fired by the next midnight"
        );
    }

    #[test]
    fn both_schedules_firing_at_once_yield_two_jobs() {
        let mut p = planner();
        p.upsert(
            &source("s1", &["@hourly", "0 * * * *"]),
            at("2026-09-04T10:17:00Z"),
        );
        let due = p.take_due(at("2026-09-04T11:00:00Z"));
        assert_eq!(
            due.len(),
            2,
            "identical expressions still get independent timers"
        );
    }

    #[test]
    fn rescheduling_is_anchored_to_the_planned_time_so_it_does_not_drift() {
        let mut p = planner();
        p.upsert(&source("s1", &["@hourly"]), at("2026-09-04T10:00:00Z"));

        // The tick arrives late, at 11:00:45 rather than 11:00:00.
        let due = p.take_due(at("2026-09-04T11:00:45Z"));
        assert_eq!(due.len(), 1);
        // The next fire is still on the hour, not 45 seconds past it.
        assert_eq!(p.next_deadline(), Some(at("2026-09-04T12:00:00Z")));
    }

    #[test]
    fn a_backed_off_source_keeps_its_place_in_the_rotation() {
        // The planner deliberately knows nothing about backoff: it reports that
        // a timer fired, and the fire path reads the source's CURRENT state to
        // decide whether to fetch. The previous version of this test seeded
        // `backoff_until` into the copy handed to `upsert` and asserted no job
        // came out — which passed against a cached snapshot production never
        // reached, while real backoff had no effect at all. Suppression is now
        // asserted end-to-end in `a_backed_off_feed_is_not_fetched_on_schedule`.
        let mut p = planner();
        let mut s = source("s1", &["@hourly"]);
        s.backoff_until = Some(at("2026-09-04T18:00:00Z"));
        s.stored_status = SourceStatus::Backoff;
        p.upsert(&s, at("2026-09-04T10:00:00Z"));

        assert_eq!(p.take_due(at("2026-09-04T11:00:00Z")).len(), 1);
        assert!(p.next_deadline().is_some(), "the source keeps its place");
    }

    #[test]
    fn a_disabled_source_is_not_tracked_at_all() {
        let mut p = planner();
        let mut s = source("s1", &["@hourly"]);
        s.enabled = false;
        p.upsert(&s, at("2026-09-04T10:00:00Z"));
        assert_eq!(p.tracked_count(), 0);
        assert_eq!(p.next_deadline(), None);
    }

    #[test]
    fn upsert_replaces_a_sources_timers_rather_than_adding_to_them() {
        let mut p = planner();
        let now = at("2026-09-04T10:00:00Z");
        p.upsert(&source("s1", &["@hourly"]), now);
        p.upsert(&source("s1", &["@daily"]), now);

        assert_eq!(p.tracked_count(), 1);
        // The hourly timer is gone; only the daily one remains.
        assert_eq!(p.next_deadline(), Some(at("2026-09-05T00:00:00Z")));
    }

    #[test]
    fn removing_a_source_drops_its_timers() {
        let mut p = planner();
        p.upsert(&source("s1", &["@hourly"]), at("2026-09-04T10:00:00Z"));
        p.remove(&SourceId::new("s1"));

        assert_eq!(p.tracked_count(), 0);
        assert_eq!(p.next_deadline(), None);
        assert!(p.take_due(at("2026-09-04T23:00:00Z")).is_empty());
    }

    #[test]
    fn one_bad_expression_does_not_disable_the_others() {
        let mut p = planner();
        p.upsert(
            &source("s1", &["@nonsense", "@hourly"]),
            at("2026-09-04T10:00:00Z"),
        );
        assert_eq!(p.tracked_count(), 1);
        assert_eq!(p.take_due(at("2026-09-04T11:00:00Z")).len(), 1);
    }

    #[test]
    fn a_source_whose_every_expression_is_bad_is_not_tracked() {
        let mut p = planner();
        p.upsert(&source("s1", &["@nonsense"]), at("2026-09-04T10:00:00Z"));
        assert_eq!(p.tracked_count(), 0);
    }

    #[test]
    fn jitter_spreads_sources_that_share_a_schedule() {
        let mut p = Planner::new(SchedulerConfig {
            jitter: std::time::Duration::from_secs(600),
            ..Default::default()
        });
        let now = at("2026-09-04T10:00:00Z");
        p.upsert(&source("s1", &["@hourly"]), now);
        p.upsert(&source("s2", &["@hourly"]), now);

        let a = p.next_run_of(&SourceId::new("s1")).unwrap();
        let b = p.next_run_of(&SourceId::new("s2")).unwrap();
        assert_ne!(a, b, "two hourly feeds must not stampede on the hour");

        // Both still land within the jitter window after the hour.
        for t in [a, b] {
            assert!(t >= at("2026-09-04T11:00:00Z"));
            assert!(t < at("2026-09-04T11:10:00Z"));
        }
    }

    #[test]
    fn jitter_offsets_a_schedule_without_lengthening_its_period() {
        // Jitter spreads sources apart; it must not change how often any of
        // them runs. Rescheduling from the *jittered* time fed it back into the
        // schedule and added it again, so every hop grew by one jitter: with
        // the stock 30s jitter, `@every 1m` polled every 90 seconds — forever,
        // and silently, because nothing compares a fire time to the one before
        // it. Every timing test in this file used a zero-jitter planner, which
        // is precisely the configuration in which the bug cannot appear.
        let mut p = Planner::new(SchedulerConfig {
            jitter: std::time::Duration::from_secs(30),
            ..Default::default()
        });
        let id = SourceId::new("s1");
        let start = at("2026-09-04T10:00:00Z");
        p.upsert(&source("s1", &["@every 1m"]), start);

        let mut fires = Vec::new();
        for _ in 0..5 {
            // Fire exactly on time: a punctual tick is the case in which the
            // compounding was invisible, because `now` and the planned time
            // agree except for the jitter.
            let next = p.next_run_of(&id).expect("the timer is always re-armed");
            p.take_due(next);
            fires.push(next);
        }

        for pair in fires.windows(2) {
            assert_eq!(
                (pair[1] - pair[0]).num_seconds(),
                60,
                "`@every 1m` means every minute, whatever the jitter. Fires: {fires:?}"
            );
        }

        // ...and the jitter is still there, as a constant offset.
        assert_eq!(
            (fires[0] - start).num_seconds(),
            60 + jitter_for("s1", std::time::Duration::from_secs(30)).as_secs() as i64,
            "the first fire is the schedule's own time plus this source's jitter"
        );
    }

    #[test]
    fn a_late_tick_does_not_push_an_every_schedule_out() {
        // Ticks are late as a matter of course: the loop reads and writes the
        // store for the previous batch before it looks at the clock again. If
        // that lateness is folded into the next base, an `@every 1m` feed loses
        // it every single fire — a couple of seconds a tick is roughly an hour
        // a day, growing without bound, against a `docs/scheduler.md` that
        // promises rescheduling does not drift.
        //
        // Every timing test here fired exactly on `next_run_of`, which is the
        // one case where anchoring on the base and anchoring on the wake time
        // agree.
        let mut p = planner();
        let id = SourceId::new("s1");
        let start = at("2026-09-04T10:00:00Z");
        p.upsert(&source("s1", &["@every 1m"]), start);

        let first = p.next_run_of(&id).unwrap();
        assert_eq!(first, at("2026-09-04T10:01:00Z"));

        // Woken 400ms late, four times running.
        let mut clock = first;
        for _ in 0..4 {
            clock += chrono::Duration::milliseconds(400);
            p.take_due(clock);
            clock = p.next_run_of(&id).expect("re-armed");
        }

        assert_eq!(
            clock,
            at("2026-09-04T10:05:00Z"),
            "four minutes after the first fire, to the second — the lateness of \
             each tick must not accumulate"
        );
    }

    #[test]
    fn a_stalled_daemon_skips_what_it_missed_rather_than_firing_a_burst() {
        // The other half of the same decision. Anchoring on the base is right
        // for a tick that is merely late; for one that is hours late it would
        // hand back a fire time still in the past, and the source would be
        // dispatched once per missed minute.
        let mut p = planner();
        let id = SourceId::new("s1");
        p.upsert(&source("s1", &["@every 1m"]), at("2026-09-04T10:00:00Z"));

        let resumed = at("2026-09-04T13:00:00Z");
        p.take_due(resumed);

        let next = p.next_run_of(&id).expect("re-armed");
        assert!(
            next > resumed,
            "the next fire must be in the future, not one of the ~180 the \
             daemon slept through: {next}"
        );
        assert!(
            next <= resumed + chrono::Duration::minutes(1),
            "and it must be the very next one: {next}"
        );
    }

    #[test]
    fn a_cron_schedule_keeps_every_one_of_its_occurrences_under_jitter() {
        // The same compounding, in the shape that loses runs rather than
        // stretching them: a quarter-hourly feed must fire four times an hour.
        let mut p = Planner::new(SchedulerConfig {
            jitter: std::time::Duration::from_secs(300),
            ..Default::default()
        });
        let id = SourceId::new("s1");
        p.upsert(&source("s1", &["*/15 * * * *"]), at("2026-09-04T10:00:00Z"));

        let mut fires = Vec::new();
        for _ in 0..4 {
            let next = p.next_run_of(&id).expect("the timer is always re-armed");
            p.take_due(next);
            fires.push(next);
        }

        for pair in fires.windows(2) {
            assert_eq!(
                (pair[1] - pair[0]).num_minutes(),
                15,
                "no occurrence may be skipped: {fires:?}"
            );
        }
    }

    #[test]
    fn the_bulk_next_run_map_agrees_with_asking_one_source_at_a_time() {
        // `next_runs` exists to replace N full heap scans with one pass, so the
        // only thing that can go wrong is the two disagreeing. A source with
        // two schedules is the case that matters: the map must keep the
        // EARLIEST of its timers, which is what the NEXT column shows.
        let mut p = planner();
        let now = at("2026-09-04T10:17:00Z");
        p.upsert(&source("s1", &["@hourly", "@daily"]), now);
        p.upsert(&source("s2", &["@daily"]), now);
        p.upsert(&source("s3", &["@hourly"]), now);

        let bulk = p.next_runs();
        assert_eq!(bulk.len(), 3, "every tracked source is present");
        for id in ["s1", "s2", "s3"] {
            let id = SourceId::new(id);
            assert_eq!(
                bulk.get(&id).copied(),
                p.next_run_of(&id),
                "the one-pass map must agree with the per-source scan for {id}"
            );
        }
    }

    #[test]
    fn a_due_timer_names_which_schedule_fired() {
        // The fire path needs this to record which expression triggered a run.
        let mut p = planner();
        p.upsert(
            &source("s1", &["@hourly", "@daily"]),
            at("2026-09-04T10:17:00Z"),
        );

        let due = p.take_due(at("2026-09-04T11:00:00Z"));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].source, SourceId::new("s1"));
        assert_eq!(due[0].schedule, "@hourly");
    }

    #[test]
    fn nothing_scheduled_means_no_deadline_rather_than_a_busy_loop() {
        let p = planner();
        assert_eq!(p.next_deadline(), None);
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    /// A source waiting to be re-planned always gets a wake.
    ///
    /// The failing case is the one that matters: a brand-new feed whose first
    /// `Upsert` hit a database blip may be the ONLY source, so the planner has
    /// no deadline at all and `sleep_until(None)` waits for ever. The plan
    /// would stay empty and the feed would never be fetched, while
    /// `rssa feed list` showed it happily scheduled.
    #[test]
    fn a_stale_source_is_woken_for_even_when_nothing_else_is_planned() {
        let now = at("2026-01-01T00:00:00Z");
        let retry = now + chrono::Duration::seconds(STALE_RETRY_SECS);

        assert_eq!(
            next_wake(None, None),
            None,
            "nothing planned and nothing stale: sleep until a command arrives"
        );

        assert_eq!(
            next_wake(None, Some(retry)),
            Some(retry),
            "a stale source must be woken for even with nothing planned — it \
             may be the only source there is"
        );

        // A planned timer that comes first is not delayed by the retry.
        let soon = now + chrono::Duration::seconds(5);
        assert_eq!(next_wake(Some(soon), Some(retry)), Some(soon));

        // A planned timer far away is brought forward to the retry.
        let far = now + chrono::Duration::hours(1);
        assert_eq!(next_wake(Some(far), Some(retry)), Some(retry));
    }

    /// Re-planning takes a source out of the stale set and into the plan.
    #[tokio::test]
    async fn a_stale_source_is_planned_on_the_next_tick() {
        let store = rssa_store::Store::memory().await.expect("in-memory store");
        let created = store
            .sources()
            .create(
                &rssa_core::model::FetchableUrl::parse("https://example.com/feed.xml").unwrap(),
                vec!["feed".into()],
                vec!["@hourly".into()],
                None,
                Default::default(),
            )
            .await
            .expect("a source");

        let mut planner = Planner::new(SchedulerConfig::default());
        let mut stale = std::collections::HashSet::from([created.id.clone()]);
        assert_eq!(planner.tracked_count(), 0);

        retry_stale(&store, &mut planner, &mut stale).await;

        assert!(stale.is_empty(), "the source is no longer stale");
        assert_eq!(
            planner.tracked_count(),
            1,
            "and it is in the plan — without this a failed reload left it out \
             for the life of the process, because nothing else re-plans one"
        );
    }
}
