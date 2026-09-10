//! An event is what a crawl collected, as the feed said it: one row per
//! story, refreshed on every collection, pruned with the rest, gone with the
//! URI.

use rssa_core::model::{DomainId, Event, FetchableUrl, UriId};
use rssa_store::repo::{EventFilter, Stored};
use rssa_store::Store;
use url::Url;

async fn uri(store: &Store, url: &str) -> (UriId, DomainId) {
    let url = Url::parse(url).expect("a url");
    let uri = store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");
    (uri.id, uri.domain)
}

fn story(
    at: &(UriId, DomainId),
    key: &str,
    title: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Event {
    let mut e = Event::new(at.0.clone(), at.1.clone(), now);
    e.url = format!("https://example.com/{key}");
    e.title = title.into();
    e.summary = Some("A summary.".into());
    e.published = chrono::DateTime::parse_from_rfc3339("2026-09-10T08:00:00Z")
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc));
    e.set_text("author", "Paula Adams");
    e
}

#[tokio::test]
async fn a_story_collected_twice_is_one_event() {
    let store = Store::memory().await.expect("store");
    let a = uri(&store, "https://a.example/feed.xml").await;
    let t1 = chrono::Utc::now() - chrono::Duration::minutes(10);
    let t2 = chrono::Utc::now();

    assert_eq!(
        store
            .events()
            .store(&story(&a, "k1", "Rates rise", t1))
            .await
            .expect("storing"),
        Stored::Created
    );
    assert_eq!(
        store
            .events()
            .store(&story(&a, "k2", "Bonds fall", t1))
            .await
            .expect("storing"),
        Stored::Created
    );
    // Same story, nothing changed: collected moves, modified does not.
    assert_eq!(
        store
            .events()
            .store(&story(&a, "k1", "Rates rise", t2))
            .await
            .expect("storing"),
        Stored::Seen
    );
    let k1 = store
        .events()
        .get("https://example.com/k1")
        .await
        .expect("get")
        .expect("k1");
    assert_eq!(k1.collected.timestamp(), t2.timestamp());
    assert_eq!(
        k1.modified, None,
        "the site said nothing about a modification"
    );

    // The feed changed its words: modified moves.
    assert_eq!(
        store
            .events()
            .store(&story(&a, "k1", "Rates rise, again", t2))
            .await
            .expect("storing"),
        Stored::Modified
    );
    let k1 = store
        .events()
        .get("https://example.com/k1")
        .await
        .expect("get")
        .expect("k1");
    assert_eq!(k1.title, "Rates rise, again");
    assert_eq!(
        k1.author(),
        Some("Paula Adams"),
        "extra survives the round trip"
    );
    assert!(k1.valid);
    assert_eq!(k1.uri, a.0);

    let all = store
        .events()
        .list(&EventFilter::default())
        .await
        .expect("listing");
    assert_eq!(all.len(), 2, "one row per story: {all:?}");
    assert_eq!(
        all[0].url, "https://example.com/k1",
        "most recently collected first"
    );

    // Dedupe asks in one query.
    let stored = store
        .events()
        .stored_by(&[
            "https://example.com/k1".into(),
            "https://example.com/k2".into(),
            "https://example.com/k9".into(),
        ])
        .await
        .expect("stored_by");
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().any(|u| u.ends_with("/k1")) && stored.iter().any(|u| u.ends_with("/k2")));
}

#[tokio::test]
async fn flags_are_the_readers_and_survive_a_recollection() {
    let store = Store::memory().await.expect("store");
    let a = uri(&store, "https://a.example/feed.xml").await;
    let now = chrono::Utc::now();
    store
        .events()
        .store(&story(&a, "k1", "Rates rise", now))
        .await
        .expect("storing");
    let flagged = store
        .events()
        .set_flags("https://example.com/k1", None, Some(true), Some(false))
        .await
        .expect("flagging")
        .expect("exists");
    assert!(flagged.starred && !flagged.read && !flagged.valid);

    store
        .events()
        .store(&story(&a, "k1", "Rates rise", now))
        .await
        .expect("storing");
    let again = store
        .events()
        .get("https://example.com/k1")
        .await
        .expect("get")
        .expect("k1");
    assert!(
        again.starred,
        "a recollection must not touch the reader's flags"
    );
    assert!(
        again.valid,
        "but the pipeline decides validity on every collection"
    );
}

#[tokio::test]
async fn listing_is_scoped_and_search_ranks() {
    let store = Store::memory().await.expect("store");
    let a = uri(&store, "https://a.example/feed.xml").await;
    let b = uri(&store, "https://b.example/rss").await;
    let now = chrono::Utc::now();
    for n in 0..30 {
        store
            .events()
            .store(&story(
                &a,
                &format!("a{n}"),
                &format!("Weather report {n}"),
                now,
            ))
            .await
            .expect("storing");
    }
    store
        .events()
        .store(&story(&b, "b1", "Fed holds rates steady", now))
        .await
        .expect("storing");

    let only_b = store
        .events()
        .list(&EventFilter {
            uri: Some(b.0.clone()),
            ..Default::default()
        })
        .await
        .expect("listing");
    assert_eq!(
        only_b.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(),
        vec!["https://example.com/b1"]
    );
    let by_domain = store
        .events()
        .list(&EventFilter {
            domain: Some(a.1.clone()),
            limit: 100,
            ..Default::default()
        })
        .await
        .expect("listing");
    assert_eq!(by_domain.len(), 30);

    let hits = store.events().search("rates", 10).await.expect("searching");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event.url, "https://example.com/b1");
    assert!(hits[0].score > 0.0, "BM25 must produce a real score");
}

#[tokio::test]
async fn events_are_pruned_except_starred_and_go_with_the_uri() {
    let store = Store::memory().await.expect("store");
    let a = uri(&store, "https://a.example/feed.xml").await;
    let old = chrono::Utc::now() - chrono::Duration::days(40);
    let fresh = chrono::Utc::now();
    store
        .events()
        .store(&story(&a, "old", "Old news", old))
        .await
        .expect("storing");
    store
        .events()
        .store(&story(&a, "kept", "Old but starred", old))
        .await
        .expect("storing");
    store
        .events()
        .store(&story(&a, "new", "New news", fresh))
        .await
        .expect("storing");
    store
        .events()
        .set_flags("https://example.com/kept", None, Some(true), None)
        .await
        .expect("starring");

    let removed = store
        .events()
        .prune_before(chrono::Utc::now() - chrono::Duration::days(30))
        .await
        .expect("pruning");
    assert_eq!(removed, 1);
    assert!(store
        .events()
        .get("https://example.com/old")
        .await
        .expect("get")
        .is_none());
    assert!(store
        .events()
        .get("https://example.com/kept")
        .await
        .expect("get")
        .is_some());
    assert!(store
        .events()
        .get("https://example.com/new")
        .await
        .expect("get")
        .is_some());
    assert_eq!(store.events().count().await.expect("count"), 2);

    let uri_row = store.uris().get(&a.0).await.expect("get").expect("uri");
    assert_eq!(uri_row.event_count, 2, "derived per read");

    store.uris().delete(&a.0).await.expect("deleting the uri");
    assert_eq!(
        store.events().count().await.expect("count"),
        0,
        "an event points at its URI, and goes with it"
    );
}
