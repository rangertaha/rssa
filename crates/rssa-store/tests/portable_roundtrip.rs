//! Export, import, and get back what you put in.
//!
//! The failure mode this guards is quiet. An export that drops a field, or an
//! import that ignores one, produces a file that looks complete and an
//! installation that looks populated — and the loss is only noticed when
//! something that should have been crawled never is.
//!
//! Every test here therefore asserts on *content* after a full round trip
//! through a second database, not merely that the operation succeeded.

use rssa_core::model::{ExtractRule, RuleKind};
use rssa_core::portable::{Record, Selection};
use rssa_store::Store;
use url::Url;

async fn store() -> Store {
    Store::memory().await.expect("an in-memory store")
}

/// Collect an export into a Vec, which is what a test wants and a socket does
/// not.
async fn export(store: &Store, selection: Selection) -> Vec<Record> {
    let mut out = Vec::new();
    store
        .export(selection, |r| {
            out.push(r);
            Ok(())
        })
        .await
        .expect("exporting");
    out
}

/// A store with one site, two URIs and a rule, so there is something to lose.
async fn populated() -> Store {
    let store = store().await;
    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let fetchable = rssa_core::model::FetchableUrl::of(&url).expect("fetchable");
    let uri = store
        .uris()
        .create(
            &fetchable,
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");

    store
        .uris()
        .set_extract_rules(
            &uri.id,
            &[ExtractRule {
                field: Some("author".into()),
                kind: RuleKind::Css,
                value: ".byline .author".into(),
                priority: 10,
                validation: Some("^[A-Z]".into()),
                normalizer: None,
                rules: Vec::new(),
            }],
        )
        .await
        .expect("setting rules");

    let child = Url::parse("https://example.com/section/world").expect("url");
    let child = rssa_core::model::FetchableUrl::of(&child).expect("fetchable");
    store
        .uris()
        .create(
            &child,
            vec!["html".into()],
            vec![],
            Some(&uri.id),
            Default::default(),
        )
        .await
        .expect("creating a child");

    let domain = store
        .domains()
        .by_host(&rssa_store::repo::DomainKey::of(&url).expect("key"))
        .await
        .expect("looking up")
        .expect("the domain was created with the uri");
    store
        .domains()
        .set_language(&domain.id, Some("en"))
        .await
        .expect("setting the language");

    store
}

#[tokio::test]
async fn the_stream_starts_with_a_header_and_is_in_dependency_order() {
    let records = export(&populated().await, Selection::all()).await;

    assert!(
        matches!(records.first(), Some(Record::Header(_))),
        "the header must come first; a reader checks the format version before \
         anything else"
    );

    // The ordering is the contract: nothing appears before what it refers to,
    // which is what lets an importer read top to bottom with no second pass.
    let orders: Vec<u8> = records.iter().map(Record::order).collect();
    let mut sorted = orders.clone();
    sorted.sort_unstable();
    assert_eq!(
        orders, sorted,
        "records must be emitted in dependency order — a uri before its domain \
         would be a stream that cannot be imported in one pass"
    );
}

#[tokio::test]
async fn a_crawl_survives_a_round_trip_into_an_empty_store() {
    let source = populated().await;
    let records = export(&source, Selection::all()).await;

    let destination = store().await;
    let report = destination.import(records).await.expect("importing");

    assert!(
        report.skipped.is_empty(),
        "nothing should have been refused: {:?}",
        report.skipped
    );
    assert_eq!(report.domains_created, 1);
    assert_eq!(report.uris_created, 2);

    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let uri = destination
        .uris()
        .by_url(&url)
        .await
        .expect("looking up")
        .expect("the feed must exist in the destination");

    assert_eq!(uri.schedules, vec!["@hourly".to_string()]);
    assert_eq!(uri.downloaders, vec!["feed".to_string()]);

    let rule = uri.extract_rules.first().expect("the rule must survive");
    assert_eq!(rule.value, ".byline .author");
    assert_eq!(
        rule.priority, 10,
        "priority decides which rule wins; losing it silently changes what is \
         extracted"
    );
    assert_eq!(
        rule.validation.as_deref(),
        Some("^[A-Z]"),
        "the validation regex is what makes a fallback chain trustworthy"
    );
}

#[tokio::test]
async fn a_domains_language_survives() {
    let source = populated().await;
    let destination = store().await;
    destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let domain = destination
        .domains()
        .by_host(&rssa_store::repo::DomainKey::of(&url).expect("key"))
        .await
        .expect("looking up")
        .expect("the domain");
    assert_eq!(
        domain.lang.as_deref(),
        Some("en"),
        "a global news service that loses a site's language on import files it \
         as unknown for ever"
    );
}

#[tokio::test]
async fn a_discovery_tree_survives() {
    let source = populated().await;
    let destination = store().await;
    destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    let parent_url = Url::parse("https://example.com/feed.xml").expect("url");
    let child_url = Url::parse("https://example.com/section/world").expect("url");

    let parent = destination
        .uris()
        .by_url(&parent_url)
        .await
        .expect("looking up")
        .expect("parent");
    let child = destination
        .uris()
        .by_url(&child_url)
        .await
        .expect("looking up")
        .expect("child");

    assert_eq!(
        child.parent.as_ref(),
        Some(&parent.id),
        "the parent is named by URL and linked after every URI exists; losing it \
         flattens the tree the TUI draws"
    );
}

#[tokio::test]
async fn importing_the_same_stream_twice_changes_nothing_the_second_time() {
    let source = populated().await;
    let records = export(&source, Selection::all()).await;

    let destination = store().await;
    let first = destination.import(records.clone()).await.expect("first");
    let second = destination.import(records).await.expect("second");

    assert_eq!(first.uris_created, 2);
    assert_eq!(
        second.uris_created, 0,
        "keying by URL rather than record id is what makes an import an upsert; \
         a second run creating duplicates would mean it is keyed by neither"
    );
    assert_eq!(second.uris_updated, 2);
    assert_eq!(destination.uris().list().await.expect("listing").len(), 2);
}

#[tokio::test]
async fn a_curated_set_merges_into_an_installation_that_already_has_data() {
    // The point of natural keys: a shared list imports alongside what is there
    // rather than only into an empty database.
    let source = populated().await;
    let destination = populated().await;

    let other = Url::parse("https://elsewhere.example/feed.xml").expect("url");
    let other = rssa_core::model::FetchableUrl::of(&other).expect("fetchable");
    destination
        .uris()
        .create(
            &other,
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .expect("a uri the source does not have");

    destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    assert_eq!(
        destination.uris().list().await.expect("listing").len(),
        3,
        "the destination's own URI must survive an import that does not mention it"
    );
}

#[tokio::test]
async fn an_unknown_format_version_is_refused_rather_than_guessed_at() {
    let destination = store().await;
    let bad = vec![Record::Header(rssa_core::portable::Header {
        rssa: 999,
        ..Default::default()
    })];
    let err = destination
        .import(bad)
        .await
        .expect_err("a future format must be refused");
    assert!(
        err.to_string().contains("999"),
        "the message must name the version it could not read, got: {err}"
    );
}

#[tokio::test]
async fn a_malformed_url_is_skipped_and_the_rest_still_imports() {
    let source = populated().await;
    let mut records = export(&source, Selection::all()).await;

    records.push(Record::Uri(rssa_core::portable::UriRecord {
        url: "not a url at all".into(),
        domain: "example.com".into(),
        title: None,
        parent: None,
        downloaders: vec![],
        schedules: vec![],
        config: Default::default(),
        rules: vec![],
        enabled: true,
    }));

    let destination = store().await;
    let report = destination.import(records).await.expect("importing");

    assert_eq!(
        report.skipped.len(),
        1,
        "the bad record must be reported, not swallowed"
    );
    assert_eq!(
        report.uris_created, 2,
        "one malformed URL in a list of two thousand must not discard the other \
         1,999"
    );
}

#[tokio::test]
async fn the_definition_selection_carries_no_events() {
    let source = populated().await;
    let uri = source.uris().list().await.expect("uris").remove(0);
    let mut e =
        rssa_core::model::Event::new(uri.id.clone(), uri.domain.clone(), chrono::Utc::now());
    e.url = "https://example.com/1".into();
    e.title = "Rates rise".into();
    e.set_text("author", "Paula Adams");
    source.events().store(&e).await.expect("storing");

    let records = export(&source, Selection::definition()).await;
    assert!(
        !records.iter().any(|r| matches!(r, Record::Event(_))),
        "the definition selection must carry no events"
    );
    assert!(records.iter().any(|r| matches!(r, Record::Uri(_))));
}

#[tokio::test]
async fn an_event_survives_a_round_trip_with_its_extra() {
    let source = populated().await;
    let uri = source.uris().list().await.expect("uris").remove(0);
    let now = chrono::Utc::now();
    let mut e = rssa_core::model::Event::new(uri.id.clone(), uri.domain.clone(), now);
    e.url = "https://example.com/1".into();
    e.title = "Rates rise".into();
    e.summary = Some("Central bank moves.".into());
    e.published = Some(now - chrono::Duration::hours(1));
    e.set_text("author", "Paula Adams");
    e.valid = false;
    source.events().store(&e).await.expect("storing");

    let records = export(&source, Selection::all()).await;
    assert!(records.iter().any(|r| matches!(r, Record::Event(_))));

    let destination = store().await;
    let report = destination
        .import(records.clone())
        .await
        .expect("importing");
    assert_eq!(report.events_created, 1, "{report:?}");
    let got = destination
        .events()
        .get("https://example.com/1")
        .await
        .expect("get")
        .expect("imported");
    assert_eq!(got.title, "Rates rise");
    assert_eq!(got.author(), Some("Paula Adams"));
    assert_eq!(got.summary.as_deref(), Some("Central bank moves."));
    assert!(!got.valid, "the verdict travels with the event");
    assert_eq!(
        got.published.map(|p| p.timestamp()),
        e.published.map(|p| p.timestamp())
    );

    let second = destination.import(records).await.expect("re-importing");
    assert_eq!(second.events_created, 0);
    assert_eq!(destination.events().count().await.expect("count"), 1);
}

#[tokio::test]
async fn an_event_whose_uri_is_not_tracked_here_is_reported_not_guessed_at() {
    let source = populated().await;
    let uri = source.uris().list().await.expect("uris").remove(0);
    let mut e =
        rssa_core::model::Event::new(uri.id.clone(), uri.domain.clone(), chrono::Utc::now());
    e.url = "https://example.com/1".into();
    e.title = "Rates rise".into();
    source.events().store(&e).await.expect("storing");

    let records: Vec<Record> = export(&source, Selection::all())
        .await
        .into_iter()
        .filter(|r| !matches!(r, Record::Uri(_) | Record::Domain(_)))
        .collect();
    let destination = store().await;
    let report = destination.import(records).await.expect("importing");
    assert_eq!(report.events_created, 0);
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert!(
        report.skipped[0].contains("not tracked"),
        "{:?}",
        report.skipped
    );
}
