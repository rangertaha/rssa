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
    at: DateTime<Utc>,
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

/// A source as the scheduler tracks it: the record plus its parsed schedules.
struct Tracked {
    source: Arc<Source>,
    schedules: Vec<Schedule>,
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
    pub fn upsert(&mut self, source: Arc<Source>, now: DateTime<Utc>) {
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
            if let Some(at) = self.next_fire(&id, schedule, now) {
                self.heap.push(Reverse(Entry {
                    at,
                    source: id.clone(),
                    slot,
                }));
            }
        }

        self.tracked.insert(id, Tracked { source, schedules });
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

    /// The next scheduled run of a source across all of its schedules — what
    /// `rssa feed list` shows in its NEXT column.
    pub fn next_run_of(&self, id: &SourceId) -> Option<DateTime<Utc>> {
        self.heap
            .iter()
            .filter(|Reverse(e)| &e.source == id)
            .map(|Reverse(e)| e.at)
            .min()
    }

    /// Take every timer due at `now`, reschedule each, and return the jobs.
    ///
    /// A source in backoff is rescheduled but produces no job, so a failing
    /// feed stops being fetched without losing its place in the rotation.
    pub fn take_due(&mut self, now: DateTime<Utc>) -> Vec<FetchJob> {
        let mut jobs = Vec::new();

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

            // Reschedule from the planned time, not from `now`, so a late tick
            // does not make every subsequent fire drift later.
            if let Some(next) = self.next_fire(&entry.source, schedule, entry.at.max(now)) {
                self.heap.push(Reverse(Entry {
                    at: next,
                    ..entry.clone()
                }));
            }

            let source = tracked.source.clone();
            if !source.is_runnable(now) {
                continue;
            }

            jobs.push(FetchJob::new(
                source,
                Trigger::Schedule,
                Some(schedule.expr().to_string()),
            ));
        }

        jobs
    }

    /// Build a job for a source regardless of its schedule or backoff, for
    /// `rssa feed fetch` and the TUI's F7.
    pub fn manual_job(&self, id: &SourceId) -> Option<FetchJob> {
        let tracked = self.tracked.get(id)?;
        Some(FetchJob::new(tracked.source.clone(), Trigger::Manual, None))
    }

    /// The next fire time, offset by this source's stable jitter.
    fn next_fire(
        &self,
        id: &SourceId,
        schedule: &Schedule,
        after: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let base = schedule.next_after(after)?;
        let jitter = jitter_for(id.as_str(), self.config.jitter);
        base.checked_add_signed(chrono::Duration::from_std(jitter).ok()?)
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

    // Load every source at startup.
    let sources = store.sources().list().await?;
    let mut startup_jobs = Vec::new();
    for source in sources {
        let source = Arc::new(source);

        // A source whose schedule elapsed while the daemon was stopped is run
        // once immediately, rather than waiting for the next occurrence — which
        // for an `@daily` feed could be most of a day away.
        if config.catch_up_on_start
            && source.is_runnable(now)
            && source.next_run.is_some_and(|next| next <= now)
        {
            startup_jobs.push(FetchJob::new(source.clone(), Trigger::Startup, None));
        }

        planner.upsert(source, now);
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

    loop {
        let deadline = planner.next_deadline();

        tokio::select! {
            biased;

            _ = cancel.cancelled() => {
                tracing::info!("scheduler stopping");
                return Ok(());
            }

            command = commands.recv() => {
                match command {
                    Some(cmd) => handle_command(&store, &mut planner, &channels, cmd).await,
                    None => return Ok(()),
                }
            }

            _ = sleep_until(deadline) => {
                let now = Utc::now();
                for job in planner.take_due(now) {
                    dispatch(&channels, job).await;
                }
                persist_next_runs(&store, &planner).await;
            }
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
    cmd: SchedulerCmd,
) {
    match cmd {
        SchedulerCmd::Upsert(id) => match store.sources().get(&id).await {
            Ok(Some(source)) => {
                planner.upsert(Arc::new(source), Utc::now());
                persist_next_runs(store, planner).await;
            }
            Ok(None) => planner.remove(&id),
            Err(e) => tracing::error!(source = %id, "reloading a source failed: {e}"),
        },

        SchedulerCmd::Remove(id) => planner.remove(&id),

        SchedulerCmd::FetchNow(id) => {
            // Load fresh rather than trusting the planner's copy: the source may
            // have been created moments ago by the same API call.
            match store.sources().get(&id).await {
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
                for source in sources {
                    planner.upsert(Arc::new(source), now);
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
async fn persist_next_runs(store: &Store, planner: &Planner) {
    let ids: Vec<SourceId> = planner.tracked.keys().cloned().collect();
    for id in ids {
        let next = planner.next_run_of(&id);
        if let Err(e) = store.sources().set_next_run(&id, next).await {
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

    fn source(id: &str, schedules: &[&str]) -> Arc<Source> {
        Arc::new(Source {
            id: SourceId::new(id),
            domain: DomainId::new("d1"),
            parent: None,
            url: url::Url::parse("https://example.com/feed.xml").unwrap(),
            title: None,
            downloaders: vec!["feed".into()],
            schedules: schedules.iter().map(|s| s.to_string()).collect(),
            config: Default::default(),
            enabled: true,
            status: SourceStatus::Ok,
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
        })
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
        p.upsert(source("s1", &["@hourly", "@daily"]), now);

        // The hourly one is next.
        assert_eq!(p.next_deadline(), Some(at("2026-09-04T11:00:00Z")));

        let jobs = p.take_due(at("2026-09-04T11:00:00Z"));
        assert_eq!(jobs.len(), 1, "only the hourly schedule is due");

        // ...and the daily one is still pending, unaffected.
        assert_eq!(p.next_deadline(), Some(at("2026-09-04T12:00:00Z")));
        let jobs = p.take_due(at("2026-09-05T00:00:00Z"));
        assert!(
            jobs.len() >= 2,
            "both schedules have fired by the next midnight"
        );
    }

    #[test]
    fn both_schedules_firing_at_once_yield_two_jobs() {
        let mut p = planner();
        p.upsert(
            source("s1", &["@hourly", "0 * * * *"]),
            at("2026-09-04T10:17:00Z"),
        );
        let jobs = p.take_due(at("2026-09-04T11:00:00Z"));
        assert_eq!(
            jobs.len(),
            2,
            "identical expressions still get independent timers"
        );
    }

    #[test]
    fn rescheduling_is_anchored_to_the_planned_time_so_it_does_not_drift() {
        let mut p = planner();
        p.upsert(source("s1", &["@hourly"]), at("2026-09-04T10:00:00Z"));

        // The tick arrives late, at 11:00:45 rather than 11:00:00.
        let jobs = p.take_due(at("2026-09-04T11:00:45Z"));
        assert_eq!(jobs.len(), 1);
        // The next fire is still on the hour, not 45 seconds past it.
        assert_eq!(p.next_deadline(), Some(at("2026-09-04T12:00:00Z")));
    }

    #[test]
    fn a_source_in_backoff_is_rescheduled_but_not_fetched() {
        let mut p = planner();
        let mut s = (*source("s1", &["@hourly"])).clone();
        s.backoff_until = Some(at("2026-09-04T18:00:00Z"));
        s.status = SourceStatus::Backoff;
        p.upsert(Arc::new(s), at("2026-09-04T10:00:00Z"));

        let jobs = p.take_due(at("2026-09-04T11:00:00Z"));
        assert!(jobs.is_empty(), "backoff suppresses the fetch");
        assert!(
            p.next_deadline().is_some(),
            "but the source keeps its place in the rotation"
        );

        // Once the backoff expires it runs again.
        let jobs = p.take_due(at("2026-09-04T19:00:00Z"));
        assert_eq!(jobs.len(), 1);
    }

    #[test]
    fn a_disabled_source_is_not_tracked_at_all() {
        let mut p = planner();
        let mut s = (*source("s1", &["@hourly"])).clone();
        s.enabled = false;
        p.upsert(Arc::new(s), at("2026-09-04T10:00:00Z"));
        assert_eq!(p.tracked_count(), 0);
        assert_eq!(p.next_deadline(), None);
    }

    #[test]
    fn upsert_replaces_a_sources_timers_rather_than_adding_to_them() {
        let mut p = planner();
        let now = at("2026-09-04T10:00:00Z");
        p.upsert(source("s1", &["@hourly"]), now);
        p.upsert(source("s1", &["@daily"]), now);

        assert_eq!(p.tracked_count(), 1);
        // The hourly timer is gone; only the daily one remains.
        assert_eq!(p.next_deadline(), Some(at("2026-09-05T00:00:00Z")));
    }

    #[test]
    fn removing_a_source_drops_its_timers() {
        let mut p = planner();
        p.upsert(source("s1", &["@hourly"]), at("2026-09-04T10:00:00Z"));
        p.remove(&SourceId::new("s1"));

        assert_eq!(p.tracked_count(), 0);
        assert_eq!(p.next_deadline(), None);
        assert!(p.take_due(at("2026-09-04T23:00:00Z")).is_empty());
    }

    #[test]
    fn one_bad_expression_does_not_disable_the_others() {
        let mut p = planner();
        p.upsert(
            source("s1", &["@nonsense", "@hourly"]),
            at("2026-09-04T10:00:00Z"),
        );
        assert_eq!(p.tracked_count(), 1);
        assert_eq!(p.take_due(at("2026-09-04T11:00:00Z")).len(), 1);
    }

    #[test]
    fn a_source_whose_every_expression_is_bad_is_not_tracked() {
        let mut p = planner();
        p.upsert(source("s1", &["@nonsense"]), at("2026-09-04T10:00:00Z"));
        assert_eq!(p.tracked_count(), 0);
    }

    #[test]
    fn jitter_spreads_sources_that_share_a_schedule() {
        let mut p = Planner::new(SchedulerConfig {
            jitter: std::time::Duration::from_secs(600),
            ..Default::default()
        });
        let now = at("2026-09-04T10:00:00Z");
        p.upsert(source("s1", &["@hourly"]), now);
        p.upsert(source("s2", &["@hourly"]), now);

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
    fn a_manual_job_ignores_both_schedule_and_backoff() {
        let mut p = planner();
        let mut s = (*source("s1", &["@daily"])).clone();
        s.backoff_until = Some(at("2030-01-01T00:00:00Z"));
        p.upsert(Arc::new(s), at("2026-09-04T10:00:00Z"));

        let job = p.manual_job(&SourceId::new("s1")).expect("a manual job");
        assert_eq!(job.trigger, Trigger::Manual);
        assert!(job.schedule.is_none());
        assert!(p.manual_job(&SourceId::new("missing")).is_none());
    }

    #[test]
    fn nothing_scheduled_means_no_deadline_rather_than_a_busy_loop() {
        let p = planner();
        assert_eq!(p.next_deadline(), None);
    }
}
