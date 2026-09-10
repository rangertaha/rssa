//! One story, two downloaders, one batch — and one event that carries what
//! each of them knew.
//!
//! A feed entry and the page behind it arrive in the same run. The feed knew
//! the date and the guid and had a truncated body; the page had the whole
//! body and an image and no date. Both reach the exporter, and the store
//! folds the second into the first by URL.

use rssa_core::model::{DomainId, Event, UriId};
use rssa_core::plugin::{Batch, Exporter};
use rssa_store::Store;

fn at(uri: &rssa_core::model::Uri) -> Event {
    let mut e = Event::new(uri.id.clone(), uri.domain.clone(), chrono::Utc::now());
    e.url = "https://example.com/news/the-article".into();
    e.title = "Fed holds rates steady".into();
    e
}

/// The feed's contribution: the date and the guid, and a truncated body.
fn from_feed(uri: &rssa_core::model::Uri) -> Event {
    let mut e = at(uri);
    e.published = chrono::DateTime::parse_from_rfc3339("2026-03-04T09:30:00Z")
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc));
    e.set_text("guid", "tag:example.com,2026:1");
    e.set_text("content", "The Federal Reserve held rates steady, and");
    e.provenance.push("feed".into());
    e
}

/// The page's contribution: the whole body and an image, and no date at all.
fn from_page(uri: &rssa_core::model::Uri) -> Event {
    let mut e = at(uri);
    e.set_text("image", "https://example.com/lead.jpg");
    e.set_text(
        "content",
        "The Federal Reserve held rates steady, and signalled no change \
         before the summer.",
    );
    e.provenance.push("html".into());
    e
}

async fn uri(store: &Store) -> rssa_core::model::Uri {
    let url = url::Url::parse("https://example.com/feed.xml").expect("a url");
    store
        .uris()
        .create(
            &rssa_core::model::FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into(), "html".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri")
}

#[tokio::test]
async fn both_contributions_survive_the_same_batch() {
    let store = Store::memory().await.expect("an in-memory store");
    let uri = uri(&store).await;
    let batch = Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new(uri.id.0.clone()),
        domain: DomainId::new(uri.domain.0.clone()),
        events: vec![from_feed(&uri), from_page(&uri)],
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
        store.events().count().await.expect("counting"),
        1,
        "the same url is one event, not two"
    );

    let stored = store
        .events()
        .get("https://example.com/news/the-article")
        .await
        .expect("get")
        .expect("the event");
    assert_eq!(
        stored.published.map(|p| p.timestamp()),
        chrono::DateTime::parse_from_rfc3339("2026-03-04T09:30:00Z")
            .ok()
            .map(|d| d.timestamp()),
        "only the feed knew when it was published"
    );
    assert_eq!(stored.text("guid"), Some("tag:example.com,2026:1"));
    assert_eq!(stored.text("image"), Some("https://example.com/lead.jpg"));
    assert_eq!(
        stored.content(),
        Some(
            "The Federal Reserve held rates steady, and signalled no change \
             before the summer."
        ),
        "the page's full body replaced the feed's truncated one — the whole \
         reason for running a scraper alongside a feed"
    );
    assert_eq!(
        stored.provenance,
        vec!["feed".to_string(), "html".to_string()]
    );
}

#[tokio::test]
async fn the_second_contribution_is_reported_as_a_duplicate_not_a_refusal() {
    // An export that reported the second as failed would make every
    // multi-downloader URI look permanently unhealthy.
    let store = Store::memory().await.expect("an in-memory store");
    let uri = uri(&store).await;
    let batch = Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new(uri.id.0.clone()),
        domain: DomainId::new(uri.domain.0.clone()),
        events: vec![from_feed(&uri), from_page(&uri)],
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    };
    let report = rssa_plugins::exporters::store::StoreExporter::new(store)
        .export(&batch)
        .await
        .expect("exporting");
    assert!(report.failed.is_none());
    assert_eq!(report.exported, 1);
    assert_eq!(report.duplicates, 1);
}
