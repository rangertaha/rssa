//! The retention sweep.
//!
//! A news service that never forgets grows without bound: a hundred feeds polled
//! hourly is millions of rows a year, and almost none of it is read twice. This
//! task deletes what has aged out, on a timer, in the background.
//!
//! Two deliberate asymmetries:
//!
//! * **Object pruning is off by default.** Deleting a user's archive because they
//!   never read the config would be the wrong surprise. Run history is on,
//!   because it is pure bookkeeping nobody is attached to.
//! * **Starred objects are never deleted**, whatever the window says. The user
//!   marked them precisely so they would not go.

use rssa_core::config::RetentionConfig;
use rssa_store::Store;
use tokio_util::sync::CancellationToken;

pub async fn run(store: Store, config: RetentionConfig, cancel: CancellationToken) {
    if !config.prunes_anything() {
        tracing::debug!("retention is disabled; nothing will be pruned");
        return;
    }

    tracing::info!(
        objects = ?config.objects,
        runs = ?config.runs,
        every = ?config.interval,
        "retention sweep enabled"
    );

    let mut ticker = tokio::time::interval(config.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The first tick fires immediately; skip it so a restart loop cannot turn
    // into a delete loop, and so startup is not competing with a sweep.
    ticker.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => sweep(&store, &config).await,
        }
    }
}

async fn sweep(store: &Store, config: &RetentionConfig) {
    let now = chrono::Utc::now();

    if !config.objects.is_zero() {
        match chrono::Duration::from_std(config.objects) {
            // `prune_before` reports what its own delete removed, so a zero
            // here means nothing had aged out — not, as it once could, that
            // ingestion happened to replace the rows the sweep took. A quiet
            // sweep is the common case, so it is only worth a debug line.
            Ok(window) => {
                match store.objects().prune_before(now - window).await {
                    Ok(0) => {
                        tracing::debug!("no objects older than {:?} to prune", config.objects)
                    }
                    Ok(n) => tracing::info!("pruned {n} object(s) older than {:?}", config.objects),
                    Err(e) => tracing::warn!("pruning objects failed: {e}"),
                }
                // What arrived is kept as long as what was made of it.
                match store.events().prune_before(now - window).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("pruned {n} event(s) older than {:?}", config.objects),
                    Err(e) => tracing::warn!("pruning events failed: {e}"),
                }
            }
            Err(e) => tracing::warn!("retention.objects is not a usable duration: {e}"),
        }
    }

    if !config.runs.is_zero() {
        match chrono::Duration::from_std(config.runs) {
            Ok(window) => {
                if let Err(e) = store.runs().prune_before(now - window).await {
                    tracing::warn!("pruning run history failed: {e}");
                }
            }
            Err(e) => tracing::warn!("retention.runs is not a usable duration: {e}"),
        }
    }
}
