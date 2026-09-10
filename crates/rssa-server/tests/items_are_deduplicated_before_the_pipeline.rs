//! A run drops what its URI has already stored before anything is an object.
//!
//! # What this replaces
//!
//! `fingerprint` and `dedupe` were pipeline stages on objects. Every stage
//! before `dedupe` — and `fields` and `normalize` both were — ran on items
//! about to be discarded, which on a feed polled hourly is nearly all of
//! them. The assembly now keys each ITEM and asks the store, once per run,
//! which of those keys this URI has stored. What it has is dropped here; the
//! pipeline only ever sees what is new.
//!
//! # The subtlety, kept
//!
//! A stored key means one of two things, and the URI is what tells them
//! apart. The same feed listing the same story again is a duplicate. A second
//! URI — the article page a feed linked to — keying the same is a
//! contribution, and it must go through so `Objects::upsert` can fold it in.

use rssa_core::bus::{Event, EventBus, SchedulerCmd};
use rssa_core::entity::PropertyValue;
use rssa_core::model::{FetchableUrl, RawItem, Uri};
use rssa_core::plugin::{Batch, Fetched};
use rssa_plugins::item::{Identity, Item};
use rssa_server::engine::runs::Assembly;
use rssa_store::repo::Stored;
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

/// Store the article the assembly would build from `story(url)`, as `from`.
async fn already_stored(store: &Store, from: &Uri, url: &str) -> String {
    let key = rssa_plugins::item::key(
        &Item::new("article")
            .with("title", "Fed holds rates steady")
            .with("url", url),
        &from.id,
        &Identity::default(),
    );
    let typed = store
        .types()
        .object(
            "article",
            BTreeMap::from([
                (
                    "title".to_string(),
                    PropertyValue::Text("Fed holds rates steady".into()),
                ),
                ("url".to_string(), PropertyValue::Text(url.into())),
            ]),
        )
        .expect("a valid article");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &from.id,
                domain: &from.domain,
                key: &key,
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("a new object");
    key
}

/// Run one downloader's items through the assembly and collect what it emits.
async fn assemble(store: &Store, from: &Uri, items: Vec<RawItem>) -> (Option<Batch>, Vec<Event>) {
    let events = EventBus::new(16);
    let mut seen = events.subscribe();
    let (commands, _rx) = mpsc::channel::<SchedulerCmd>(4);
    let (merged, mut batches) = mpsc::channel::<Batch>(4);

    let mut assembly = Assembly::new(from.id.clone(), from.domain.clone(), 1, Identity::default());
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
async fn what_this_uri_already_stored_never_reaches_the_pipeline() {
    let store = Store::memory().await.expect("a store");
    let feed = uri(&store, "https://example.com/feed.xml").await;
    already_stored(&store, &feed, "https://example.com/old").await;

    let (batch, events) = assemble(
        &store,
        &feed,
        vec![
            story("https://example.com/old"),
            story("https://example.com/new"),
        ],
    )
    .await;

    let batch = batch.expect("a batch, since one item is new");
    let urls: Vec<&str> = batch.objects.iter().filter_map(|o| o.text("url")).collect();
    assert_eq!(urls, vec!["https://example.com/new"]);
    assert_eq!(batch.stats.found, 2, "the run saw both");
    assert_eq!(
        batch.stats.duplicates, 1,
        "the one already stored is counted, so the steady-state poll can \
         explain itself: forty arrive, forty recognised, nothing new"
    );
    assert!(
        events.is_empty(),
        "with a batch to emit, the run is reported by the exporter, not here"
    );
}

#[tokio::test]
async fn a_run_of_nothing_but_duplicates_reports_them_and_troubles_no_stage() {
    let store = Store::memory().await.expect("a store");
    let feed = uri(&store, "https://example.com/feed.xml").await;
    already_stored(&store, &feed, "https://example.com/old").await;

    let (batch, events) = assemble(&store, &feed, vec![story("https://example.com/old")]).await;

    assert!(batch.is_none(), "nothing new, so the pipeline is not woken");
    let finished = events
        .iter()
        .find_map(|e| match e {
            Event::RunFinished { status, stats, .. } => Some((*status, stats.clone())),
            _ => None,
        })
        .expect("the run is still reported");
    assert_eq!(finished.0, rssa_core::model::RunStatus::Ok);
    assert_eq!(finished.1.found, 1);
    assert_eq!(finished.1.duplicates, 1);
}

#[tokio::test]
async fn another_uris_contribution_to_the_same_story_goes_through() {
    // The article page a feed linked to keys the same as the feed's entry —
    // both key on the URL. It is not a duplicate; it is the other half of the
    // object, and dropping it here would mean the page is fetched, parsed and
    // thrown away on every run.
    let store = Store::memory().await.expect("a store");
    let feed = uri(&store, "https://example.com/feed.xml").await;
    let page = uri(&store, "https://example.com/story").await;
    let key = already_stored(&store, &feed, "https://example.com/story").await;

    let (batch, _) = assemble(&store, &page, vec![story("https://example.com/story")]).await;

    let batch = batch.expect("the page's contribution reaches the pipeline");
    assert_eq!(batch.objects.len(), 1);
    assert_eq!(
        batch.objects[0].key, key,
        "the same key, which is what lets `Objects::upsert` fold it in"
    );
    assert_eq!(batch.stats.duplicates, 0);
}

#[tokio::test]
async fn two_spellings_of_one_url_are_one_story() {
    // The key is computed from the NORMALIZED item, and the `url` normalizer
    // canonicalizes — so a tracking parameter added by the feed does not make
    // a stored story new again.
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
