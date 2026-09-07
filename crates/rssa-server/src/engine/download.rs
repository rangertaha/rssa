//! The Downloaders lane.
//!
//! Consumes [`FetchJob`]s and runs every downloader the source names against
//! it, concurrently. Each downloader reports separately so the merge task can
//! wait for exactly the right number of results.
//!
//! Two limits apply: a global one on fetches in flight, and a per-host one, so
//! rssa does not open twenty connections to one publisher just because that
//! publisher happens to own twenty of the tracked feeds.

use rssa_core::bus::{Channels, DownloadError, DownloadResult, Event, FetchJob};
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
    /// Downloader options from the config, layered under each source's own.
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

        // Bounded, because the keys are not ours: discovery creates sources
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
pub async fn run(
    pool: Arc<Pool>,
    mut jobs: mpsc::Receiver<FetchJob>,
    channels: Channels,
    cancel: CancellationToken,
) {
    let mut tasks = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            biased;

            _ = cancel.cancelled() => break,

            // Reap finished fetches so the set does not grow without bound.
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}

            job = jobs.recv() => {
                let Some(job) = job else { break };
                let pool = pool.clone();
                let channels = channels.clone();
                let cancel = cancel.clone();
                tasks.spawn(async move {
                    run_job(pool, job, channels, cancel).await;
                });
            }
        }
    }

    // Let fetches already in flight finish rather than cutting them off.
    while tasks.join_next().await.is_some() {}
}

/// Run every downloader a source names, concurrently, reporting each separately.
async fn run_job(pool: Arc<Pool>, job: FetchJob, channels: Channels, cancel: CancellationToken) {
    let source = job.source.clone();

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
        source: source.id.clone(),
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
    // retention removes it a month later, and the source's health never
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
                // Shutting down. Not the source's failure.
                return Err(Error::cancelled(&for_task));
            }

            fetch_one(&pool, &for_task, &source, run_id, cancel).await
        });
        names_by_task.insert(handle.id(), name);
    }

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

        let _ = channels
            .results
            .send(DownloadResult {
                run_id: job.run_id,
                source: source.id.clone(),
                domain: source.domain.clone(),
                downloader: name,
                expected,
                outcome,
            })
            .await;
    }
}

/// Build one downloader and run it, under the configured timeout.
async fn fetch_one(
    pool: &Pool,
    name: &str,
    source: &Arc<rssa_core::model::Source>,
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

    // Global options for this downloader, with the source's own layered on top.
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
        source,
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
            Err(_) => Err(Error::transient(
                name,
                anyhow::anyhow!("timed out after {:?}", pool.config.timeout),
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rssa_core::model::{DomainId, Source, SourceId, SourceStatus, Trigger};
    use rssa_core::plugin::{Downloader, DownloaderFactory, Fetched, PluginKind, PluginMeta};

    static PANICKY: PluginMeta = PluginMeta {
        name: "panicky",
        kind: PluginKind::Downloader,
        version: "0",
        description: "a downloader that panics, which one day one of them will",
    };

    struct Panicky;

    #[async_trait::async_trait]
    impl Downloader for Panicky {
        async fn fetch(&self, _ctx: &FetchCtx, _target: &Target<'_>) -> rssa_core::Result<Fetched> {
            panic!("a malformed document this downloader could not survive");
        }
    }

    struct PanickyFactory;

    impl DownloaderFactory for PanickyFactory {
        fn meta(&self) -> &'static PluginMeta {
            &PANICKY
        }
        fn build(&self, _cfg: &PluginConfig) -> rssa_core::Result<Arc<dyn Downloader>> {
            Ok(Arc::new(Panicky))
        }
    }

    fn a_source() -> Source {
        Source {
            id: SourceId::new("s1"),
            domain: DomainId::new("d1"),
            parent: None,
            url: url::Url::parse("https://example.com/feed.xml").unwrap(),
            title: None,
            downloaders: vec!["panicky".into()],
            schedules: vec!["@hourly".into()],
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// A downloader that panics must still complete its run.
    ///
    /// Merge completes a run by counting reports against `expected`. A task
    /// that ends without sending one leaves the run in the pending map for
    /// ever: no `RunFinished`, a `run` row stuck at `status = running` until
    /// retention removes it a month later, the source's health never updated,
    /// and one more permanent map entry on every poll that panics. The
    /// `JoinSet` result was discarded with `.is_some()`, so nothing logged it
    /// either.
    #[tokio::test]
    async fn a_downloader_that_panics_still_reports_its_run() {
        let registry = Arc::new(
            Registry::builder()
                .downloaders(vec![Arc::new(PanickyFactory) as Arc<dyn DownloaderFactory>])
                .build()
                .unwrap(),
        );
        let pool = Arc::new(Pool::new(
            registry,
            Arc::new(rssa_plugins::http::FakeHttpClient::new()),
            SchedulerConfig::default(),
            HashMap::new(),
            std::collections::HashSet::from(["panicky".to_string()]),
        ));

        let (channels, mut receivers) =
            rssa_core::bus::channels(rssa_core::bus::Capacities::default());
        let job = FetchJob::new(Arc::new(a_source()), Trigger::Manual, None);
        let run_id = job.run_id;

        run_job(pool, job, channels, CancellationToken::new()).await;

        let report =
            tokio::time::timeout(std::time::Duration::from_secs(5), receivers.results.recv())
                .await
                .expect("a report must arrive; without one the run never completes")
                .expect("the channel is open");

        assert_eq!(report.run_id, run_id);
        assert_eq!(report.expected, 1, "merge waits for exactly this many");
        let err = report.outcome.expect_err("the downloader panicked");
        assert!(err.transient, "a panic might succeed on the next document");
        assert_eq!(
            err.fault,
            rssa_core::bus::Fault::Ours,
            "a panic is our bug or a document we could not survive, not the \
             publisher refusing us — and only `Fault::Ours` keeps it off the \
             source's record. This assertion used to be on `transient` alone, \
             which does NOT spare the source: the bookkeeper records a failure \
             and a backoff for a transient fault too, so a parser bug walked a \
             healthy feed to the six-hour maximum one poll at a time."
        );
    }
}
