//! A feed item and its article page becoming one object.
//!
//! Both key the same, because both key on the URL — and the
//! second is not a duplicate of the first, it is the other half of it. The feed
//! knows the publication date, the guid and the categories; the page knows the
//! full body, the image and the canonical URL, and each is missing what the
//! other has often enough that picking a winner loses real data.
//!
//! What these pin is that a second contribution ADDS, and that a re-poll of the
//! same source still costs nothing.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{FetchableUrl, UriId};
use rssa_store::repo::{Stored, Upserted};
use rssa_store::Store;
use std::collections::BTreeMap;
use url::Url;

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

async fn store_with_two_uris() -> (Store, UriId, UriId) {
    let store = Store::memory().await.expect("an in-memory store");
    let mut ids = Vec::new();
    for url in [
        "https://example.com/feed.xml",
        "https://example.com/news/the-article",
    ] {
        let url = Url::parse(url).expect("a url");
        ids.push(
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
                .expect("creating a uri"),
        );
    }
    (store, ids[0].id.clone(), ids[1].id.clone())
}

async fn contribute(
    store: &Store,
    uri: &UriId,
    properties: BTreeMap<String, PropertyValue>,
) -> Upserted {
    let catalog = store.types();
    let typed = catalog
        .object("article", properties)
        .expect("a valid article");
    let about = Stored {
        uri,
        // The same key from both: the article's URL is its identity, whichever
        // source reached it.
        key: "https://example.com/news/the-article",
        provenance: &[],
        property_source: &BTreeMap::new(),
        extra: &BTreeMap::new(),
    };
    store
        .objects()
        .upsert(&typed, &about)
        .await
        .expect("upsert")
        .1
}

async fn stored(store: &Store) -> rssa_core::model::Object {
    let objects = store
        .objects()
        .list(&Default::default())
        .await
        .expect("listing");
    assert_eq!(objects.len(), 1, "one article, not two: {objects:?}");
    objects.into_iter().next().expect("one")
}

/// What a feed knows: dates, guid, categories, and a teaser.
fn from_feed() -> BTreeMap<String, PropertyValue> {
    BTreeMap::from([
        ("title".into(), text("A story someone wrote")),
        ("url".into(), text("https://example.com/news/the-article")),
        ("guid".into(), text("urn:uuid:1234")),
        ("published_at".into(), text("2026-09-08T09:00:00+00:00")),
        ("summary".into(), text("A teaser… Read more")),
        (
            "categories".into(),
            PropertyValue::List(vec![text("World")]),
        ),
    ])
}

/// What the page knows: the body, the image, the byline.
fn from_page() -> BTreeMap<String, PropertyValue> {
    BTreeMap::from([
        ("title".into(), text("A story someone wrote")),
        ("url".into(), text("https://example.com/news/the-article")),
        ("author".into(), text("Paul Adams")),
        ("image".into(), text("https://example.com/lead.jpg")),
        (
            "summary".into(),
            text("A teaser, and then the whole standfirst, ending properly."),
        ),
        (
            "categories".into(),
            PropertyValue::List(vec![text("Politics")]),
        ),
    ])
}

#[tokio::test]
async fn the_page_adds_to_what_the_feed_gave() {
    let (store, feed, page) = store_with_two_uris().await;
    assert_eq!(
        contribute(&store, &feed, from_feed()).await,
        Upserted::Created
    );
    assert_eq!(
        contribute(&store, &page, from_page()).await,
        Upserted::Merged
    );

    let object = stored(&store).await;
    // From the page, which the feed never had.
    assert_eq!(object.text("author"), Some("Paul Adams"));
    assert_eq!(object.text("image"), Some("https://example.com/lead.jpg"));
    // From the feed, which the page never had — this is the half that a
    // "page wins" rule would destroy.
    assert_eq!(object.text("guid"), Some("urn:uuid:1234"));
    assert_eq!(
        object.text("published_at"),
        Some("2026-09-08T09:00:00+00:00")
    );
}

#[tokio::test]
async fn a_truncated_teaser_is_replaced_by_the_full_text() {
    let (store, feed, page) = store_with_two_uris().await;
    contribute(&store, &feed, from_feed()).await;
    contribute(&store, &page, from_page()).await;

    let object = stored(&store).await;
    assert_eq!(
        object.summary(),
        Some("A teaser, and then the whole standfirst, ending properly.")
    );
}

#[tokio::test]
async fn categories_from_both_sources_survive() {
    let (store, feed, page) = store_with_two_uris().await;
    contribute(&store, &feed, from_feed()).await;
    contribute(&store, &page, from_page()).await;

    let object = stored(&store).await;
    let PropertyValue::List(values) = object
        .properties
        .get("categories")
        .expect("categories survive the round trip")
    else {
        panic!("categories must stay a list")
    };
    let got: Vec<&str> = values
        .iter()
        .filter_map(|v| match v {
            PropertyValue::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        got.contains(&"World") && got.contains(&"Politics"),
        "both sources' vocabulary, not one: {got:?}"
    );
}

#[tokio::test]
async fn re_polling_one_source_changes_nothing() {
    // The steady state, and the reason this must not be an unconditional
    // UPDATE: a feed polled hourly would otherwise rewrite every row it lists,
    // every hour, for ever.
    let (store, feed, _page) = store_with_two_uris().await;
    contribute(&store, &feed, from_feed()).await;
    assert_eq!(
        contribute(&store, &feed, from_feed()).await,
        Upserted::Unchanged
    );
}

#[tokio::test]
async fn the_order_the_contributions_arrive_in_does_not_matter() {
    // Page first, then the feed. A crawl reaches pages in whatever order the
    // scheduler produces, and an object that depends on which arrived first is
    // an object nobody can reason about.
    let (store, feed, page) = store_with_two_uris().await;
    contribute(&store, &page, from_page()).await;
    contribute(&store, &feed, from_feed()).await;

    let object = stored(&store).await;
    assert_eq!(object.text("author"), Some("Paul Adams"));
    assert_eq!(object.text("guid"), Some("urn:uuid:1234"));
    assert_eq!(
        object.text("published_at"),
        Some("2026-09-08T09:00:00+00:00")
    );
    assert_eq!(
        object.summary(),
        Some("A teaser, and then the whole standfirst, ending properly.")
    );
}

#[tokio::test]
async fn a_contribution_never_empties_a_property() {
    // A page that yields nothing for a field must not erase what the feed said.
    // The commonest shape of this: a page with no machine-readable date at all,
    // which is exactly NPR's text-only mirror.
    let (store, feed, page) = store_with_two_uris().await;
    contribute(&store, &feed, from_feed()).await;
    contribute(
        &store,
        &page,
        BTreeMap::from([
            ("title".into(), text("A story someone wrote")),
            ("url".into(), text("https://example.com/news/the-article")),
        ]),
    )
    .await;

    let object = stored(&store).await;
    assert_eq!(
        object.text("published_at"),
        Some("2026-09-08T09:00:00+00:00")
    );
    assert_eq!(object.text("guid"), Some("urn:uuid:1234"));
}

#[tokio::test]
async fn provenance_follows_the_values_through_a_merge() {
    // The merge UPDATE left `property_source` out, so a contribution's rule
    // provenance was discarded and a source could point at a rule that did
    // not write what is there.
    let (store, feed, page) = store_with_two_uris().await;
    let catalog = store.types();

    let stored_with = |uri: &UriId,
                       properties: BTreeMap<String, PropertyValue>,
                       sources: BTreeMap<String, String>| {
        let store = store.clone();
        let uri = uri.clone();
        let catalog = catalog.clone();
        async move {
            let typed = catalog.object("article", properties).expect("valid");
            store
                .objects()
                .upsert(
                    &typed,
                    &Stored {
                        uri: &uri,
                        key: "k",
                        provenance: &[],
                        property_source: &sources,
                        extra: &BTreeMap::new(),
                    },
                )
                .await
                .expect("storing")
                .0
        }
    };

    // The page: a truncated body a rule wrote, and no author.
    let id = stored_with(
        &page,
        BTreeMap::from([
            ("title".into(), text("Fed holds rates steady")),
            ("url".into(), text("https://example.com/news/the-article")),
            (
                "content".into(),
                text("The Federal Reserve held rates steady, and"),
            ),
        ]),
        BTreeMap::from([("content".to_string(), "css:.body".to_string())]),
    )
    .await;
    // The feed: an author a rule wrote, and a longer body from nowhere in
    // particular that replaces the page's.
    stored_with(
        &feed,
        BTreeMap::from([
            ("title".into(), text("Fed holds rates steady")),
            ("url".into(), text("https://example.com/news/the-article")),
            ("author".into(), text("Paul Adams")),
            (
                "content".into(),
                text("The Federal Reserve held rates steady, and signalled no change."),
            ),
        ]),
        BTreeMap::from([("author".to_string(), "css:.byline".to_string())]),
    )
    .await;

    let object = store
        .objects()
        .get(&id)
        .await
        .expect("reading")
        .expect("the object");
    assert_eq!(
        object.property_source.get("author").map(String::as_str),
        Some("css:.byline"),
        "a property the contribution added carries the contribution's source"
    );
    assert!(
        !object.property_source.contains_key("content"),
        "the body was replaced by a value no rule wrote, so no rule is \
         credited with it: {:?}",
        object.property_source
    );
}
