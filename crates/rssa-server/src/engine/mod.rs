//! The engine: five lanes of work, and three tasks that watch, wired together with tokio channels.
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
pub mod lane;
pub mod merge;
pub mod pipeline;
pub mod retention;
pub mod scheduler;

use rssa_core::bus::{self, Channels, EventBus, Metrics, SchedulerCmd};
use rssa_core::config::Config;
use rssa_core::plugin::HttpClientRef;
use rssa_core::registry::Registry;
use rssa_core::{Error, Result};
use rssa_store::Store;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A running engine. Cloneable handle; the API holds one.
#[derive(Clone)]
pub struct Engine {
    pub store: Store,
    pub config: Arc<Config>,
    pub registry: Arc<Registry>,
    pub events: EventBus,
    commands: mpsc::Sender<SchedulerCmd>,
    pool: Arc<download::Pool>,
    /// The exporter instances the engine is actually running.
    ///
    /// Health has to come from these. Building a fresh instance to ask was
    /// meaningless for anything stateful: a `NatsExporter` connects lazily, so
    /// a newly built one always reported "not connected yet" — a healthy broker
    /// looked degraded, and a broker that had genuinely dropped still went
    /// unnoticed, which was the case the health check existed for.
    exporters: Arc<Vec<export::Named>>,
    /// Likewise for the stage chain.
    stages: Arc<pipeline::Pipeline>,
    started: std::time::Instant,
    cancel: CancellationToken,
    /// Cancelled once every work lane has finished draining.
    ///
    /// The bookkeeper waits on this rather than on `cancel`, because it has to
    /// outlive the lanes whose completions it records — they publish as they
    /// drain, and an in-flight fetch is deliberately allowed to finish.
    lanes_done: CancellationToken,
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
    ) -> Result<(
        Engine,
        tokio::task::JoinSet<()>,
        tokio::task::JoinHandle<()>,
    )> {
        preflight(&config, &registry)?;

        let (channels, receivers) = bus::channels(config.engine);

        // `[http].respect_robots` is enforced by wrapping the client, so every
        // downloader is covered rather than each having to opt in.
        // One call, because there is one stack. Assembling it inline here meant
        // it existed nowhere a test could reach, so tests wired a bare
        // transport into `FetchCtx` and never exercised the policy layer — see
        // `rssa_plugins::http::build`.
        let http: HttpClientRef = rssa_plugins::http::build(&config.http)?;

        // Downloader options from the config, layered under each source's own.
        let downloader_configs: HashMap<String, rssa_core::plugin::PluginConfig> = config
            .enabled_downloaders()
            .map(|(name, section)| (name.clone(), section.plugin_config()))
            .collect();

        // Which downloaders may run, decided once — see
        // `Config::downloader_enabled`. Only the names this build actually has:
        // a config section for a plugin that is not installed cannot run
        // either.
        let enabled_downloaders: std::collections::HashSet<String> = registry
            .names(rssa_core::plugin::PluginKind::Downloader)
            .into_iter()
            .filter(|name| config.downloader_enabled(name))
            .map(|name| name.to_string())
            .collect();

        let pool = Arc::new(download::Pool::new(
            registry.clone(),
            http.clone(),
            config.scheduler.clone(),
            downloader_configs,
            enabled_downloaders,
        ));

        // Build the stage chain once, in the configured order.
        let mut stages = Vec::new();
        for name in &config.pipeline.stages {
            stages.push(registry.stage(name, &config.stage_config(name))?);
        }

        let pipeline = Arc::new(pipeline::Pipeline::new(stages, http.clone()));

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

        tracing::info!(
            stages = ?pipeline.stage_names(),
            exporters = ?exporters.iter().map(|e| &e.name).collect::<Vec<_>>(),
            "engine starting"
        );

        // The bookkeeper's subscription, taken before any lane exists — see
        // `bookkeeper::run`. An engine-internal reader, so `subscribe` rather
        // than `watch`, which counts outside observers.
        let events_for_bookkeeper = channels.events.subscribe();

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
            cancel.clone(),
        ));

        tasks.spawn(merge::run(
            receivers.results,
            channels.merged.clone(),
            channels.commands.clone(),
            channels.events.clone(),
            store.clone(),
            merge::discovery_downloader_enabled(&config),
        ));

        tasks.spawn(pipeline::run(
            pipeline.clone(),
            receivers.merged,
            channels.exported.clone(),
            channels.events.clone(),
            lane::drain_budget(&cancel, lane::DRAIN_BUDGET),
        ));

        // Subscribed HERE, before the lanes are spawned — not inside the task,
        // whose first poll happens after them. A broadcast receiver sees only
        // what is sent after it subscribes, so a startup catch-up job could
        // otherwise publish `RunStarted` into a bus nobody was reading and its
        // `run` row would never be written. The comment claiming this had been
        // in place for some time; the subscription had not.
        let lanes_done = CancellationToken::new();
        let recorder = tokio::spawn(bookkeeper::run(
            store.clone(),
            config.scheduler.backoff.clone(),
            events_for_bookkeeper,
            lanes_done.clone(),
        ));

        tasks.spawn(export::run(
            exporters.clone(),
            receivers.exported,
            channels.events.clone(),
            store.clone(),
        ));

        let engine = Engine {
            store: store.clone(),
            config: config.clone(),
            registry,
            events: channels.events.clone(),
            commands: channels.commands.clone(),
            pool: pool.clone(),
            exporters: exporters.clone(),
            stages: pipeline.clone(),
            started: std::time::Instant::now(),
            cancel: cancel.clone(),
            lanes_done: lanes_done.clone(),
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

        Ok((engine, tasks, recorder))
    }

    /// Tell the scheduler that a source changed, so it re-plans without a restart.
    pub async fn notify(&self, cmd: SchedulerCmd) {
        if self.commands.send(cmd).await.is_err() {
            tracing::debug!("scheduler is gone; command dropped");
        }
    }

    pub fn uptime(&self) -> std::time::Duration {
        self.started.elapsed()
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Health of the exporter instances the engine is running, by name.
    pub async fn exporter_health(&self) -> Vec<(String, rssa_core::plugin::Health)> {
        let mut out = Vec::new();
        for named in self.exporters.iter() {
            // Guarded: this runs on the metrics lane, and a plugin panicking
            // there would stop the header meters for the life of the process.
            let health = lane::guarded(&named.name, async { Ok(named.exporter.health().await) })
                .await
                .unwrap_or_else(|e| rssa_core::plugin::Health::Degraded {
                    reason: e.to_string(),
                });
            out.push((named.name.clone(), health));
        }
        out
    }

    /// Health of the live pipeline stages, by name.
    pub async fn stage_health(&self) -> Vec<(String, rssa_core::plugin::Health)> {
        self.stages.health().await
    }

    /// Signal that every work lane has finished, releasing the bookkeeper.
    pub fn lanes_finished(&self) {
        self.lanes_done.cancel();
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
            // `status()`, not the stored column. A feed that failed and was
            // then switched off keeps `error` in the database for ever — it is
            // never fetched again, so nothing can clear it — and used to be
            // counted as failing on the meters and in the error rate
            // permanently, while `GET /api/v1/feeds` reported it disabled.
            sources_failing: sources
                .iter()
                .filter(|s| s.status() == rssa_core::model::SourceStatus::Error)
                .count() as u64,
            sources_backoff: sources
                .iter()
                .filter(|s| s.status() == rssa_core::model::SourceStatus::Backoff)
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
        .filter(|s| matches!(s.status(), SourceStatus::Error | SourceStatus::Backoff))
        .count();
    bad as f64 / sources.len() as f64
}

/// The stage chain has an order, and it is not a preference.
///
/// `pipeline.stages` is a list a user writes, and until this existed the only
/// check was that every name in it was a registered stage. Two orders that pass
/// that check are catastrophic:
///
/// - **No `fingerprint` at all.** Merge leaves `fingerprint` empty for the stage
///   to fill in, and the column is `ASSERT $value != ""` behind a UNIQUE index.
///   Every item then fails to store — and `insert` reports a unique violation as
///   "already had it", because that is the expected outcome on every poll of an
///   unchanged feed. So the daemon starts clean, every run reports nothing new,
///   and the database stays empty for ever, silently.
/// - **`dedupe` before `fingerprint`.** `dedupe` asks the store which of a
///   batch's fingerprints it already has, and they are all empty, so it matches
///   nothing and becomes a no-op. Every already-stored item then pays for every
///   later stage on every poll — with `extract` in the chain that is one
///   outbound article fetch per duplicate per poll, which is the exact cost
///   `docs/pipeline.md` says the ordering exists to avoid.
///
/// Refused at startup, where a misconfiguration is a message rather than a
/// month of missing items.
pub fn validate_stage_order(stages: &[String]) -> Result<()> {
    let position = |name: &str| stages.iter().position(|s| s == name);

    let Some(fingerprint) = position(rssa_plugins::stages::fingerprint::NAME) else {
        return Err(Error::config(format!(
            "pipeline.stages must include `{}`. Without it items have no \
             identity: nothing can be stored and every run reports nothing new.",
            rssa_plugins::stages::fingerprint::NAME
        )));
    };

    // `dedupe` is the only stage that READS the identity, so it is the only one
    // whose position is a correctness question.
    let dedupe = rssa_plugins::stages::dedupe::NAME;
    if let Some(at) = position(dedupe) {
        if at < fingerprint {
            return Err(Error::config(format!(
                "pipeline.stages puts `{dedupe}` before `{}`, which cannot work: \
                 `{dedupe}` compares the identity `{}` computes, and before it \
                 has run there is nothing to compare. It matches nothing and \
                 silently does nothing. Order them the other way round.",
                rssa_plugins::stages::fingerprint::NAME,
                rssa_plugins::stages::fingerprint::NAME
            )));
        }
    }

    // `fields` reads HTML and `normalize` strips it, so the wrong order makes
    // every extraction rule match nothing — silently, which is the failure
    // shape this project keeps designing out. Fatal, not a warning: a rule that
    // never fires looks exactly like a rule that is wrong, and an operator
    // would spend an afternoon on the selector.
    //
    // Unless `extract` runs in between. `extract` replaces `content` with the
    // HTML of the article it fetched, so after it there is markup to select on
    // again — that is the documented way to pull structured data out of a page
    // rather than out of the feed's own fields, and refusing it would make a
    // supported configuration unstartable.
    let fields = rssa_plugins::stages::fields::NAME;
    let normalize = rssa_plugins::stages::normalize::NAME;
    let extract = rssa_plugins::stages::extract::NAME;
    if let (Some(at_fields), Some(at_normalize)) = (position(fields), position(normalize)) {
        let refetched = position(extract).is_some_and(|at| at > at_normalize && at < at_fields);
        if at_fields > at_normalize && !refetched {
            return Err(Error::config(format!(
                "pipeline.stages puts `{fields}` after `{normalize}`, which cannot work: \
                 `{fields}` reads the HTML that `{normalize}` removes, so every \
                 extraction rule would match nothing. Put `{fields}` first, or put \
                 `{extract}` between them so there is a fetched page to read."
            )));
        }
    }

    // `extract` before `dedupe` is a COST, not a fault: it fetches an article
    // per item, including items about to be recognised as already stored. A
    // warning, because refusing to start would turn a wasteful-but-working
    // install into an outage on its next restart — and an earlier version of
    // this function did exactly that, on the additional false premise that
    // `extract` reads the fingerprint. It does not; it reads `content`.
    if let (Some(extract), Some(dedupe)) = (
        position(rssa_plugins::stages::extract::NAME),
        position(dedupe),
    ) {
        if extract < dedupe {
            tracing::warn!(
                "pipeline.stages puts `{}` before `{dedupe}`, so every already-stored \
                 item costs an article fetch on every poll. Moving it after `{dedupe}` \
                 pays that only for items that are actually new.",
                rssa_plugins::stages::extract::NAME
            );
        }
    }

    Ok(())
}

/// Everything the daemon refuses to start on, as one function.
///
/// It exists because these refusals used to be the *body* of `Engine::start` —
/// straight-line code no second caller could run. `rssa server --check`, whose
/// whole job is to answer "will this configuration start?", therefore
/// re-implemented a third of it and answered wrongly: a clean exit 0 for a
/// config the daemon then refused, which under systemd's `Restart=on-failure`
/// is a crash loop the pre-flight check said would not happen.
///
/// So both call this. A rule added here is a rule `--check` gains for free,
/// which is the only arrangement that stays true.
///
/// **Every configured plugin is built, not merely named.** That is where a
/// plugin's own `deny_unknown_fields` and its constructor's checks live — a
/// webhook exporter with no `url`, a stage with a mistyped option. Downloaders
/// were never built at startup at all: they are constructed per fetch, and a
/// bad option there is a *permanent* error, so a typo in `[downloaders.feed]`
/// let the daemon start clean and then failed every feed for ever, backing each
/// one off as though the publisher were broken.
pub fn preflight(config: &Config, registry: &Registry) -> Result<()> {
    validate_plugin_names(config, registry)?;
    validate_stage_order(&config.pipeline.stages)?;

    for (name, section) in config.enabled_downloaders() {
        registry.downloader(name, &section.plugin_config())?;
    }
    for name in &config.pipeline.stages {
        registry.stage(name, &config.stage_config(name))?;
    }
    for (name, section) in config.enabled_exporters() {
        registry.exporter(name, &section.plugin_config())?;
    }

    Ok(())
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

/// Publish counters on a timer, driving the TUI's header meters, and report a
/// plugin whose health has changed.
async fn metrics_lane(engine: Engine, events: EventBus, cancel: CancellationToken) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Only transitions are worth an event. Publishing the current state every
    // tick — or on every request, as an earlier version did — filled the TUI's
    // log with the same line forever.
    let mut last: HashMap<String, rssa_core::plugin::Health> = HashMap::new();
    // Whether this is the first tick that looked at health at all. Read from
    // `last.is_empty()` inside the loop, it stopped being true as soon as the
    // FIRST exporter was inserted — so with two healthy exporters the second
    // one published a spurious health event on startup, which is the noise the
    // suppression exists to prevent.
    let mut first_look = true;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                // Nobody is watching; skip the queries entirely.
                //
                // `watchers()`, not `subscriber_count()`: the bookkeeper
                // subscribes for the life of the engine, so the subscriber
                // count is never zero and this skip never fired. A daemon with
                // two thousand feeds and no client attached listed the whole
                // source table, counted its items and polled every exporter's
                // health every two seconds, for ever.
                if events.watchers() == 0 {
                    continue;
                }
                events.publish(rssa_core::bus::Event::Metrics(engine.metrics().await));

                let health_now = engine.exporter_health().await;
                for (name, health) in health_changes(&mut last, &mut first_look, health_now) {
                    events.publish(rssa_core::bus::Event::PluginHealth {
                        kind: rssa_core::plugin::PluginKind::Exporter,
                        name,
                        health,
                        at: chrono::Utc::now(),
                    });
                }
            }
        }
    }
}

/// Which health readings are worth an event, updating what we last saw.
///
/// Only transitions: publishing the current state every tick filled the TUI's
/// log with the same line for ever. And not the first healthy reading of all —
/// starting up well is not news.
///
/// It is a function rather than four lines in the loop because the "first
/// reading" test was `last.is_empty()` *inside* the loop, and `last` is
/// inserted into by that same loop: with two healthy exporters the first was
/// suppressed, the second published a startup health event that had not
/// happened, and nothing could observe the difference from outside the lane.
fn health_changes(
    last: &mut HashMap<String, rssa_core::plugin::Health>,
    first_look: &mut bool,
    now: Vec<(String, rssa_core::plugin::Health)>,
) -> Vec<(String, rssa_core::plugin::Health)> {
    let starting_up = std::mem::take(first_look);
    let mut out = Vec::new();

    for (name, health) in now {
        if last.get(&name) == Some(&health) {
            continue;
        }
        if !(starting_up && matches!(health, rssa_core::plugin::Health::Ok)) {
            out.push((name.clone(), health.clone()));
        }
        last.insert(name, health);
    }

    out
}

#[cfg(test)]
mod health_change_tests {
    use super::health_changes;
    use rssa_core::plugin::Health;
    use std::collections::HashMap;

    fn ok(name: &str) -> (String, Health) {
        (name.to_string(), Health::Ok)
    }

    #[test]
    fn every_plugin_that_starts_up_healthy_is_silent_not_just_the_first() {
        let mut last = HashMap::new();
        let mut first = true;

        let reported = health_changes(&mut last, &mut first, vec![ok("store"), ok("nats")]);
        assert!(
            reported.is_empty(),
            "starting up well is not news, for either of them: {reported:?}"
        );
        assert_eq!(last.len(), 2, "but both are remembered");
    }

    #[test]
    fn a_change_after_startup_is_reported_once() {
        let mut last = HashMap::new();
        let mut first = true;
        health_changes(&mut last, &mut first, vec![ok("store"), ok("nats")]);

        let degraded = (
            "nats".to_string(),
            Health::Degraded {
                reason: "disconnected".into(),
            },
        );
        let reported = health_changes(&mut last, &mut first, vec![ok("store"), degraded.clone()]);
        assert_eq!(reported, vec![degraded.clone()], "the transition is news");

        let again = health_changes(&mut last, &mut first, vec![ok("store"), degraded]);
        assert!(again.is_empty(), "and saying it again is not");

        let recovered = health_changes(&mut last, &mut first, vec![ok("store"), ok("nats")]);
        assert_eq!(
            recovered,
            vec![ok("nats")],
            "recovery after a failure IS news, unlike recovery from nothing"
        );
    }
}

#[cfg(test)]
mod stage_order_tests {
    use super::validate_stage_order;

    fn stages(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_default_order_is_accepted() {
        let default = rssa_core::config::Config::default().pipeline.stages;
        validate_stage_order(&default).expect("the shipped default must be valid");
    }

    #[test]
    fn a_chain_without_fingerprint_is_refused() {
        // The worst configuration this codebase accepts: every name resolves,
        // the daemon starts clean, and nothing is ever stored again. Items
        // reach the store with an empty fingerprint, the column asserts against
        // that behind a UNIQUE index, and `insert` reports a unique violation as
        // "already had it" — which is the right answer on every poll of an
        // unchanged feed and the wrong one here. Every run then logs nothing new
        // and the database stays empty, silently, for as long as it runs.
        let err = validate_stage_order(&stages(&["normalize", "dedupe", "language"]))
            .expect_err("a chain with no identity stage cannot work");
        assert!(err.to_string().contains("fingerprint"), "{err}");
    }

    #[test]
    fn dedupe_before_fingerprint_is_refused() {
        // `dedupe` asks the store which of the batch's fingerprints it already
        // has. Before `fingerprint` runs they are all empty, so it matches
        // nothing and silently becomes a no-op — and every already-stored item
        // then pays for every later stage on every poll.
        let err = validate_stage_order(&stages(&["normalize", "dedupe", "fingerprint"]))
            .expect_err("dedupe cannot precede the stage it reads");
        assert!(err.to_string().contains("dedupe"), "{err}");
    }

    #[test]
    fn extract_before_dedupe_is_wasteful_but_allowed() {
        // It costs an article fetch per already-stored item per poll, which is
        // worth a warning — and nothing more. Refusing to start would turn a
        // working install into an outage on its next restart, and an earlier
        // version of this check did exactly that, on the further false premise
        // that `extract` reads the fingerprint. It reads `content`.
        validate_stage_order(&stages(&["normalize", "extract", "fingerprint", "dedupe"]))
            .expect("wasteful is not the same as broken");
    }

    #[test]
    fn an_order_that_works_is_left_alone() {
        // Stages the chain does not name are simply absent, and a chain may
        // legitimately omit the optional ones.
        validate_stage_order(&stages(&["normalize", "fingerprint"])).unwrap();
        validate_stage_order(&stages(&[
            "normalize",
            "fingerprint",
            "dedupe",
            "extract",
            "language",
            "topics",
        ]))
        .unwrap();
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::preflight;
    use rssa_core::config::Config;

    async fn registry() -> rssa_core::registry::Registry {
        let store = rssa_store::Store::memory().await.expect("in-memory store");
        rssa_plugins::builder(store)
            .build()
            .expect("the built-in registry")
    }

    /// The configurations the daemon must refuse, in one table.
    ///
    /// This is the enumerable population the loop kept finding it did not have:
    /// every one of these used to be reachable only by starting the daemon, so
    /// `rssa server --check` — the command whose entire job is answering "will
    /// this start?" — could and did answer wrongly. Add a refusal to
    /// `preflight` and add its case here.
    #[tokio::test]
    async fn preflight_refuses_what_starting_would_refuse() {
        let registry = registry().await;

        let cases: &[(&str, &str, &str)] = &[
            (
                "a stage name that is not registered",
                r#"[pipeline]
                   stages = ["normalize", "fingerprint", "dedupe", "extrct"]"#,
                "extrct",
            ),
            (
                "no fingerprint stage, so nothing can ever be stored",
                r#"[pipeline]
                   stages = ["normalize", "dedupe"]"#,
                "fingerprint",
            ),
            (
                "dedupe before the identity it compares",
                r#"[pipeline]
                   stages = ["normalize", "dedupe", "fingerprint"]"#,
                "dedupe",
            ),
            (
                "fields after normalize, with nothing to put the markup back",
                r#"[pipeline]
                   stages = ["normalize", "fields", "fingerprint", "dedupe"]"#,
                "fields",
            ),
            (
                "an enabled exporter missing an option its constructor requires",
                r#"[exporters.webhook]
                   enabled = true"#,
                "url",
            ),
            (
                "an option the plugin's own deny_unknown_fields rejects",
                r#"[downloaders.jsonapi]
                   enabled = true
                   url = "https://example.com/api""#,
                "url",
            ),
        ];

        for (what, toml_src, expected) in cases {
            let config: Config = toml::from_str(toml_src)
                .unwrap_or_else(|e| panic!("the case `{what}` must be valid TOML: {e}"));
            let err =
                preflight(&config, &registry).expect_err(&format!("preflight must refuse: {what}"));
            assert!(
                err.to_string().contains(expected),
                "the message for `{what}` must name `{expected}`: {err}"
            );
        }
    }

    /// Extraction against a fetched page is a supported arrangement.
    ///
    /// `extract` replaces `content` with the article's HTML, so `fields` after
    /// it has markup to read even though `normalize` has already run. The
    /// ordering rule exists to catch rules that would silently match nothing;
    /// applied without this exception it would refuse a configuration
    /// `docs/pipeline.md` tells people to use.
    #[tokio::test]
    async fn preflight_allows_fields_after_normalize_when_extract_refetches() {
        let config: Config = toml::from_str(
            r#"[pipeline]
               stages = ["normalize", "fingerprint", "dedupe", "extract", "fields", "language"]"#,
        )
        .expect("valid TOML");
        preflight(&config, &registry().await)
            .expect("extract puts markup back, so fields after it must be allowed");
    }

    #[tokio::test]
    async fn preflight_accepts_the_shipped_defaults() {
        let config = Config::default();
        preflight(&config, &registry().await).expect("the defaults must start");
    }
}
