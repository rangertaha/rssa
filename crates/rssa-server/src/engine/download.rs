//! The Downloaders lane.
//!
//! Consumes [`FetchJob`]s and runs every downloader the source names against
//! it, concurrently. Each downloader reports separately so the merge task can
//! wait for exactly the right number of results.
//!
//! Two limits apply: a global one on fetches in flight, and a per-host one, so
//! rssa does not open twenty connections to one publisher just because that
//! publisher happens to own twenty of the tracked feeds.

use rssa_core::bus::{Channels, DownloadError, Event, FetchJob};
use rssa_core::config::SchedulerConfig;
use rssa_core::plugin::{FetchCtx, HttpClientRef, PluginConfig, Target};
use rssa_core::registry::Registry;
use rssa_core::Error;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

/// Shared state for the downloader pool.
pub struct Pool {
    registry: Arc<Registry>,
    http: HttpClientRef,
    config: SchedulerConfig,
    /// Global cap on fetches in flight.
    global: Arc<Semaphore>,
    /// Per-host caps, created on demand.
    per_host: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
    /// Downloader options from the config, layered under each URI's own.
    downloader_configs: Arc<HashMap<String, PluginConfig>>,
    /// The downloaders the config allows to run. Separate from the options map
    /// because "no options" and "not allowed" were the same thing once, and a
    /// disabled plugin ran with an empty config.
    enabled_downloaders: Arc<std::collections::HashSet<String>>,
}

/// How many per-host semaphores to keep. See [`Pool::host_semaphore`].
const MAX_TRACKED_HOSTS: usize = 4096;

impl Pool {
    pub fn new(
        registry: Arc<Registry>,
        http: HttpClientRef,
        config: SchedulerConfig,
        downloader_configs: HashMap<String, PluginConfig>,
        enabled_downloaders: std::collections::HashSet<String>,
    ) -> Self {
        let global = Arc::new(Semaphore::new(config.max_concurrent));
        Self {
            registry,
            http,
            config,
            global,
            per_host: Arc::new(Mutex::new(HashMap::new())),
            downloader_configs: Arc::new(downloader_configs),
            enabled_downloaders: Arc::new(enabled_downloaders),
        }
    }

    /// Fetches currently in flight, for the TUI's meter.
    pub fn in_flight(&self) -> u32 {
        (self.config.max_concurrent - self.global.available_permits()) as u32
    }

    pub fn limit(&self) -> u32 {
        self.config.max_concurrent as u32
    }

    async fn host_semaphore(&self, host: &str) -> Arc<Semaphore> {
        let mut map = self.per_host.lock().await;

        // Bounded, because the keys are not ours: discovery creates URIs
        // from hosts named in a publisher's markup, and this map only ever
        // grew — one entry per host, for the life of a process meant to run
        // for months. Entries nobody is holding are dropped when it fills; a
        // host being fetched right now has an `Arc` outstanding and stays. The
        // robots cache is bounded for the same reason.
        if map.len() >= MAX_TRACKED_HOSTS && !map.contains_key(host) {
            map.retain(|_, sem| Arc::strong_count(sem) > 1);
        }

        map.entry(host.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.config.per_host_concurrent)))
            .clone()
    }
}

/// Run the downloader lane until its input closes or it is cancelled.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    pool: Arc<Pool>,
    mut jobs: mpsc::Receiver<FetchJob>,
    channels: Channels,
    cancel: CancellationToken,
    store: rssa_store::Store,
    // Whether discovery may track what it finds — see
    // `runs::discovery_downloader_enabled`.
    discovery_enabled: bool,
    // Whether push is usable. When it is not, a declared hub is not written
    // down at all: a `subscription` row nothing will ever act on is a record
    // that reads as "we are subscribed to this" and means nothing.
    websub_enabled: bool,
    // What goes into an item's key — `[items]` in the config.
    identity: rssa_plugins::item::Identity,
) {
    let mut tasks = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            biased;

            _ = cancel.cancelled() => break,

            // Reap finished fetches so the set does not grow without bound.
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}

            // ADMITTED ONLY WHEN THERE IS ROOM TO RUN IT.
            //
            // This arm used to have no guard, so the lane emptied the channel
            // as fast as the scheduler filled it and spawned a task per job.
            // Every one of those tasks then waited on the per-host and global
            // semaphores — so the backlog was real, and it was somewhere with
            // no meter on it. Four things followed, and all four were confusing
            // on their own:
            //
            // * `queue_depth` read ZERO while every run took a minute. It
            //   measures the channel, and the channel was always empty.
            // * `[engine].fetch_jobs` bounded nothing. Its own documentation
            //   says "raise it if the TUI shows jobs being dropped", and
            //   `JobDropped { QueueFull }` could essentially never fire.
            // * Nothing bounded the spawned set. A stampede of 1,661 feeds
            //   spawned 1,661 tasks, each holding its job, with no configured
            //   limit anywhere in the way.
            // * `RunStarted` is published inside the task, so a run's recorded
            //   duration was mostly time spent queuing. A publisher that
            //   answered in 200ms was recorded as a 60-second run, which makes
            //   the run history useless for spotting a slow one.
            //
            // Waiting for room here puts the backlog back in the channel, where
            // it is bounded, metered, and drops loudly when it overflows.
            job = jobs.recv(), if tasks.len() < pool.config.max_concurrent => {
                let Some(job) = job else { break };
                let pool = pool.clone();
                let channels = channels.clone();
                let cancel = cancel.clone();
                let store = store.clone();
                let identity = identity.clone();
                tasks.spawn(async move {
                    run_job(
                        pool,
                        job,
                        channels,
                        cancel,
                        store,
                        discovery_enabled,
                        websub_enabled,
                        identity,
                    )
                    .await;
                });
            }
        }
    }

    // Let fetches already in flight finish rather than cutting them off.
    while tasks.join_next().await.is_some() {}
}

/// Run every downloader a source names, concurrently, reporting each separately.
#[allow(clippy::too_many_arguments)]
async fn run_job(
    pool: Arc<Pool>,
    job: FetchJob,
    channels: Channels,
    cancel: CancellationToken,
    store: rssa_store::Store,
    discovery_enabled: bool,
    websub_enabled: bool,
    identity: rssa_plugins::item::Identity,
) {
    let source = job.uri.clone();

    let names: Vec<String> = if source.downloaders.is_empty() {
        pool.config.default_downloaders.clone()
    } else {
        source.downloaders.clone()
    };

    if names.is_empty() {
        tracing::warn!(source = %source.id, "no downloaders configured; skipping");
        return;
    }

    channels.events.publish(Event::RunStarted {
        run_id: job.run_id,
        uri: source.id.clone(),
        url: source.url.to_string(),
        trigger: job.trigger,
        at: chrono::Utc::now(),
    });

    let host = source.url.host_str().unwrap_or_default().to_string();
    let host_sem = pool.host_semaphore(&host).await;
    let expected = names.len();

    // The report is sent from the JOIN loop, not from inside the task.
    //
    // Merge completes a run by counting reports against `expected`, so a task
    // that ends without sending one leaves that run in the pending map for
    // ever: no `RunFinished`, a `run` row stuck at `status = running` until
    // retention removes it a month later, and the URI's health never
    // updated. Two ways to end without reporting were reachable — a panic
    // inside a downloader (the `JoinSet` result was discarded with
    // `.is_some()`, so nothing even logged it), and an early `return` when a
    // semaphore was closed.
    //
    // Sending from the join loop makes "every spawned downloader reports
    // exactly once" a property of the structure rather than of every path
    // through the task body.
    let mut set = tokio::task::JoinSet::new();
    let mut names_by_task: HashMap<tokio::task::Id, String> = HashMap::new();

    for name in names {
        let pool = pool.clone();
        let source = source.clone();
        let host_sem = host_sem.clone();
        let cancel = cancel.clone();
        let run_id = job.run_id;
        let for_task = name.clone();

        let handle = set.spawn(async move {
            // Per-host permit FIRST, then the global one.
            //
            // The other order let a task hold a global permit while queuing for
            // a host permit, so twenty feeds on one publisher could take the
            // whole global budget and stall every other host behind them —
            // with `per_host_concurrent = 2` and `max_concurrent = 16`, one busy
            // publisher blocked all sixteen slots while two fetches were
            // actually on the wire. It also made the TUI's in-flight meter read
            // full while the engine was idle, since that counts global permits.
            let _host = host_sem.acquire_owned().await;
            let _global = pool.global.clone().acquire_owned().await;
            if _host.is_err() || _global.is_err() {
                // Shutting down. Not the URI's failure.
                return Err(Error::cancelled(&for_task));
            }

            fetch_one(&pool, &for_task, &source, run_id, cancel).await
        });
        names_by_task.insert(handle.id(), name);
    }

    let mut assembly =
        super::runs::Assembly::new(source.id.clone(), source.domain.clone(), expected, identity);

    while let Some(joined) = set.join_next_with_id().await {
        let (id, outcome) = match joined {
            Ok((id, outcome)) => (id, outcome.map_err(|e| DownloadError::from(&e))),
            Err(e) => {
                let id = e.id();
                // A panic in a downloader is our bug or a malformed document it
                // could not survive — either way not the publisher refusing us,
                // so it is `Fault::Ours` and the source is not driven up the
                // backoff curve for it.
                //
                // `transient: true` alone did NOT achieve that: it only skips
                // the permanent head start, and the bookkeeper still recorded a
                // failure and a backoff. A parser bug on one publisher's
                // document therefore walked that feed to the six-hour maximum,
                // one poll at a time, for a fault of ours.
                tracing::error!(run = %job.run_id, "a downloader task ended abnormally: {e}");
                (
                    id,
                    Err(DownloadError {
                        message: format!("the downloader task ended abnormally: {e}"),
                        transient: true,
                        cancelled: false,
                        fault: rssa_core::bus::Fault::Ours,
                    }),
                )
            }
        };

        let name = names_by_task
            .remove(&id)
            .unwrap_or_else(|| "unknown".to_string());

        // Absorbed here rather than sent to a merge lane.
        //
        // This loop drains every downloader of ONE job, so it already knows
        // when the run is complete. Sending each outcome to another task meant
        // that task keeping a map of runs in flight and counting reports
        // against an expected total, purely to rediscover what this loop never
        // stopped knowing.
        assembly
            .absorb(
                name,
                outcome,
                &store,
                &channels.commands,
                &channels.events,
                discovery_enabled,
                websub_enabled,
            )
            .await;
    }

    // Every downloader has reported. Deciding the run and emitting its batch is
    // the only part that was ever about the run rather than about one fetch.
    assembly
        .finish(job.run_id, &store, &channels.events, &channels.merged)
        .await;
}

/// Build one downloader and run it, under the configured timeout.
async fn fetch_one(
    pool: &Pool,
    name: &str,
    source: &Arc<rssa_core::model::Uri>,
    run_id: uuid::Uuid,
    cancel: CancellationToken,
) -> rssa_core::Result<rssa_core::plugin::Fetched> {
    // Registered first, then enabled — in that order.
    //
    // The other way round, a downloader this build does not have was reported
    // as "switched off in the configuration", because the enabled set is built
    // from the registry's names. An operator following that advice added
    // `enabled = true` for a plugin that does not exist, and `preflight` then
    // refused to start the daemon at all. A message that sends someone to fix
    // the wrong thing is worse than no message.
    if !pool.registry.has_downloader(name) {
        return Err(Error::UnknownPlugin {
            kind: "downloader",
            name: name.to_string(),
        });
    }

    // A downloader the config has switched off does not run.
    //
    // It used to: `downloader_configs` holds only the ENABLED sections, and a
    // name missing from it fell through to `unwrap_or_default()`, so a disabled
    // plugin ran with an empty config — no `items_path`, no API key — and the
    // 401 that came back was charged to the publisher on every poll. Dropping
    // a plugin's options and dropping the plugin were the same line.
    if !pool.enabled_downloaders.contains(name) {
        return Err(Error::config(format!(
            "`{name}` is switched off in the configuration, so {} was not fetched \
             with it. Set `enabled = true` under `[downloaders.{name}]`, or take \
             it off this feed.",
            source.url
        )));
    }

    // Global options for this downloader, with the URI's own layered on top.
    let base = pool
        .downloader_configs
        .get(name)
        .cloned()
        .unwrap_or_default();
    let config = match source.config.get(name) {
        Some(overlay) => base.merged_with(overlay),
        None => base,
    };

    let downloader = pool.registry.downloader(name, &config)?;

    let ctx = FetchCtx {
        http: pool.http.clone(),
        run_id,
        cancel: cancel.clone(),
    };
    let target = Target {
        uri: source,
        url: &source.url,
    };

    let fetch = downloader.fetch(&ctx, &target);

    tokio::select! {
        biased;
        // Not a failure: see `Error::Cancelled`. Recording this as one gave
        // every feed mid-fetch at restart a failure and a backoff.
        _ = cancel.cancelled() => Err(Error::cancelled(name)),
        result = tokio::time::timeout(pool.config.timeout, fetch) => match result {
            Ok(r) => r,
            // Charged to the publisher, and that is now defensible: the
            // config validator refuses a job budget that cannot hold two
            // sequential requests, so reaching this means the host really was
            // slower than several times its own HTTP timeout — not that our
            // arithmetic was wrong.
            Err(_) => Err(Error::transient(
                name,
                anyhow::anyhow!(
                    "timed out after {:?} (scheduler.timeout); one request may \
                     take up to http.timeout, and a job is several",
                    pool.config.timeout
                ),
            )),
        },
    }
}
