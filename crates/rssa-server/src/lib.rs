//! The rssa server: the engine plus its HTTP API.
//!
//! One process owns everything — the embedded database, the engine lanes,
//! and the API the CLI and TUI talk to. That is the deployment picture in
//! `rssa.png`: `CLI` and `TUI` on one side, and a single box holding `API`,
//! `Engine` and `SurrealDB` on the other.

pub mod api;
pub mod engine;
pub mod seed;

pub use engine::Engine;

/// The downloader given to a URI found by discovery.
///
/// Discovery reports `<link rel="alternate">` feeds, so the feed parser is the
/// right default; a user can change it with `rssa feed update -d`.
pub const DISCOVERED_DOWNLOADER: &str = "feed";

use rssa_core::config::Config;
use rssa_core::{Error, Result};
use rssa_store::Store;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A running server, held until shutdown.
pub struct Server {
    pub engine: Engine,
    tasks: tokio::task::JoinSet<()>,
    /// The bookkeeper, joined AFTER the work lanes so the completions they
    /// publish while draining are recorded rather than lost.
    recorder: tokio::task::JoinHandle<()>,
    listener: tokio::net::TcpListener,
    cancel: CancellationToken,
}

impl Server {
    /// Open the database, build the registry, start the engine, and bind the
    /// API socket — but do not serve yet.
    ///
    /// Binding here rather than in [`Server::serve`] means a port clash is reported
    /// before the engine starts fetching.
    pub async fn bind(config: Config, data_dir: &Path) -> Result<Self> {
        let config = Arc::new(config);

        let url = config.database_url(data_dir);
        ensure_data_dir(&url)?;
        tracing::info!(database = %url, "opening the database");
        let store = Store::connect(&url, &config.database)
            .await?
            .with_classifier(config.classifier.clone())
            .with_embedder(rssa_plugins::embedder(&config.classifier)?);

        let registry = Arc::new(rssa_plugins::registry(store.clone())?);
        let cancel = CancellationToken::new();

        let (engine, tasks, recorder) =
            Engine::start(store.clone(), config.clone(), registry, cancel.clone()).await?;

        let listener = tokio::net::TcpListener::bind(&config.server.listen)
            .await
            .map_err(|e| {
                Error::Config(format!("cannot listen on {}: {e}", config.server.listen))
            })?;

        let addr = listener
            .local_addr()
            .map_err(|e| Error::Config(format!("resolving the listen address: {e}")))?;
        tracing::info!(%addr, "API listening");

        // A job running when the process stopped left a `job_run` row saying
        // `running`, and nothing would ever close it — so `rssa job runs` shows
        // a job still in flight, for ever. Startup is the one moment when
        // nothing can be running, which is what makes this safe to do
        // unconditionally rather than needing to know which rows are stale.
        match store.job_runs().abandon_open().await {
            Ok(0) => {}
            Ok(n) => tracing::info!("closed {n} job run(s) the last shutdown interrupted"),
            Err(e) => tracing::warn!("could not close interrupted job runs: {e}"),
        }

        // Seeding runs AFTER the port is bound, in the background.
        //
        // It is a convenience, not a prerequisite: it writes several hundred
        // disabled feeds that nothing is waiting for. Doing it inline cost 81
        // seconds on a fresh install during which `/healthz` did not answer, so
        // a supervisor with a startup probe would have killed the daemon and
        // restarted it into the same wait, for ever.
        //
        // Every seeded feed is disabled, so the scheduler's startup snapshot
        // does not care that this lands after it.
        let seeding = tokio::spawn({
            let store = store.clone();
            let config = config.clone();
            let cancel = cancel.clone();
            async move {
                tokio::select! {
                    biased;
                    // A shutdown during the first launch abandons it. The next
                    // start finds the database still empty and does it again,
                    // which is exactly right: the gate is "no URIs", not a flag
                    // somebody has to remember to clear.
                    _ = cancel.cancelled() => {
                        tracing::info!("shutdown during seeding; it will run again next start")
                    }
                    _ = seed::apply(&store, &config.seed) => {}
                }
            }
        });
        drop(seeding);

        Ok(Server {
            engine,
            tasks,
            recorder,
            listener,
            cancel,
        })
    }

    /// The address actually bound. Differs from the configured one when port 0
    /// was requested, which is how tests get a free port.
    pub fn local_addr(&self) -> Result<std::net::SocketAddr> {
        self.listener
            .local_addr()
            .map_err(|e| Error::Config(format!("resolving the listen address: {e}")))
    }

    /// Serve until `shutdown` resolves, then stop the engine and drain.
    pub async fn serve<F>(mut self, shutdown: F) -> Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let router = api::router(self.engine.clone());
        let cancel = self.cancel.clone();

        axum::serve(self.listener, router)
            .with_graceful_shutdown(async move {
                shutdown.await;
                tracing::info!("shutting down");
                // Cancelling closes the scheduler first; the other lanes then
                // drain in channel order as their inputs close.
                cancel.cancel();
            })
            .await
            .map_err(|e| Error::Http(format!("serving: {e}")))?;

        self.cancel.cancel();

        // Give the lanes a moment to finish in-flight work rather than killing
        // them mid-batch; an exporter still flushing deserves the chance.
        let drain = async { while self.tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(std::time::Duration::from_secs(10), drain)
            .await
            .is_err()
        {
            tracing::warn!("engine did not drain within 10s; stopping anyway");
        }

        // Only NOW release the bookkeeper. The lanes publish run completions as
        // they drain, so stopping it alongside them dropped exactly the records
        // the drain existed to write, leaving run rows `running` forever.
        self.engine.lanes_finished();
        if tokio::time::timeout(std::time::Duration::from_secs(5), self.recorder)
            .await
            .is_err()
        {
            tracing::warn!("bookkeeper did not finish within 5s; stopping anyway");
        }

        tracing::info!("stopped");
        Ok(())
    }
}

/// Create the directory an embedded database will live in.
fn ensure_data_dir(url: &str) -> Result<()> {
    for scheme in ["surrealkv://", "rocksdb://", "file://"] {
        if let Some(path) = url.strip_prefix(scheme) {
            let path = Path::new(path);
            let dir = path.parent().unwrap_or(path);
            std::fs::create_dir_all(dir).map_err(|e| {
                Error::Config(format!(
                    "cannot create the data directory {}: {e}",
                    dir.display()
                ))
            })?;
            return Ok(());
        }
    }
    Ok(())
}

/// Resolve when the process is asked to stop.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
