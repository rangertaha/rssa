//! The WebSub sweep: sending subscribes, and renewing them before they lapse.
//!
//! # Why this is a task and not part of the fetch
//!
//! The feed downloader is what *discovers* a hub — it has the document and the
//! `Link:` headers, and nothing else does. But subscribing means a POST to a
//! third party's server, and the download lane sits on the path between a
//! schedule firing and an article being stored. A hub that hangs for twenty
//! seconds would hold up a fetch that has nothing to do with it.
//!
//! So discovery writes a row in `discovered` and returns. This task picks those
//! up on its own cadence, and nothing upstream waits on it.
//!
//! # Renewal is not error handling
//!
//! A lease that lapses does not fail. The hub simply stops delivering, and the
//! feed goes quiet — while `subscription.state` still says `active` and the
//! scheduler is still skipping the poll. That is the worst failure mode
//! available: a feed that looks healthy, is not polled, and produces nothing.
//!
//! There is therefore no error to drive renewal from, and it is driven by a
//! query instead: anything whose lease lapses inside `renew_before` is
//! resubscribed. The margin is generous on purpose — a redundant resubscription
//! costs one request, and a missed one costs a day of silence.
//!
//! # Giving up
//!
//! A hub that accepts a subscribe and never verifies leaves a row in `pending`
//! for ever, and re-sending on every sweep would hammer it. `pending` older than
//! an hour (see `VERIFICATION_WINDOW`) becomes `failed`, which stops both the retries and
//! the polling skip — the feed goes back to being polled, which is the safe
//! direction to fail in.

use rssa_core::config::WebSubConfig;
use rssa_core::model::{Subscription, SubscriptionId};
use rssa_store::Store;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long a hub has to verify before the subscription is written off.
///
/// Generous: verification is usually seconds, but a hub processing a backlog
/// can take minutes, and giving up early means falling back to polling for a
/// subscription that was about to work.
const VERIFICATION_WINDOW: chrono::Duration = chrono::Duration::hours(1);

/// How often to sweep.
///
/// Not configurable, and not the same as `retention.interval`. The work is
/// bounded by the number of feeds that declare a hub — a handful even across
/// two thousand sites — and the quantity that matters is `renew_before`, which
/// is configurable and measured in days. A sweep every fifteen minutes is far
/// more often than any lease needs and still cheap.
const INTERVAL: Duration = Duration::from_secs(15 * 60);

pub async fn run(store: Store, config: WebSubConfig, cancel: CancellationToken) {
    if !config.is_usable() {
        // Including the case that is a mistake rather than a choice: `enabled`
        // with no callback base would send every hub an address nobody can
        // reach, and leave the feeds unpolled in the belief that push works.
        tracing::debug!("websub is not usable; no subscriptions will be sent");
        return;
    }

    tracing::info!(
        callback_base = %config.callback_base,
        lease = ?config.lease,
        renew_before = ?config.renew_before,
        "websub sweep enabled"
    );

    let mut ticker = tokio::time::interval(INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => sweep(&store, &config, &cancel).await,
        }
    }
}

async fn sweep(store: &Store, config: &WebSubConfig, cancel: &CancellationToken) {
    use rssa_core::model::SubscriptionState;

    // Newly discovered hubs, then renewals, then giving up on the unanswered.
    // In that order because a new subscription is a feed nobody is receiving
    // yet, and a renewal is one that still has its margin.
    let discovered = match store
        .subscriptions()
        .in_state(SubscriptionState::Discovered)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("could not list discovered hubs: {e}");
            Vec::new()
        }
    };
    for subscription in discovered {
        if cancel.is_cancelled() {
            return;
        }
        send(store, config, &subscription, "subscribe").await;
    }

    let deadline = chrono::Utc::now()
        + chrono::Duration::from_std(config.renew_before)
            .unwrap_or_else(|_| chrono::Duration::days(1));
    let expiring = match store.subscriptions().expiring_before(deadline).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("could not list expiring subscriptions: {e}");
            Vec::new()
        }
    };
    for subscription in expiring {
        if cancel.is_cancelled() {
            return;
        }
        // The same request. WebSub has no renew verb: subscribing again for a
        // topic already subscribed extends the lease, and the hub re-verifies
        // through the callback exactly as it did the first time.
        send(store, config, &subscription, "renew").await;
    }

    abandon_unverified(store).await;
}

/// Send a subscribe, and record what the hub said.
async fn send(store: &Store, config: &WebSubConfig, subscription: &Subscription, why: &str) {
    let Ok(Some(secret)) = store.subscriptions().secret(&subscription.id).await else {
        // No secret means deliveries could not be verified, so a subscription
        // sent now would be one whose signature check can never pass.
        tracing::warn!(
            subscription = %subscription.id,
            "no secret stored; not subscribing"
        );
        return;
    };

    let callback = callback_url(&config.callback_base, &subscription.id);
    let request = rssa_plugins::websub::Subscribe {
        hub: &subscription.hub,
        topic: &subscription.topic,
        callback: &callback,
        secret: &secret,
        lease_seconds: config.lease.as_secs(),
    };

    match rssa_plugins::websub::subscribe(request).await {
        Ok(()) => {
            tracing::info!(
                subscription = %subscription.id,
                hub = %subscription.hub,
                topic = %subscription.topic,
                why,
                "subscribe accepted; awaiting verification"
            );
            // `pending`, not `active`. A 2xx means the hub took the request;
            // the subscription is live only when it calls back. Marking it
            // active here would stop the poll for a feed nothing is delivering.
            if let Err(e) = store.subscriptions().requested(&subscription.id).await {
                tracing::warn!(subscription = %subscription.id, "could not record it: {e}");
            }
        }
        Err(e) => {
            let message = e.to_string();
            if e.is_transient() {
                // A hub that is down comes back. Left in its current state so
                // the next sweep tries again, rather than written off.
                tracing::info!(
                    subscription = %subscription.id,
                    "subscribe failed and will be retried: {message}"
                );
                return;
            }
            tracing::warn!(subscription = %subscription.id, "subscribe refused: {message}");
            if let Err(e) = store.subscriptions().fail(&subscription.id, &message).await {
                tracing::warn!(subscription = %subscription.id, "could not record it: {e}");
            }
        }
    }
}

/// Write off subscriptions a hub accepted and never verified.
async fn abandon_unverified(store: &Store) {
    use rssa_core::model::SubscriptionState;

    let pending = match store
        .subscriptions()
        .in_state(SubscriptionState::Pending)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("could not list pending subscriptions: {e}");
            return;
        }
    };

    let cutoff = chrono::Utc::now() - VERIFICATION_WINDOW;
    for subscription in pending {
        // A row with no `requested_at` predates the column or was written by
        // something that did not set it. Left alone rather than failed: the
        // sweep would otherwise abandon every subscription it could not date.
        let Some(sent) = subscription.requested_at else {
            continue;
        };
        if sent > cutoff {
            continue;
        }
        tracing::warn!(
            subscription = %subscription.id,
            hub = %subscription.hub,
            "the hub never verified; falling back to polling"
        );
        let _ = store
            .subscriptions()
            .fail(
                &subscription.id,
                "the hub accepted the subscribe and never verified",
            )
            .await;
    }
}

/// Where a hub should call back for this subscription.
///
/// Exposed so a test can pin the shape. A callback that is wrong is not an
/// error anywhere: the hub verifies against nothing, the subscription stays
/// `pending`, and an hour later it is written off — with the real cause a
/// trailing slash.
pub fn callback_url(base: &str, id: &SubscriptionId) -> String {
    format!("{}/websub/{}", base.trim_end_matches('/'), id.0)
}
