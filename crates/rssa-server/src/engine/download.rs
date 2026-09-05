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
use rssa_core::model::{Domain, Trigger};
use rssa_core::plugin::{FetchCtx, HttpClientRef, PluginConfig, Target};
use rssa_core::registry::Registry;
use rssa_core::Error;
use rssa_store::repo::DomainKey;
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
}

impl Pool {
    pub fn new(
        registry: Arc<Registry>,
        http: HttpClientRef,
        config: SchedulerConfig,
        downloader_configs: HashMap<String, PluginConfig>,
    ) -> Self {
        let global = Arc::new(Semaphore::new(config.max_concurrent));
        Self {
            registry,
            http,
            config,
            global,
            per_host: Arc::new(Mutex::new(HashMap::new())),
            downloader_configs: Arc::new(downloader_configs),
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
    domains: Arc<Mutex<HashMap<rssa_core::model::SourceId, Domain>>>,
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
                let domains = domains.clone();
                let cancel = cancel.clone();
                tasks.spawn(async move {
                    run_job(pool, job, channels, domains, cancel).await;
                });
            }
        }
    }

    // Let fetches already in flight finish rather than cutting them off.
    while tasks.join_next().await.is_some() {}
}

/// Run every downloader a source names, concurrently, reporting each separately.
async fn run_job(
    pool: Arc<Pool>,
    job: FetchJob,
    channels: Channels,
    domains: Arc<Mutex<HashMap<rssa_core::model::SourceId, Domain>>>,
    cancel: CancellationToken,
) {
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

    // A source registers its domain when it is created, so the map is normally
    // a hit. The stand-in covers the gap between a source appearing and its
    // registration being seen; its host comes from `DomainKey` rather than from
    // `host_str()` so that a stand-in for `host:8099` is not stamped onto items
    // as plain `host`, which would file them under a different domain than the
    // record the source actually belongs to.
    let domain = domains
        .lock()
        .await
        .get(&source.id)
        .cloned()
        .unwrap_or_else(|| Domain {
            id: source.domain.clone(),
            host: DomainKey::of(&source.url)
                .map(|key| key.to_string())
                .unwrap_or_default(),
            title: None,
            enabled: true,
            tags: Vec::new(),
            created_at: chrono::Utc::now(),
        });

    // Politeness is owed to the machine answering, so this limit is keyed on
    // the host alone: two ports on one server are still one server.
    let host = source.url.host_str().unwrap_or_default().to_string();
    let host_sem = pool.host_semaphore(&host).await;
    let expected = names.len();

    let mut set = tokio::task::JoinSet::new();
    for name in names {
        let pool = pool.clone();
        let source = source.clone();
        let domain = domain.clone();
        let host_sem = host_sem.clone();
        let results = channels.results.clone();
        let cancel = cancel.clone();
        let run_id = job.run_id;

        set.spawn(async move {
            // Both permits are held for the whole fetch; the global one bounds
            // total work, the per-host one is politeness to the publisher.
            let _global = match pool.global.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };
            let _host = match host_sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };

            let started = std::time::Instant::now();
            let outcome = fetch_one(&pool, &name, &source, &domain, run_id, cancel).await;

            let _ = results
                .send(DownloadResult {
                    run_id,
                    source: source.id.clone(),
                    domain: source.domain.clone(),
                    downloader: name,
                    expected,
                    outcome: outcome.map_err(|e| DownloadError::from(&e)),
                    elapsed: started.elapsed(),
                })
                .await;
        });
    }

    while set.join_next().await.is_some() {}
}

/// Build one downloader and run it, under the configured timeout.
async fn fetch_one(
    pool: &Pool,
    name: &str,
    source: &Arc<rssa_core::model::Source>,
    domain: &Domain,
    run_id: uuid::Uuid,
    cancel: CancellationToken,
) -> rssa_core::Result<rssa_core::plugin::Fetched> {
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
        domain,
        url: &source.url,
    };

    let fetch = downloader.fetch(&ctx, &target);

    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::transient(
            name,
            anyhow::anyhow!("cancelled during shutdown"),
        )),
        result = tokio::time::timeout(pool.config.timeout, fetch) => match result {
            Ok(r) => r,
            Err(_) => Err(Error::transient(
                name,
                anyhow::anyhow!("timed out after {:?}", pool.config.timeout),
            )),
        },
    }
}

/// Whether a trigger came from a person, for logging.
pub fn is_manual(trigger: Trigger) -> bool {
    matches!(trigger, Trigger::Manual)
}
