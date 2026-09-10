//! An event is what a crawl collected, as the feed said it: one row per
//! story, refreshed on every collection, pruned with the objects, gone with
//! the URI.

use rssa_core::model::{FetchableUrl, NewEvent, UriId};
use rssa_store::Store;
use url::Url;

async fn uri(store: &Store, url: &str) -> UriId {
    let url = Url::parse(url).expect("a url");
    store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri")
        .id
}

fn story(key: &str, title: &str) -> NewEvent {
    NewEvent {
        key: key.into(),
        url: format!("https://example.com/{key}"),
        title: title.into(),
        summary: Some("A summary.".into()),
        published: Some(chrono::Utc::now() - chrono::Duration::hours(2)),
    }
}

#[tokio::test]
async fn a_story_collected_twice_is_one_event_collected_again() {
    let store = Store::memory().await.expect("store");
    let a = uri(&store, "https://a.example/feed.xml").await;
    let t1 = chrono::Utc::now() - chrono::Duration::minutes(10);
    let t2 = chrono::Utc::now();

    store
        .events()
        .record(
            &a,
            &[story("k1", "Rates rise"), story("k2", "Bonds fall")],
            t1,
        )
        .await
        .expect("recording");
    store
        .events()
        .record(&a, &[story("k1", "Rates rise, again")], t2)
        .await
        .expect("recording again");

    let all = store.events().list(None, 10, 0).await.expect("listing");
    assert_eq!(all.len(), 2, "one row per story: {all:?}");
    let k1 = store.events().get("k1").await.expect("get").expect("k1");
    assert_eq!(k1.title, "Rates rise, again", "the feed's latest words win");
    assert_eq!(k1.collected.timestamp(), t2.timestamp());
    assert_eq!(k1.updated.timestamp(), t2.timestamp());
    assert!(k1.created <= k1.updated);
    assert_eq!(k1.summary.as_deref(), Some("A summary."));
    assert!(k1.published.is_some());
    assert_eq!(k1.uri, a);
    assert_eq!(all[0].key, "k1", "most recently collected first");

    // Scoped to a feed.
    let b = uri(&store, "https://b.example/feed.xml").await;
    store
        .events()
        .record(&b, &[story("k3", "Elsewhere")], t2)
        .await
        .expect("recording");
    let only_b = store.events().list(Some(&b), 10, 0).await.expect("listing");
    assert_eq!(
        only_b.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
        vec!["k3"]
    );
}

#[tokio::test]
async fn events_are_pruned_with_the_objects_and_go_with_the_uri() {
    let store = Store::memory().await.expect("store");
    let a = uri(&store, "https://a.example/feed.xml").await;
    let old = chrono::Utc::now() - chrono::Duration::days(40);
    let fresh = chrono::Utc::now();
    store
        .events()
        .record(&a, &[story("old", "Old news")], old)
        .await
        .expect("recording");
    store
        .events()
        .record(&a, &[story("new", "New news")], fresh)
        .await
        .expect("recording");

    let removed = store
        .events()
        .prune_before(chrono::Utc::now() - chrono::Duration::days(30))
        .await
        .expect("pruning");
    assert_eq!(removed, 1);
    assert!(store.events().get("old").await.expect("get").is_none());
    assert!(store.events().get("new").await.expect("get").is_some());

    store.uris().delete(&a).await.expect("deleting the uri");
    assert!(
        store.events().get("new").await.expect("get").is_none(),
        "an event points at its URI, and goes with it"
    );
}
