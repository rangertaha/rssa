//! A subscription's life, and the one thing it changes: whether a feed is
//! polled.
//!
//! # The failure this is written against
//!
//! Push replaces polling. That is the entire return on the feature — latency
//! falls from half the poll interval to a couple of seconds *and* request
//! volume falls, because the poll stops.
//!
//! It also means the state machine decides whether a feed is fetched at all,
//! and every wrong answer in one direction is **silent**. A feed that is
//! treated as subscribed when it is not simply stops producing articles, while
//! its row still reads healthy and its next run still ticks. Nothing errors.
//! So each of these pins the point at which polling stops or resumes.

use rssa_core::model::{FetchableUrl, SubscriptionId, SubscriptionState, UriId};
use rssa_store::Store;
use url::Url;

async fn store_with_uri() -> (Store, UriId) {
    let store = Store::memory().await.expect("an in-memory store");
    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let uri = store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");
    (store, uri.id)
}

fn id(n: &str) -> SubscriptionId {
    SubscriptionId::new(n)
}

async fn runnable(store: &Store, uri: &UriId) -> bool {
    store
        .uris()
        .get(uri)
        .await
        .expect("fetching")
        .expect("the uri")
        .is_runnable(chrono::Utc::now())
}

#[tokio::test]
async fn a_feed_with_no_subscription_is_polled() {
    let (store, uri) = store_with_uri().await;
    assert!(
        runnable(&store, &uri).await,
        "the ordinary case, and the one every other assertion here is measured \
         against"
    );
}

#[tokio::test]
async fn discovering_a_hub_does_not_stop_the_polling() {
    let (store, uri) = store_with_uri().await;
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://hub.example.net/",
            "https://example.com/feed.xml",
            "s3cret",
        )
        .await
        .expect("recording the hub");

    assert!(
        runnable(&store, &uri).await,
        "knowing where a hub is delivers nothing. Stopping the poll here would \
         silence the feed until a subscribe that has not been sent is verified \
         by a hub that has not been asked."
    );
}

#[tokio::test]
async fn a_pending_subscription_does_not_stop_the_polling_either() {
    let (store, uri) = store_with_uri().await;
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://hub.example.net/",
            "https://example.com/feed.xml",
            "s3cret",
        )
        .await
        .expect("recording the hub");
    store
        .subscriptions()
        .requested(&id("cb1"))
        .await
        .expect("sending");

    assert!(
        runnable(&store, &uri).await,
        "a hub that accepted the request may never verify. Polling costs a \
         conditional GET; not polling costs every article the feed publishes."
    );
}

#[tokio::test]
async fn an_active_subscription_stops_the_polling() {
    let (store, uri) = store_with_uri().await;
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://hub.example.net/",
            "https://example.com/feed.xml",
            "s3cret",
        )
        .await
        .expect("recording the hub");
    store
        .subscriptions()
        .activate(&id("cb1"), std::time::Duration::from_secs(86_400))
        .await
        .expect("activating");

    assert!(
        !runnable(&store, &uri).await,
        "this is the whole point: a verified subscription is what makes push \
         cheaper than polling rather than an addition to it"
    );
}

#[tokio::test]
async fn a_failed_subscription_puts_the_feed_back_on_the_poll() {
    let (store, uri) = store_with_uri().await;
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://hub.example.net/",
            "https://example.com/feed.xml",
            "s3cret",
        )
        .await
        .expect("recording the hub");
    store
        .subscriptions()
        .activate(&id("cb1"), std::time::Duration::from_secs(86_400))
        .await
        .expect("activating");
    store
        .subscriptions()
        .fail(&id("cb1"), "the hub went away")
        .await
        .expect("failing");

    assert!(
        runnable(&store, &uri).await,
        "failing back to polling is the safe direction, and it has to be \
         automatic: a hub that stops delivering produces no error to act on"
    );
}

#[tokio::test]
async fn push_state_is_read_fresh_rather_than_cached_on_the_row() {
    // A `Uri` read *before* the subscription was activated must not keep
    // reporting the feed as pollable, and one read before it failed must not
    // keep reporting it as subscribed. This is what makes the answer safe
    // across a restart: a lease that lapsed while the daemon was stopped
    // resolves correctly on the next read rather than leaving a feed
    // permanently unpolled and permanently green.
    let (store, uri) = store_with_uri().await;
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://hub.example.net/",
            "https://example.com/feed.xml",
            "s3cret",
        )
        .await
        .expect("recording the hub");

    let before = store.uris().list().await.expect("listing");
    assert!(before[0].is_runnable(chrono::Utc::now()));

    store
        .subscriptions()
        .activate(&id("cb1"), std::time::Duration::from_secs(86_400))
        .await
        .expect("activating");

    let after = store.uris().list().await.expect("listing");
    assert!(
        !after[0].is_runnable(chrono::Utc::now()),
        "`push_active` is derived on every read; a column would have to be \
         maintained by both the activate path and the lapse path, and the \
         lapse path does not exist because a lapse produces no event"
    );
}

#[tokio::test]
async fn seeing_the_same_hub_again_is_not_a_new_subscription() {
    // A feed polled hourly declares the same hub every time. Re-subscribing on
    // each fetch would be a request per poll to somebody else's hub, which is
    // the opposite of what the feature is for.
    let (store, uri) = store_with_uri().await;
    let hub = "https://hub.example.net/";
    let topic = "https://example.com/feed.xml";

    assert!(store
        .subscriptions()
        .discovered(&id("cb1"), &uri, hub, topic, "s3cret")
        .await
        .expect("first"));

    store
        .subscriptions()
        .requested(&id("cb1"))
        .await
        .expect("sending");

    assert!(
        !store
            .subscriptions()
            .discovered(&id("cb2"), &uri, hub, topic, "another")
            .await
            .expect("second"),
        "nothing new to send"
    );
    assert_eq!(
        store
            .subscriptions()
            .get(&id("cb1"))
            .await
            .expect("fetching")
            .expect("it")
            .state,
        SubscriptionState::Pending,
        "and the existing subscription must not be reset to `discovered`, which \
         would re-send on every poll"
    );
    assert!(
        store
            .subscriptions()
            .get(&id("cb2"))
            .await
            .expect("fetching")
            .is_none(),
        "one subscription per URI: two callbacks for one feed doubles the \
         fetches on every publication"
    );
}

#[tokio::test]
async fn a_refused_subscription_is_not_retried_because_the_feed_still_says_hub() {
    let (store, uri) = store_with_uri().await;
    let hub = "https://hub.example.net/";
    let topic = "https://example.com/feed.xml";
    store
        .subscriptions()
        .discovered(&id("cb1"), &uri, hub, topic, "s3cret")
        .await
        .expect("recording");
    store
        .subscriptions()
        .fail(&id("cb1"), "the hub refused")
        .await
        .expect("failing");

    assert!(
        !store
            .subscriptions()
            .discovered(&id("cb1"), &uri, hub, topic, "s3cret")
            .await
            .expect("seeing the hub again"),
        "the feed goes on advertising the hub that refused us, on every poll. \
         Treating that as new would retry a permanent refusal hourly, for ever."
    );
}

#[tokio::test]
async fn a_publisher_moving_hubs_starts_a_new_subscription() {
    let (store, uri) = store_with_uri().await;
    let topic = "https://example.com/feed.xml";
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://old.example.net/",
            topic,
            "s3cret",
        )
        .await
        .expect("recording");
    store
        .subscriptions()
        .activate(&id("cb1"), std::time::Duration::from_secs(86_400))
        .await
        .expect("activating");

    assert!(
        store
            .subscriptions()
            .discovered(
                &id("cb1"),
                &uri,
                "https://new.example.net/",
                topic,
                "s3cret"
            )
            .await
            .expect("the hub moved"),
        "the old hub will stop delivering and renewing against it would keep a \
         lease alive on an address that no longer serves this feed"
    );

    let moved = store
        .subscriptions()
        .get(&id("cb1"))
        .await
        .expect("fetching")
        .expect("it");
    assert_eq!(moved.hub, "https://new.example.net/");
    assert_eq!(moved.state, SubscriptionState::Discovered);
    assert!(moved.lease_expires_at.is_none());
    assert!(
        runnable(&store, &uri).await,
        "and the feed is polled again while the new subscription is arranged"
    );
}

#[tokio::test]
async fn renewal_is_driven_by_the_lease_not_by_an_error() {
    let (store, uri) = store_with_uri().await;
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://hub.example.net/",
            "https://example.com/feed.xml",
            "s3cret",
        )
        .await
        .expect("recording");
    store
        .subscriptions()
        .activate(&id("cb1"), std::time::Duration::from_secs(3600))
        .await
        .expect("activating");

    let soon = chrono::Utc::now() + chrono::Duration::hours(2);
    let due = store
        .subscriptions()
        .expiring_before(soon)
        .await
        .expect("listing");
    assert_eq!(
        due.len(),
        1,
        "a lease that lapses does not fail — the hub just stops delivering, \
         while the state still says active and the poll is still skipped. There \
         is no error to renew from, so it is driven by this query."
    );

    let later = chrono::Utc::now() + chrono::Duration::minutes(30);
    assert!(
        store
            .subscriptions()
            .expiring_before(later)
            .await
            .expect("listing")
            .is_empty(),
        "and one with margin left is not resubscribed on every sweep"
    );
}

#[tokio::test]
async fn the_secret_never_rides_along_with_the_subscription() {
    let (store, uri) = store_with_uri().await;
    store
        .subscriptions()
        .discovered(
            &id("cb1"),
            &uri,
            "https://hub.example.net/",
            "https://example.com/feed.xml",
            "s3cret",
        )
        .await
        .expect("recording");

    let subscription = store
        .subscriptions()
        .get(&id("cb1"))
        .await
        .expect("fetching")
        .expect("it");
    let rendered = serde_json::to_string(&subscription).expect("serialising");
    assert!(
        !rendered.contains("s3cret"),
        "the model is serialised into API responses and log lines; a secret \
         carried in it would eventually be printed by something that had no \
         idea it was there. Reading it is a separate, explicit call."
    );

    assert_eq!(
        store
            .subscriptions()
            .secret(&id("cb1"))
            .await
            .expect("reading")
            .as_deref(),
        Some("s3cret"),
        "and that call must still work, or no delivery could ever be verified"
    );
}

#[tokio::test]
async fn deleting_a_feed_stops_its_subscription_being_renewed() {
    // WHAT THIS PREVENTS, and it is outward-facing.
    //
    // `subscription.uri` is a record link, not a graph edge, so nothing
    // cascades it — `a_record_link_is_not_cascaded` in the store pins that
    // difference. `Uris::delete` cleared objects, rules and runs and left the
    // subscription behind, where `expiring_before` kept finding it: the renewal
    // sweep re-subscribed to somebody else's hub, on their infrastructure, for
    // ever, for a feed the user had deleted — and each delivery it provoked
    // issued a fetch for a URI record that no longer existed.
    //
    // The user cannot see it, cannot stop it, and did not ask for it. Deleting
    // a feed has to mean it.
    let (store, uri) = store_with_uri().await;
    let sub = id("s1");
    store
        .subscriptions()
        .create(
            &sub,
            &uri,
            "https://hub.example/",
            "https://example.com/feed.xml",
            "a shared secret",
        )
        .await
        .expect("creating the subscription");
    store
        .subscriptions()
        .activate(&sub, std::time::Duration::from_secs(60))
        .await
        .expect("activating");

    // It is due for renewal, so the sweep would act on it.
    let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
    assert_eq!(
        store
            .subscriptions()
            .expiring_before(deadline)
            .await
            .expect("listing")
            .len(),
        1,
        "the sweep sees it while the feed exists"
    );

    store.uris().delete(&uri).await.expect("deleting the feed");

    assert!(
        store
            .subscriptions()
            .expiring_before(deadline)
            .await
            .expect("listing")
            .is_empty(),
        "the subscription outlived the feed it is for, so the renewal sweep \
         keeps re-subscribing to the hub for a source that no longer exists"
    );
}
