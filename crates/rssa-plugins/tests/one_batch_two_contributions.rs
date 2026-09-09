//! Two contributions to one article, in one batch, meet at the store.
//!
//! # What this replaces
//!
//! The merge lane used to group a run's items by identity and fold them in
//! memory before the pipeline saw them, and `fingerprint` collapsed whatever
//! survived that by keeping the first of each key. Between them, two
//! downloaders reading one article produced one object before anything was
//! stored.
//!
//! Both are gone, because the store already answers the question.
//! `Objects::upsert` combines a contribution with what is there by `key` — it
//! has to, since a contribution arriving next week cannot be folded in memory —
//! so folding in the lane was a second implementation of one policy. They had
//! already drifted: the lane was plain "longest wins" while the store refused
//! to replace a body that did not look truncated, so one article merged
//! differently depending on whether its two sources arrived together.
//!
//! This is the property that has to hold now: both objects reach the exporter,
//! and what is stored carries what each of them knew.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{Object, UriId};
use rssa_core::plugin::{Batch, Exporter};
use rssa_store::Store;
use std::collections::BTreeMap;

/// The feed's contribution: the date and the guid, and a truncated body.
fn from_feed() -> Object {
    let mut o = Object::empty("article");
    o.key = "https://example.com/news/the-article".into();
    o.set_text("title", "Fed holds rates steady");
    o.set_text("url", "https://example.com/news/the-article");
    o.set_text("published_at", "2026-03-04T09:30:00Z");
    o.set_text("guid", "tag:example.com,2026:1");
    o.set_text("content", "The Federal Reserve held rates steady, and");
    o
}

/// The page's contribution: the whole body and an image, and no date at all.
fn from_page() -> Object {
    let mut o = Object::empty("article");
    o.key = "https://example.com/news/the-article".into();
    o.set_text("title", "Fed holds rates steady");
    o.set_text("url", "https://example.com/news/the-article");
    o.set_text("image", "https://example.com/lead.jpg");
    o.set_text(
        "content",
        "The Federal Reserve held rates steady, and signalled no change \
         before the summer.",
    );
    o
}

#[tokio::test]
async fn both_contributions_survive_the_same_batch() {
    let store = Store::memory().await.expect("an in-memory store");
    let url = url::Url::parse("https://example.com/feed.xml").expect("a url");
    let uri = store
        .uris()
        .create(
            &rssa_core::model::FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into(), "html".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");

    let mut feed = from_feed();
    let mut page = from_page();
    feed.uri = uri.id.clone();
    feed.domain = uri.domain.clone();
    page.uri = uri.id.clone();
    page.domain = uri.domain.clone();

    let batch = Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new(uri.id.0.clone()),
        objects: vec![feed, page],
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    };

    let report = rssa_plugins::exporters::store::StoreExporter::new(store.clone())
        .export(&batch)
        .await
        .expect("exporting");
    assert!(report.failed.is_none(), "neither contribution is refused");

    assert_eq!(
        store.objects().count().await.expect("counting"),
        1,
        "the same key is one article, not two"
    );

    let stored = store
        .objects()
        .list(&rssa_store::repo::ObjectFilter {
            limit: 10,
            ..Default::default()
        })
        .await
        .expect("listing")
        .pop()
        .expect("the article");

    let text = |name: &str| match stored.properties.get(name) {
        Some(PropertyValue::Text(s)) => Some(s.as_str()),
        _ => None,
    };

    // The INSTANT, not the spelling. `published_at` binds an indexed column, so
    // SurrealDB stores it as a native datetime and renders it back with an
    // explicit `+00:00` rather than the `Z` the normalizer emits. Both are RFC
    // 3339 and the same moment; a property that binds no column keeps the
    // string it was given. Worth knowing before comparing dates as text.
    assert_eq!(
        text("published_at")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.to_utc()),
        chrono::DateTime::parse_from_rfc3339("2026-03-04T09:30:00Z")
            .ok()
            .map(|d| d.to_utc()),
        "only the feed knew when it was published"
    );
    assert_eq!(
        text("guid"),
        Some("tag:example.com,2026:1"),
        "only the feed knew the publisher's identifier"
    );
    assert_eq!(
        text("image"),
        Some("https://example.com/lead.jpg"),
        "only the page had the lead image"
    );
    assert_eq!(
        text("content"),
        Some(
            "The Federal Reserve held rates steady, and signalled no change \
             before the summer."
        ),
        "the page's full body replaced the feed's truncated one — which is the \
         whole reason for running a scraper alongside a feed"
    );
}

#[tokio::test]
async fn the_second_contribution_is_reported_as_a_merge_not_a_refusal() {
    // The unique index on `key` is what settles this, and it must read as a
    // merge rather than as a duplicate the exporter dropped: an export that
    // reported the second as failed would make every multi-downloader URI look
    // permanently unhealthy.
    let store = Store::memory().await.expect("an in-memory store");
    let url = url::Url::parse("https://example.com/feed.xml").expect("a url");
    let uri = store
        .uris()
        .create(
            &rssa_core::model::FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");

    let with_uri = |mut o: Object| {
        o.uri = uri.id.clone();
        o.domain = uri.domain.clone();
        o
    };

    let batch = Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new(uri.id.0.clone()),
        objects: vec![with_uri(from_feed()), with_uri(from_page())],
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    };

    let report = rssa_plugins::exporters::store::StoreExporter::new(store)
        .export(&batch)
        .await
        .expect("exporting");

    assert!(report.failed.is_none());
    assert_eq!(
        report.exported + report.duplicates,
        2,
        "both objects are accounted for: {report:?}"
    );
}

/// Unused, but kept so the shape of a property map is visible next to the
/// objects above.
#[allow(dead_code)]
fn empty() -> BTreeMap<String, PropertyValue> {
    BTreeMap::new()
}
