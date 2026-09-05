//! The retention sweep.
//!
//! An aggregator that never forgets grows without bound: a hundred feeds polled
//! hourly is millions of rows a year, and almost none of it is read twice. This
//! task deletes what has aged out, on a timer, in the background.
//!
//! Two deliberate asymmetries:
//!
//! * **Item pruning is off by default.** Deleting a user's archive because they
//!   never read the config would be the wrong surprise. Run history is on,
//!   because it is pure bookkeeping nobody is attached to.
//! * **Starred items are never deleted**, whatever the window says. The user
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
        items = ?config.items,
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

    if !config.items.is_zero() {
        match chrono::Duration::from_std(config.items) {
            // `prune_before` reports what its own delete removed, so a zero
            // here means nothing had aged out — not, as it once could, that
            // ingestion happened to replace the rows the sweep took. A quiet
            // sweep is the common case, so it is only worth a debug line.
            Ok(window) => match store.items().prune_before(now - window).await {
                Ok(0) => tracing::debug!("no items older than {:?} to prune", config.items),
                Ok(n) => tracing::info!("pruned {n} item(s) older than {:?}", config.items),
                Err(e) => tracing::warn!("pruning items failed: {e}"),
            },
            Err(e) => tracing::warn!("retention.items is not a usable duration: {e}"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_sweep_removes_aged_items_but_keeps_starred_ones() {
        let store = Store::memory().await.unwrap();
        let key =
            rssa_store::repo::DomainKey::of(&url::Url::parse("https://example.com/").unwrap())
                .unwrap();
        let domain = store.domains().ensure(&key).await.unwrap();
        let source = store
            .sources()
            .create(
                &domain,
                &url::Url::parse("https://example.com/feed.xml").unwrap(),
                vec!["feed".into()],
                vec![],
                None,
                Default::default(),
            )
            .await
            .unwrap();

        let old = chrono::Utc::now() - chrono::Duration::days(90);
        let mut ids = Vec::new();
        for (i, fetched_at) in [(0, old), (1, old), (2, chrono::Utc::now())] {
            let item = rssa_core::model::Item {
                id: None,
                source: source.id.clone(),
                domain: domain.id.clone(),
                url: format!("https://example.com/{i}"),
                guid: None,
                fingerprint: format!("fp-{i}"),
                title: format!("Item {i}"),
                summary: None,
                content: None,
                author: None,
                lang: None,
                published_at: None,
                fetched_at,
                categories: vec![],
                topics: vec![],
                media: vec![],
                provenance: vec![],
                read: false,
                starred: false,
                extra: Default::default(),
            };
            ids.push(store.items().insert(&item).await.unwrap().unwrap());
        }

        // Star one of the old items; it must survive.
        store
            .items()
            .set_flags(&ids[1], None, Some(true))
            .await
            .unwrap();

        let config = RetentionConfig {
            items: Duration::from_secs(30 * 86400),
            runs: Duration::ZERO,
            interval: Duration::from_secs(3600),
        };
        sweep(&store, &config).await;

        let remaining = store.items().count().await.unwrap();
        assert_eq!(
            remaining, 2,
            "the unstarred old item goes, the other two stay"
        );
        assert!(
            store.items().get(&ids[1]).await.unwrap().is_some(),
            "starred items are kept"
        );
        assert!(
            store.items().get(&ids[2]).await.unwrap().is_some(),
            "recent items are kept"
        );
        assert!(
            store.items().get(&ids[0]).await.unwrap().is_none(),
            "the old one is gone"
        );
    }

    #[tokio::test]
    async fn a_disabled_sweep_deletes_nothing() {
        let store = Store::memory().await.unwrap();
        let config = RetentionConfig {
            items: Duration::ZERO,
            runs: Duration::ZERO,
            interval: Duration::from_secs(3600),
        };
        // Must be a no-op rather than pruning with a zero window, which would
        // delete everything.
        sweep(&store, &config).await;
        assert_eq!(store.items().count().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn the_task_returns_immediately_when_retention_is_off() {
        let store = Store::memory().await.unwrap();
        let config = RetentionConfig {
            items: Duration::ZERO,
            runs: Duration::ZERO,
            interval: Duration::from_secs(3600),
        };
        // If it did not return, this would hang.
        tokio::time::timeout(
            Duration::from_secs(5),
            run(store, config, CancellationToken::new()),
        )
        .await
        .expect("a disabled sweep must not keep a task alive");
    }
}
