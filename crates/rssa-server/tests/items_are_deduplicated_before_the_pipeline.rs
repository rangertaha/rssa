//! A run drops what the store already holds before anything reaches the
//! pipeline.
//!
//! # What this replaces
//!
//! `fingerprint` and `dedupe` were pipeline stages. Every stage before
//! `dedupe` — and `fields` and `normalize` both were — ran on items about to
//! be discarded, which on a feed polled hourly is nearly all of them. The
//! assembly now builds each event, asks the store once per run which of
//! their URLs it has, and drops those here; the pipeline only ever sees what
//! is new.
//!
//! # A story seen again is a story collected again
//!
//! The URL is the identity, and one URL is one event whichever URI reached
//! it — the article page a feed linked to is the same story as the feed's
//! entry. Seeing it again moves the stored event's `collected` and records
//! which URI saw it; nothing else is spent on it.

use rssa_core::bus::{Event as Signal, EventBus, SchedulerCmd};
use rssa_core::model::{Event, FetchableUrl, RawItem, Uri};
use rssa_core::plugin::{Batch, Fetched};
use rssa_server::engine::runs::Assembly;
use rssa_store::Store;
use std::collections::BTreeMap;
use tokio::sync::mpsc;

async fn uri(store: &Store, url: &str) -> Uri {
    let url = url::Url::parse(url).expect("a url");
    store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            BTreeMap::new(),
        )
        .await
        .expect("creating a uri")
}

fn story(url: &str) -> RawItem {
    RawItem {
        url: Some(url.to_string()),
        title: Some("Fed holds rates steady".into()),
        ..Default::default()
    }
}

/// Store the event the assembly would build from `story(url)`, as `from`, at
/// a fixed moment.
async fn already_stored(store: &Store, from: &Uri, url: &str) -> Event {
    let collected = chrono::DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
        .expect("a date")
        .with_timezone(&chrono::Utc);
    let mut event = Event::new(from.id.clone(), from.domain.clone(), collected);
    event.url = url.to_string();
    event.title = "Fed holds rates steady".into();
    store.events().store(&event).await.expect("storing");
    event
}

/// Run one downloader's items through the assembly and collect what it emits.
async fn assemble(store: &Store, from: &Uri, items: Vec<RawItem>) -> (Option<Batch>, Vec<Signal>) {
    let events = EventBus::new(16);
    let mut seen = events.subscribe();
    let (commands, _rx) = mpsc::channel::<SchedulerCmd>(4);
    let (merged, mut batches) = mpsc::channel::<Batch>(4);

    let mut assembly = Assembly::new(from.id.clone(), from.domain.clone(), 1);
    assembly
        .absorb(
            "feed".to_string(),
            Ok(Fetched {
                items,
                ..Default::default()
            }),
            store,
            &commands,
            &events,
            false,
            false,
        )
        .await;
    assembly
        .finish(uuid::Uuid::new_v4(), store, &events, &merged)
        .await;
    drop(merged);

    let batch = batches.recv().await;
    let mut published = Vec::new();
    while let Ok(event) = seen.try_recv() {
        published.push(event);
    }
    (batch, published)
}

#[tokio::test]
async fn what_is_already_stored_never_reaches_the_pipeline() {
    let store = Store::memory().await.expect("a store");
    let feed = uri(&store, "https://example.com/feed.xml").await;
    already_stored(&store, &feed, "https://example.com/old").await;

    let (batch, signals) = assemble(
        &store,
        &feed,
        vec![
            story("https://example.com/old"),
            story("https://example.com/new"),
        ],
    )
    .await;

    let batch = batch.expect("a batch, since one item is new");
    let urls: Vec<&str> = batch.events.iter().map(|e| e.url.as_str()).collect();
    assert_eq!(urls, vec!["https://example.com/new"]);
    assert_eq!(batch.stats.found, 2, "the run saw both");
    assert_eq!(
        batch.stats.duplicates, 1,
        "the one already stored is counted, so the steady-state poll can \
         explain itself: forty arrive, forty recognised, nothing new"
    );
    assert!(
        signals.is_empty(),
        "with a batch to emit, the run is reported by the exporter, not here"
    );
}

#[tokio::test]
async fn a_run_of_nothing_but_duplicates_reports_them_and_troubles_no_stage() {
    let store = Store::memory().await.expect("a store");
    let feed = uri(&store, "https://example.com/feed.xml").await;
    already_stored(&store, &feed, "https://example.com/old").await;

    let (batch, signals) = assemble(&store, &feed, vec![story("https://example.com/old")]).await;

    assert!(batch.is_none(), "nothing new, so the pipeline is not woken");
    let finished = signals
        .iter()
        .find_map(|e| match e {
            Signal::RunFinished { status, stats, .. } => Some((*status, stats.clone())),
            _ => None,
        })
        .expect("the run is still reported");
    assert_eq!(finished.0, rssa_core::model::RunStatus::Ok);
    assert_eq!(finished.1.found, 1);
    assert_eq!(finished.1.duplicates, 1);
}

#[tokio::test]
async fn a_story_seen_again_is_collected_again() {
    // The article page a feed linked to reaches the same URL as the feed's
    // entry. It is the same story: the stored event's `collected` moves on to
    // now and the URI that saw it is recorded, and the pipeline is not woken.
    let store = Store::memory().await.expect("a store");
    let feed = uri(&store, "https://example.com/feed.xml").await;
    let page = uri(&store, "https://example.com/story").await;
    let before = already_stored(&store, &feed, "https://example.com/story").await;

    let (batch, _) = assemble(&store, &page, vec![story("https://example.com/story")]).await;
    assert!(
        batch.is_none(),
        "one URL is one event, whichever URI reached it"
    );

    let after = store
        .events()
        .get(&before.url)
        .await
        .expect("reading")
        .expect("still stored");
    assert!(
        after.collected > before.collected,
        "collected is when we last saw it: {} is not after {}",
        after.collected,
        before.collected
    );
    assert_eq!(
        after.uri, page.id,
        "and the URI that last saw it is on record"
    );
}

#[tokio::test]
async fn two_spellings_of_one_url_are_one_story() {
    // The URL is canonicalized before it is compared, so a tracking parameter
    // added by the feed does not make a stored story new again.
    let store = Store::memory().await.expect("a store");
    let feed = uri(&store, "https://example.com/feed.xml").await;
    already_stored(&store, &feed, "https://example.com/story").await;

    let (batch, _) = assemble(
        &store,
        &feed,
        vec![story(
            "https://Example.com/story/?utm_source=rss&utm_medium=feed",
        )],
    )
    .await;

    assert!(
        batch.is_none(),
        "a URL with tracking parameters is the same story, not a new one"
    );
}
