//! The engine: the four lanes, wired together with tokio channels.
//!
//! ```text
//! Scheduler --jobs--> Downloaders --results--> Merge --merged--> Pipeline --exported--> Exporters
//! ```
//!
//! Each lane is an independent task. They share nothing but the channels and a
//! [`CancellationToken`], which is what makes shutdown orderly: cancel the
//! scheduler, and the lanes drain in order as their inputs close.

pub mod bookkeeper;
pub mod download;
pub mod export;
pub mod merge;
pub mod pipeline;
pub mod retention;
pub mod scheduler;

use rssa_core::bus::{self, Channels, EventBus, Metrics, SchedulerCmd};
use rssa_core::config::Config;
use rssa_core::model::{Domain, DomainId, SourceId, Topic};
use rssa_core::plugin::HttpClientRef;
use rssa_core::registry::Registry;
use rssa_core::{Error, Result};
use rssa_plugins::http::ReqwestClient;
use rssa_store::Store;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

/// A running engine. Cloneable handle; the API holds one.
#[derive(Clone)]
pub struct Engine {
    pub store: Store,
    pub config: Arc<Config>,
    pub registry: Arc<Registry>,
    pub events: EventBus,
    commands: mpsc::Sender<SchedulerCmd>,
    topics: Arc<RwLock<Arc<Vec<Topic>>>>,
    domains: Arc<Mutex<HashMap<SourceId, Domain>>>,
    pool: Arc<download::Pool>,
    started: std::time::Instant,
    cancel: CancellationToken,
    jobs_capacity: usize,
    jobs: mpsc::Sender<bus::FetchJob>,
}

impl Engine {
    /// Build every lane and start it.
    ///
    /// Returns the handle and a join set the caller awaits for shutdown.
    pub async fn start(
        store: Store,
        config: Arc<Config>,
        registry: Arc<Registry>,
        cancel: CancellationToken,
    ) -> Result<(Engine, tokio::task::JoinSet<()>)> {
        validate_plugin_names(&config, &registry)?;

        let (channels, receivers) = bus::channels(config.engine);

        // `[http].respect_robots` is enforced by wrapping the client, so every
        // downloader is covered rather than each having to opt in.
        let transport: HttpClientRef = Arc::new(ReqwestClient::new(&config.http)?);
        let http: HttpClientRef = if config.http.respect_robots {
            Arc::new(rssa_plugins::http::RobotsAwareClient::new(
                transport,
                config.http.user_agent.clone(),
            ))
        } else {
            tracing::warn!("http.respect_robots is off; rssa will fetch disallowed paths");
            transport
        };

        // Downloader options from the config, layered under each source's own.
        let downloader_configs: HashMap<String, rssa_core::plugin::PluginConfig> = config
            .enabled_downloaders()
            .map(|(name, section)| (name.clone(), section.plugin_config()))
            .collect();

        let pool = Arc::new(download::Pool::new(
            registry.clone(),
            http.clone(),
            config.scheduler.clone(),
            downloader_configs,
        ));

        // Build the stage chain once, in the configured order.
        let mut stages = Vec::new();
        for name in &config.pipeline.stages {
            stages.push(registry.stage(name, &config.stage_config(name))?);
        }

        let topics = Arc::new(RwLock::new(Arc::new(store.topics().list().await?)));
        let pipeline = Arc::new(pipeline::Pipeline::new(
            stages,
            http.clone(),
            topics.clone(),
        ));

        // Build the exporters.
        let mut exporters = Vec::new();
        for (name, section) in config.enabled_exporters() {
            let exporter = registry.exporter(name, &section.plugin_config())?;
            exporters.push(export::Named {
                name: name.clone(),
                exporter,
                is_primary: name == rssa_plugins::exporters::store::NAME,
            });
        }
        let exporters = Arc::new(exporters);

        // Downloaders are handed the full `Domain` record; sources created
        // later register theirs through `register_domain`.
        let domains = Arc::new(Mutex::new(build_domain_map(&store).await?));

        tracing::info!(
            stages = ?pipeline.stage_names(),
            exporters = ?exporters.iter().map(|e| &e.name).collect::<Vec<_>>(),
            "engine starting"
        );

        let mut tasks = tokio::task::JoinSet::new();

        tasks.spawn(scheduler_lane(
            store.clone(),
            config.clone(),
            channels.clone(),
            receivers.commands,
            cancel.clone(),
        ));

        tasks.spawn(download::run(
            pool.clone(),
            receivers.jobs,
            channels.clone(),
            domains.clone(),
            cancel.clone(),
        ));

        tasks.spawn(merge::run(
            receivers.results,
            channels.merged.clone(),
            channels.commands.clone(),
            channels.events.clone(),
            store.clone(),
            domains.clone(),
            cancel.clone(),
        ));

        tasks.spawn(pipeline::run(
            pipeline,
            receivers.merged,
            channels.exported.clone(),
            channels.events.clone(),
            cancel.clone(),
        ));

        // Subscribed before any lane can publish, so no run is missed.
        tasks.spawn(bookkeeper::run(
            store.clone(),
            config.scheduler.backoff.clone(),
            channels.events.clone(),
            cancel.clone(),
        ));

        tasks.spawn(export::run(
            exporters,
            receivers.exported,
            channels.events.clone(),
            store.clone(),
            cancel.clone(),
        ));

        let engine = Engine {
            store: store.clone(),
            config: config.clone(),
            registry,
            events: channels.events.clone(),
            commands: channels.commands.clone(),
            topics,
            domains,
            pool: pool.clone(),
            started: std::time::Instant::now(),
            cancel: cancel.clone(),
            jobs_capacity: config.engine.fetch_jobs,
            jobs: channels.jobs.clone(),
        };

        tasks.spawn(retention::run(
            store.clone(),
            config.retention.clone(),
            cancel.clone(),
        ));

        tasks.spawn(metrics_lane(
            engine.clone(),
            channels.events.clone(),
            cancel,
        ));

        Ok((engine, tasks))
    }

    /// Tell the scheduler that a source changed, so it re-plans without a restart.
    pub async fn notify(&self, cmd: SchedulerCmd) {
        if self.commands.send(cmd).await.is_err() {
            tracing::debug!("scheduler is gone; command dropped");
        }
    }

    /// Re-read topics into the pipeline's context after a topic changes.
    pub async fn refresh_topics(&self) -> Result<()> {
        let topics = self.store.topics().list().await?;
        *self.topics.write().await = Arc::new(topics);
        Ok(())
    }

    /// Register a source's domain so items get stamped correctly.
    pub async fn register_domain(&self, source: SourceId, domain: Domain) {
        self.domains.lock().await.insert(source, domain);
    }

    pub fn uptime(&self) -> std::time::Duration {
        self.started.elapsed()
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// A snapshot of the live counters, for `GET /api/v1/stats` and the TUI.
    pub async fn metrics(&self) -> Metrics {
        let sources = self.store.sources().list().await.unwrap_or_default();
        let items_total = self.store.items().count().await.unwrap_or(0);
        let since = chrono::Utc::now() - chrono::Duration::minutes(5);
        let recent = self.store.items().count_since(since).await.unwrap_or(0);

        Metrics {
            fetches_active: self.pool.in_flight(),
            fetches_limit: self.pool.limit(),
            queue_depth: (self.jobs_capacity - self.jobs.capacity()) as u32,
            queue_capacity: self.jobs_capacity as u32,
            items_per_min: recent as f64 / 5.0,
            error_rate: error_rate(&sources),
            sources_total: sources.len() as u64,
            sources_failing: sources
                .iter()
                .filter(|s| s.status == rssa_core::model::SourceStatus::Error)
                .count() as u64,
            sources_backoff: sources
                .iter()
                .filter(|s| s.status == rssa_core::model::SourceStatus::Backoff)
                .count() as u64,
            items_total,
            uptime_secs: self.uptime().as_secs(),
        }
    }
}

fn error_rate(sources: &[rssa_core::model::Source]) -> f64 {
    use rssa_core::model::SourceStatus;
    if sources.is_empty() {
        return 0.0;
    }
    let bad = sources
        .iter()
        .filter(|s| matches!(s.status, SourceStatus::Error | SourceStatus::Backoff))
        .count();
    bad as f64 / sources.len() as f64
}

/// Reject unknown plugin names at startup rather than at the first fetch.
fn validate_plugin_names(config: &Config, registry: &Registry) -> Result<()> {
    for name in &config.pipeline.stages {
        if !registry.has_stage(name) {
            return Err(Error::config(format!(
                "pipeline.stages names `{name}`, which is not a registered stage. Available: {}",
                registry
                    .names(rssa_core::plugin::PluginKind::Stage)
                    .join(", ")
            )));
        }
    }
    for (name, _) in config.enabled_downloaders() {
        if !registry.has_downloader(name) {
            return Err(Error::config(format!(
                "[downloaders.{name}] is enabled, but no such downloader is registered. \
                 Available: {}",
                registry
                    .names(rssa_core::plugin::PluginKind::Downloader)
                    .join(", ")
            )));
        }
    }
    for (name, _) in config.enabled_exporters() {
        if !registry.has_exporter(name) {
            return Err(Error::config(format!(
                "[exporters.{name}] is enabled, but no such exporter is registered. \
                 Available: {}",
                registry
                    .names(rssa_core::plugin::PluginKind::Exporter)
                    .join(", ")
            )));
        }
    }
    Ok(())
}

/// Which `Domain` record each source belongs to, for stamping onto fetches.
async fn build_domain_map(store: &Store) -> Result<HashMap<SourceId, Domain>> {
    let by_id: HashMap<DomainId, Domain> = store
        .domains()
        .list()
        .await?
        .into_iter()
        .map(|d| (d.id.clone(), d))
        .collect();

    Ok(store
        .sources()
        .list()
        .await?
        .into_iter()
        .filter_map(|source| by_id.get(&source.domain).map(|d| (source.id, d.clone())))
        .collect())
}

async fn scheduler_lane(
    store: Store,
    config: Arc<Config>,
    channels: Channels,
    commands: mpsc::Receiver<SchedulerCmd>,
    cancel: CancellationToken,
) {
    if let Err(e) =
        scheduler::run(store, config.scheduler.clone(), channels, commands, cancel).await
    {
        tracing::error!("scheduler stopped: {e}");
    }
}

/// Publish counters on a timer, driving the TUI's header meters.
async fn metrics_lane(engine: Engine, events: EventBus, cancel: CancellationToken) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                // Nobody is watching; skip the queries entirely.
                if events.subscriber_count() == 0 {
                    continue;
                }
                events.publish(rssa_core::bus::Event::Metrics(engine.metrics().await));
            }
        }
    }
}
