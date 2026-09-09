//! The tokio message bus connecting the lanes.
//!
//! Lanes are separate tasks joined by channels; no lane calls the next one
//! directly. That is what makes the engine restartable lane by lane, lets the
//! TUI watch every hop, and gives backpressure a place to live.
//!
//! ```text
//!                    watch<ConfigSnapshot>              CancellationToken
//!                          | (all tasks)                    | (all tasks)
//!  +-----------+ mpsc<FetchJob>  +--------------+ mpsc<DownloadResult> +---------+
//!  | Scheduler |---- cap 1024 -->| Downloader   |------- cap 512 ----->|  Merge  |
//!  +-----------+                 | pool         |                      |  task   |
//!        ^                       +--------------+                      +----+----+
//!        | mpsc<SchedulerCmd>                                               |
//!        | (API mutations)                                      mpsc<Batch> | cap 256
//!  +-----+-----+                                                           v
//!  |   axum    |                                                   +---------------+
//!  |    API    |                                                   |   Pipeline    |
//!  +-----------+                                                   +-------+-------+
//!        ^                                                    mpsc<Batch>  | cap 256
//!        | broadcast<Event>                                                v
//!  +-----+------+  SSE   +-----+                                  +-----------------+
//!  | /v1/events |<-------| TUI |                                  | Exporter fanout |
//!  +------------+        +-----+                                  +-----------------+
//! ```
//!
//! Backpressure differs per hop, deliberately:
//!
//! * **Scheduler -> Downloaders** uses `try_send`. A cron tick must never block
//!   on a full queue, so an overloaded engine drops the job, records it as
//!   [`RunStatus::Skipped`] and emits an event, rather than skewing every
//!   subsequent fire time.
//! * **Downloaders -> Merge -> Pipeline -> Exporters** use `send().await`, so a
//!   slow exporter genuinely throttles fetching instead of growing the heap.
//! * **Events** are a `broadcast` and are lossy by design: a lagging TUI misses
//!   frames, it never stalls the engine.

use crate::model::{DomainId, ObjectId, RunStatus, Trigger, Uri, UriId};
use crate::plugin::{Batch, BatchStats, Fetched, Health, PluginKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use url::Url;
use uuid::Uuid;

/// Default channel capacities. Overridable through `[engine]` in the config.
pub mod capacity {
    pub const FETCH_JOBS: usize = 1024;
    pub const DOWNLOAD_RESULTS: usize = 512;
    pub const BATCHES: usize = 256;
    pub const EVENTS: usize = 1024;
    pub const SCHEDULER_CMDS: usize = 64;
}

/// Scheduler -> downloader pool. One job is one URI due for one run, to be
/// fetched by every downloader it names.
#[derive(Debug, Clone)]
pub struct FetchJob {
    pub run_id: Uuid,
    pub uri: Arc<Uri>,
    /// Which schedule expression fired, for the run record. `None` for manual runs.
    pub schedule: Option<String>,
    pub trigger: Trigger,
    pub queued_at: DateTime<Utc>,
}

impl FetchJob {
    pub fn new(uri: Arc<Uri>, trigger: Trigger, schedule: Option<String>) -> Self {
        Self {
            run_id: Uuid::new_v4(),
            uri,
            schedule,
            trigger,
            queued_at: Utc::now(),
        }
    }

    pub fn url(&self) -> &Url {
        &self.uri.url
    }
}

/// Downloader pool -> merge task. One result per (job, downloader) pair, so the
/// merge task knows how many to expect.
#[derive(Debug)]
pub struct DownloadResult {
    pub run_id: Uuid,
    pub uri: UriId,
    /// Carried on the result rather than looked up, so the merge task cannot
    /// work from a stale snapshot of which source belongs to which domain.
    pub domain: DomainId,
    /// Name of the downloader plugin that produced this.
    pub downloader: String,
    /// How many results the merge task should wait for on this run.
    pub expected: usize,
    pub outcome: Result<Fetched, DownloadError>,
}

/// A downloader failure, flattened for transport across the channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadError {
    pub message: String,
    /// Whether the engine should retry with backoff rather than give up.
    pub transient: bool,
    /// The fetch was abandoned because the engine is stopping.
    ///
    /// Distinct from a failure, because it is not the publisher's fault. A run
    /// abandoned at shutdown used to be recorded as `Failed`, so every source
    /// mid-fetch when the daemon restarted gained a failure and a backoff — and
    /// a restart loop walked perfectly healthy feeds up the curve.
    #[serde(default)]
    pub cancelled: bool,
    /// Whose failure it was.
    ///
    /// A downloader returning an error is the publisher's business — a 404, a
    /// refused connection, a document that is not a feed — and that is the
    /// default. A downloader that *panics* is ours, and marking it so is what
    /// keeps it off the URI's record: `transient` alone does not, since the
    /// bookkeeper still calls `record_failure` for a transient fault. Without
    /// this, a parser bug on one publisher's document raised that feed's
    /// failure count and its backoff on every poll until it saturated at six
    /// hours — a healthy publisher progressively stopped from being polled
    /// because of a bug in our own plugin.
    #[serde(default)]
    pub fault: Fault,
}

impl From<&crate::Error> for DownloadError {
    fn from(e: &crate::Error) -> Self {
        Self {
            message: e.to_string(),
            transient: e.is_transient(),
            cancelled: e.is_cancelled(),
            // Asked of the error itself — see `Error::fault`, whose match is
            // exhaustive so a new variant cannot quietly default to blaming
            // the publisher. This was a two-arm match with a `_ =>
            // Fault::Publisher` catch-all, and everything it did not name —
            // `Store`, `Invalid`, `Other`, and a plugin error raised over the
            // operator's own configuration — walked a healthy feed up the
            // backoff curve.
            fault: e.fault(),
        }
    }
}

/// API -> scheduler. Lets schedule changes take effect without a restart: the
/// API writes to the database, then sends one of these, and the scheduler
/// re-plans immediately instead of waiting for its next tick.
#[derive(Debug, Clone)]
pub enum SchedulerCmd {
    /// A URI was created or its schedules changed.
    Upsert(UriId),
    /// A URI was deleted or disabled.
    Remove(UriId),
    /// Run this URI now, ignoring its schedule and any active backoff.
    FetchNow(UriId),
    /// Re-read every source from the database.
    Reload,
}

/// Everything the engine broadcasts, consumed by `GET /api/v1/events` (SSE) and
/// through it by the TUI's live meters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    RunStarted {
        run_id: Uuid,
        uri: UriId,
        url: String,
        trigger: Trigger,
        at: DateTime<Utc>,
    },
    RunFinished {
        run_id: Uuid,
        uri: UriId,
        status: RunStatus,
        stats: BatchStats,
        elapsed_ms: u64,
        error: Option<String>,
        /// Whose fault the failure was.
        ///
        /// The bookkeeper charges a source for its failures — a longer backoff
        /// each time, and a `status = error` an operator sees. That is right
        /// for a publisher who has removed a feed and wrong for a database
        /// hiccup on our side, and the two used to be indistinguishable: a
        /// store write conflict during a retention sweep marked every feed
        /// mid-flight as failing and backed all of them off for minutes, while
        /// the comment above the code that did it said a store failure was
        /// "ours, not the publisher's".
        #[serde(default)]
        fault: Fault,
        /// Whether a failure is worth retrying soon.
        ///
        /// A timeout or a 5xx is transient and deserves a gentle ramp. A URL
        /// disallowed by robots.txt, or a document that is not a feed, is not
        /// going to fix itself in a minute — that starts further up the curve.
        #[serde(default)]
        transient: bool,
        at: DateTime<Utc>,
    },
    /// A batch reached the exporters. Carries item ids so the TUI can prepend
    /// them to its list without refetching.
    ObjectsStored {
        run_id: Uuid,
        uri: UriId,
        objects: Vec<ObjectId>,
        at: DateTime<Utc>,
    },
    /// A job reported how far it has got.
    ///
    /// Jobs run for minutes or hours and the request that started one returns
    /// immediately, so without this a caller has a run id and no way to see
    /// anything move until it finishes. `deep-crawl` over a large site is the
    /// case that makes it matter: forty minutes of silence is
    /// indistinguishable from a wedge.
    ///
    /// Best-effort. A job reporting every page must not be slowed by a client
    /// that stopped listening, so an update is dropped rather than queued —
    /// the outcome is recorded in `job_run` regardless, and that is the record
    /// of truth. This is a progress bar, not an audit trail.
    JobProgress {
        /// The `job_run` id, so an update can be matched to the invocation.
        run: String,
        job: String,
        done: u64,
        /// Zero when the job cannot say how much there is, which is honest and
        /// better than a percentage invented from nothing.
        total: u64,
        note: String,
        at: DateTime<Utc>,
    },
    /// A job ended, however it ended.
    JobFinished {
        run: String,
        job: String,
        /// `ok`, `failed`, or `cancelled`.
        status: String,
        summary: Option<String>,
        error: Option<String>,
        at: DateTime<Utc>,
    },
    /// A URI's record changed — status, schedules, backoff.
    UriUpdated { uri: UriId, at: DateTime<Utc> },
    /// A URI was removed.
    UriRemoved { uri: UriId, at: DateTime<Utc> },
    /// A URI was discovered beneath a domain during a scan.
    UriDiscovered {
        uri: UriId,
        parent: Option<UriId>,
        url: String,
        at: DateTime<Utc>,
    },
    /// A scheduled run did not happen.
    ///
    /// `reason` matters: the TUI tells the operator what to do about it, and
    /// telling someone to raise `engine.fetch_jobs` when the real fault was a
    /// database blip sends them to fix the wrong thing.
    JobDropped {
        uri: UriId,
        /// Defaulted so an event from a server predating this field still
        /// decodes — a queue overflow was the only cause that existed then, so
        /// that is the honest default rather than a placeholder.
        #[serde(default)]
        reason: DropReason,
        at: DateTime<Utc>,
    },
    PluginHealth {
        kind: PluginKind,
        name: String,
        health: Health,
        at: DateTime<Utc>,
    },
    /// Periodic counters driving the htop-style header meters.
    Metrics(Metrics),
    /// The subscriber fell behind and `missed` events were dropped for it.
    ///
    /// **Not published on the bus** — it cannot be, because lagging is a fact
    /// about one subscriber, not about the engine. `GET /api/v1/events` builds
    /// it when its own `BroadcastStream` reports a lag, and it lives on this
    /// enum because that endpoint's wire format *is* this enum: the server was
    /// already sending `{"event":"lagged","missed":n}` and no client could
    /// deserialize it, so the frame the server logs as "say so rather than
    /// dropping silently" was itself dropped silently by every reader.
    ///
    /// A client that sees this should refetch rather than trust its state.
    Lagged { missed: u64, at: DateTime<Utc> },
}

/// Who is to blame for a failed run.
///
/// Only [`Fault::Publisher`] reaches the URI's health: its failure count,
/// its `status`, and the backoff curve that decides when it is next polled.
/// A failure of ours is recorded on the run so an operator can see it, and
/// costs the feed nothing — it did nothing wrong, and holding a hundred healthy
/// feeds off for hours because the database stuttered turns a local hiccup into
/// an outage that outlives it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    /// The publisher: a 404, a document that is not a feed, a refused
    /// connection. The default, because a fetch is what usually fails.
    #[default]
    Publisher,
    /// Ours: a store error, a stage that failed, a lane that had already gone.
    Ours,
}

/// Why a scheduled run did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// The fetch queue was full — the engine is undersized for the schedule.
    #[default]
    QueueFull,
    /// The source could not be read from the store.
    SourceUnreadable,
}

/// The engine's live counters, published on a timer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Metrics {
    /// Fetches in flight, against the configured concurrency limit.
    pub fetches_active: u32,
    pub fetches_limit: u32,
    /// Jobs waiting in the fetch queue, against its capacity.
    pub queue_depth: u32,
    pub queue_capacity: u32,
    pub objects_per_min: f64,
    pub error_rate: f64,
    pub sources_total: u64,
    pub sources_failing: u64,
    pub sources_backoff: u64,
    pub objects_total: u64,
    pub uptime_secs: u64,
}

/// The event bus. Cloneable; every lane holds one and publishes through it.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Event>,
    /// How many *outside* observers are attached — see [`EventBus::watch`].
    watchers: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self {
            tx,
            watchers: Default::default(),
        }
    }

    /// Publish an event. Deliberately infallible: with no subscribers, or with a
    /// subscriber too slow to keep up, the event is dropped and the engine
    /// carries on.
    pub fn publish(&self, event: Event) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Subscribe as an observer from *outside* the engine — an SSE client, a
    /// test watching for an event.
    ///
    /// The returned [`Watch`] counts while it is alive, and [`watchers`] is
    /// what the metrics sampler asks before doing any work.
    ///
    /// The distinction exists because "is anyone listening?" cannot be answered
    /// by `subscriber_count`: the bookkeeper subscribes for the life of the
    /// engine, so that count is never zero and the metrics sampler's
    /// `== 0` skip was dead code. A daemon with two thousand feeds and nothing
    /// attached still listed the whole source table, counted the items and
    /// polled every exporter's health, every two seconds, for ever.
    ///
    /// [`watchers`]: Self::watchers
    pub fn watch(&self) -> Watch {
        self.watchers
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Watch {
            rx: self.tx.subscribe(),
            guard: WatchGuard {
                watchers: self.watchers.clone(),
            },
        }
    }

    /// How many outside observers are attached. See [`watch`](Self::watch).
    pub fn watchers(&self) -> usize {
        self.watchers.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A subscription that counts, for as long as it is held.
///
/// Take the receiver with [`into_parts`](Self::into_parts) when something else
/// needs to own it — the guard must be kept alive alongside it, or the count
/// drops while the stream is still running.
#[derive(Debug)]
pub struct Watch {
    rx: broadcast::Receiver<Event>,
    /// The count is held by the guard, so handing the receiver away without it
    /// is a visible act rather than an accident.
    guard: WatchGuard,
}

impl Watch {
    /// The receiver, and the guard that must be kept alive alongside it.
    pub fn into_parts(self) -> (broadcast::Receiver<Event>, WatchGuard) {
        (self.rx, self.guard)
    }

    pub async fn recv(&mut self) -> std::result::Result<Event, broadcast::error::RecvError> {
        self.rx.recv().await
    }
}

/// Keeps an observer counted. Dropping it says the observer has gone.
#[derive(Debug)]
pub struct WatchGuard {
    watchers: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.watchers
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(capacity::EVENTS)
    }
}

/// The sending halves of the engine's channels, handed to the lanes that feed them.
#[derive(Clone)]
pub struct Channels {
    pub jobs: mpsc::Sender<FetchJob>,
    pub results: mpsc::Sender<DownloadResult>,
    pub merged: mpsc::Sender<Batch>,
    pub exported: mpsc::Sender<Batch>,
    pub commands: mpsc::Sender<SchedulerCmd>,
    pub events: EventBus,
}

/// The receiving halves, each consumed by exactly one lane task.
pub struct ChannelReceivers {
    pub jobs: mpsc::Receiver<FetchJob>,
    pub results: mpsc::Receiver<DownloadResult>,
    pub merged: mpsc::Receiver<Batch>,
    pub exported: mpsc::Receiver<Batch>,
    pub commands: mpsc::Receiver<SchedulerCmd>,
}

/// Build every channel the engine needs, with the given capacities.
pub fn channels(caps: Capacities) -> (Channels, ChannelReceivers) {
    let (jobs_tx, jobs_rx) = mpsc::channel(caps.fetch_jobs);
    let (results_tx, results_rx) = mpsc::channel(caps.download_results);
    let (merged_tx, merged_rx) = mpsc::channel(caps.batches);
    let (exported_tx, exported_rx) = mpsc::channel(caps.batches);
    let (cmd_tx, cmd_rx) = mpsc::channel(caps.scheduler_cmds);

    (
        Channels {
            jobs: jobs_tx,
            results: results_tx,
            merged: merged_tx,
            exported: exported_tx,
            commands: cmd_tx,
            events: EventBus::new(caps.events),
        },
        ChannelReceivers {
            jobs: jobs_rx,
            results: results_rx,
            merged: merged_rx,
            exported: exported_rx,
            commands: cmd_rx,
        },
    )
}

/// Channel capacities, from `[engine]` in the config.
///
/// `deny_unknown_fields` matters here as much as anywhere: without it a typo
/// like `fetch_job` silently kept the default while the user watched jobs keep
/// being dropped, with no diagnostic — and every other config section rejects
/// the same mistake loudly.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capacities {
    pub fetch_jobs: usize,
    pub download_results: usize,
    pub batches: usize,
    pub events: usize,
    pub scheduler_cmds: usize,
}

impl Capacities {
    /// Every capacity, paired with its config key, for validation and messages.
    pub fn entries(&self) -> [(&'static str, usize); 5] {
        [
            ("fetch_jobs", self.fetch_jobs),
            ("download_results", self.download_results),
            ("batches", self.batches),
            ("events", self.events),
            ("scheduler_cmds", self.scheduler_cmds),
        ]
    }
}

impl Default for Capacities {
    fn default() -> Self {
        Self {
            fetch_jobs: capacity::FETCH_JOBS,
            download_results: capacity::DOWNLOAD_RESULTS,
            batches: capacity::BATCHES,
            events: capacity::EVENTS,
            scheduler_cmds: capacity::SCHEDULER_CMDS,
        }
    }
}
