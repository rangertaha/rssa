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
use rssa_store::repo::Stored;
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
        second.relations_created, 0,
        "a re-import must report nothing created. The catalog write is an upsert \
         so no data was duplicated — but a report claiming five creations when \
         nothing changed is the report lying, and telling those apart is the \
         only reason it counts at all."
    );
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
async fn the_definition_selection_carries_no_objects() {
    let records = export(&populated().await, Selection::definition()).await;
    assert!(
        !records.iter().any(|r| matches!(r, Record::Object(_))),
        "the definition selection is the small, readable, shareable one"
    );
    assert!(records.iter().any(|r| matches!(r, Record::Uri(_))));
}

// ---------------------------------------------------------------- the graph
//
// Objects and links are the half of the format that has to survive being
// re-keyed. Everything in it is addressed by *natural* identity — an object by
// its content key, an edge by its endpoints' keys, a topic by its name — because
// a record id from one installation means nothing in another. The failure that
// causes is not an error: the import succeeds, and the graph comes out
// disconnected.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{ObjectId, UriId};
use std::collections::BTreeMap;

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

/// Store one object of `kind`, and hand back its id.
async fn object(
    store: &Store,
    uri: &UriId,
    kind: &str,
    key: &str,
    properties: BTreeMap<String, PropertyValue>,
) -> ObjectId {
    let typed = store
        .types()
        .object(kind, properties)
        .expect("a valid object");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri,
                key,
                provenance: &["feed".into()],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("a new key must store")
}

/// A store holding an article, its author, and the edge between them.
async fn with_a_graph() -> Store {
    let store = populated().await;
    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let uri = store
        .uris()
        .by_url(&url)
        .await
        .expect("looking up")
        .expect("the feed");

    let article = object(
        &store,
        &uri.id,
        "article",
        "key-article",
        BTreeMap::from([
            ("title".to_string(), text("Fed holds rates steady")),
            ("url".to_string(), text("https://example.com/1")),
            ("author".to_string(), text("Jane Smith")),
        ]),
    )
    .await;

    let person = object(
        &store,
        &uri.id,
        "person",
        "key-person",
        BTreeMap::from([("full_name".to_string(), text("Jane Smith"))]),
    )
    .await;

    let topic = store
        .topics()
        .create("business", None)
        .await
        .expect("creating a topic");
    store
        .objects()
        .add_topic(&article, &topic.id, false, 1.0)
        .await
        .expect("tagging");

    let edge = store
        .types()
        .edge("authored_by", "article", "person", BTreeMap::new())
        .expect("article -authored_by-> person is declared");
    store
        .links()
        .relate(&edge, &article, &person)
        .await
        .expect("relating");

    store
}

#[tokio::test]
async fn an_object_survives_a_round_trip_with_its_properties_and_tags() {
    let source = with_a_graph().await;
    let destination = store().await;
    let report = destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    assert!(
        report.skipped.is_empty(),
        "nothing should have been refused: {:?}",
        report.skipped
    );
    assert_eq!(report.objects_created, 2);

    let id = destination
        .objects()
        .id_by_key("key-article")
        .await
        .expect("looking up")
        .expect("the article must exist in the destination");
    let got = destination
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("it");

    assert_eq!(got.title(), "Fed holds rates steady");
    assert_eq!(
        got.author(),
        Some("Jane Smith"),
        "properties are flattened into one map on the wire; the spine/bag split \
         is a storage detail of whoever wrote the file, not something the reader \
         inherits"
    );

    let topics = destination.topics().list().await.expect("listing");
    let business = topics
        .iter()
        .find(|t| t.name == "business")
        .expect("a topic named in an object must be created if it is missing");
    assert_eq!(
        got.topics,
        vec![business.id.clone()],
        "tags are carried by NAME, since a topic id from another installation \
         addresses nothing here"
    );
}

#[tokio::test]
async fn an_edge_survives_and_still_points_at_the_right_objects() {
    let source = with_a_graph().await;
    let destination = store().await;
    let report = destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    assert_eq!(report.links_created, 1);

    let article = destination
        .objects()
        .id_by_key("key-article")
        .await
        .expect("looking up")
        .expect("the article");
    let person = destination
        .objects()
        .id_by_key("key-person")
        .await
        .expect("looking up")
        .expect("the person");

    let edges = destination
        .links()
        .out_of(&article)
        .await
        .expect("traversing");
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].kind, "authored_by");
    assert_eq!(
        edges[0].to, person,
        "endpoints travel as object KEYS and are resolved on arrival; a record \
         id would have imported cleanly and pointed at nothing"
    );
}

#[tokio::test]
async fn re_importing_a_graph_creates_no_second_copy() {
    let source = with_a_graph().await;
    let records = export(&source, Selection::all()).await;

    let destination = store().await;
    destination.import(records.clone()).await.expect("first");
    let second = destination.import(records).await.expect("second");

    assert_eq!(second.objects_created, 0);
    assert_eq!(
        second.links_created, 0,
        "the unique index on (in, out, kind) is what makes an edge idempotent; \
         a second copy would double every traversal's results for ever"
    );
    assert_eq!(destination.objects().count().await.expect("counting"), 2);
    assert_eq!(destination.links().count().await.expect("counting"), 1);
}

#[tokio::test]
async fn an_edge_the_relationship_forbids_is_refused_on_import() {
    // An import is not a privileged writer. It goes through `Catalog::edge`
    // like an agent's request, so a hand-edited file cannot introduce an edge
    // the catalog says is impossible — which is the entire argument for the
    // sole-constructor design.
    let source = with_a_graph().await;
    let mut records = export(&source, Selection::all()).await;
    records.push(Record::Link(rssa_core::portable::LinkRecord {
        // `works_for` runs person -> organization; this asserts it the wrong
        // way round between two things that are neither.
        relation: "works_for".into(),
        from: "key-article".into(),
        to: "key-person".into(),
        properties: Default::default(),
    }));

    let destination = store().await;
    let report = destination.import(records).await.expect("importing");

    assert_eq!(
        report.links_created, 1,
        "the legitimate edge must still be created"
    );
    assert_eq!(report.skipped.len(), 1);
    assert!(
        report.skipped[0].contains("works_for"),
        "the refusal must name the relationship: {:?}",
        report.skipped
    );
}

#[tokio::test]
async fn an_object_whose_uri_is_not_tracked_here_is_reported_not_guessed_at() {
    let source = with_a_graph().await;
    let records = export(&source, Selection::all()).await;

    // A destination with the catalog and the topics but none of the crawl.
    let destination = store().await;
    let report = destination
        .import(
            records
                .into_iter()
                .filter(|r| !matches!(r, Record::Uri(_) | Record::Domain(_)))
                .collect::<Vec<_>>(),
        )
        .await
        .expect("importing");

    assert_eq!(report.objects_created, 0);
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.contains("not tracked here")),
        "attaching an object to some other URI would corrupt both the `found` \
         edge and that URI's object count, so it is refused and said out loud: \
         {:?}",
        report.skipped
    );
}

#[tokio::test]
async fn a_type_declared_by_the_stream_can_describe_the_objects_in_it() {
    // The ordering contract earns its keep here: types come before objects, and
    // the catalog an object is validated against is the one the stream has
    // built up so far — not the one this installation happened to start with.
    let source = with_a_graph().await;
    let records = export(&source, Selection::all()).await;

    let destination = store().await;
    let report = destination.import(records).await.expect("importing");
    assert!(
        report.skipped.is_empty(),
        "an object of a type the stream declares must not be refused for a type \
         the destination has not written yet: {:?}",
        report.skipped
    );
}

#[tokio::test]
async fn the_definition_selection_carries_no_links_either() {
    let records = export(&with_a_graph().await, Selection::definition()).await;
    assert!(!records.iter().any(|r| matches!(r, Record::Object(_))));
    assert!(!records.iter().any(|r| matches!(r, Record::Link(_))));
}

#[tokio::test]
async fn asking_for_links_alone_widens_to_what_they_need() {
    // `Selection::closed` is not a convenience. An export of edges whose
    // objects are missing imports into a graph of dangling references, and the
    // person who discovers that is whoever restores it.
    let records = export(
        &with_a_graph().await,
        Selection {
            catalog: false,
            crawl: false,
            objects: false,
            links: true,
        },
    )
    .await;

    assert!(records.iter().any(|r| matches!(r, Record::Link(_))));
    assert!(records.iter().any(|r| matches!(r, Record::Object(_))));
    assert!(records.iter().any(|r| matches!(r, Record::Uri(_))));
    assert!(records.iter().any(|r| matches!(r, Record::Type(_))));
}

#[tokio::test]
async fn an_imported_feed_reports_how_many_objects_it_holds() {
    let source = with_a_graph().await;
    let destination = store().await;
    destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let uri = destination
        .uris()
        .by_url(&url)
        .await
        .expect("looking up")
        .expect("the feed");

    assert_eq!(
        uri.object_count, 2,
        "`object_count` is a cache of a count and it is maintained on the fetch \
         path; an import that does not raise it leaves `rssa feed list` showing \
         0 for a feed holding two thousand objects, with nothing anywhere to \
         recompute it"
    );
}

#[tokio::test]
async fn the_breakdown_accounts_for_everything_the_total_counts() {
    // The two were spelled out separately — `created()` summed seven fields and
    // the CLI listed five — so an import of objects reported a total nothing on
    // screen added up to. Both now come from one enumeration, and this is what
    // says so.
    let source = with_a_graph().await;
    let destination = store().await;
    let report = destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    assert!(
        report.objects_created > 0,
        "the fixture must create objects"
    );
    assert_eq!(
        report
            .created_counts()
            .iter()
            .map(|(_, n)| n)
            .sum::<usize>(),
        report.created(),
        "the itemised breakdown must add up to the total, or one of them is \
         hiding a whole kind of record"
    );
    assert!(
        report
            .created_counts()
            .iter()
            .any(|(label, n)| *label == "objects" && *n > 0),
        "and objects must appear in it by name"
    );
}

// ------------------------------------------------- what a seed carries
//
// These two were exported faithfully, written to the file, and dropped on the
// way back in — found by seeding a real directory of 934 publications and 722
// domains and finding not one title and not one tag in the database. Nothing
// failed: both columns are nullable, and a feed usually supplies a title on its
// first fetch, so the loss only shows on a list of feeds that have never run —
// which is exactly what a seed is.

#[tokio::test]
async fn a_uris_title_survives_into_an_empty_store() {
    let source = store().await;
    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let uri = source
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
    source
        .uris()
        .update(
            &uri.id,
            rssa_store::repo::UriUpdate {
                title: Some("The Example Herald".into()),
                ..Default::default()
            },
        )
        .await
        .expect("naming it");

    let destination = store().await;
    destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    let landed = destination
        .uris()
        .by_url(&url)
        .await
        .expect("looking up")
        .expect("the feed");
    assert_eq!(
        landed.title.as_deref(),
        Some("The Example Herald"),
        "`Uris::create` takes no title, so an import that does not apply one \
         afterwards creates the URI and discards its name. A seed of two \
         thousand publications then lists two thousand hostnames."
    );
}

#[tokio::test]
async fn a_domains_tags_survive() {
    let source = populated().await;
    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let domain = source
        .domains()
        .by_host(&rssa_store::repo::DomainKey::of(&url).expect("key"))
        .await
        .expect("looking up")
        .expect("the domain");
    source
        .domains()
        .set_tags(&domain.id, &["country:gbr".into(), "wire".into()])
        .await
        .expect("tagging");

    let destination = store().await;
    destination
        .import(export(&source, Selection::all()).await)
        .await
        .expect("importing");

    let landed = destination
        .domains()
        .by_host(&rssa_store::repo::DomainKey::of(&url).expect("key"))
        .await
        .expect("looking up")
        .expect("the domain");
    assert_eq!(
        landed.tags,
        vec!["country:gbr".to_string(), "wire".to_string()],
        "tags were exported and never imported. They are how a seed says what a \
         site IS — which country it publishes from, which list it came off — and \
         losing them makes the seed's whole classification invisible."
    );
}

#[tokio::test]
async fn a_relationship_the_stream_declares_is_usable_for_the_links_that_follow_it() {
    // The catalog the stream built was written to the database and the
    // in-memory snapshot was not refreshed, so `apply_links` — ten lines
    // later — validated the file's edges against the catalog the
    // installation started with and refused every relationship the file had
    // just declared. The running server kept doing the same until restart.
    let source = with_a_graph().await;
    let mut records = export(&source, Selection::all()).await;

    let cites = rssa_core::portable::RelationRecord {
        order: 9,
        name: "cites".into(),
        label: None,
        plural: None,
        description: None,
        from: "article".into(),
        object: "article".into(),
        required: false,
        cardinality: None,
        from_property: None,
        properties: vec![],
    };
    let second = rssa_core::portable::ObjectRecord {
        key: "key-cited".into(),
        type_name: "article".into(),
        uris: vec!["https://example.com/feed.xml".into()],
        properties: BTreeMap::from([
            ("title".to_string(), serde_json::json!("The cited story")),
            (
                "url".to_string(),
                serde_json::json!("https://example.com/2"),
            ),
        ]),
        property_source: BTreeMap::new(),
        topics: vec![],
        fetched_at: None,
    };
    let link = rssa_core::portable::LinkRecord {
        relation: "cites".into(),
        from: "key-article".into(),
        to: "key-cited".into(),
        properties: BTreeMap::new(),
    };
    // Dependency order: the relationship before the objects, the objects
    // before the link.
    let at = records
        .iter()
        .position(|r| matches!(r, Record::Object(_)))
        .expect("objects in the stream");
    records.insert(at, Record::Relation(cites));
    records.push(Record::Object(second));
    records.push(Record::Link(link));

    let destination = store().await;
    let report = destination.import(records).await.expect("importing");

    assert_eq!(report.relations_created, 1);
    assert!(
        report.skipped.iter().all(|s| !s.contains("cites")),
        "a relationship the stream declared must be usable by the links that \
         follow it in the same stream: {:?}",
        report.skipped
    );
    assert!(
        destination
            .types()
            .relation_of("article", "cites")
            .is_some(),
        "and the running catalog knows it without a restart"
    );
}

#[tokio::test]
async fn an_import_adds_a_source_to_an_object_already_here() {
    // The object is here, found by one feed; the file says a second feed
    // carried it too. Skipping the object whole left it held by the first
    // feed alone — and deleted with it, though the file said otherwise.
    let source = with_a_graph().await;
    let records = export(&source, Selection::all()).await;

    let destination = store().await;
    destination
        .import(records.clone())
        .await
        .expect("the first import");

    // A second feed, here and in the file, that also found the article.
    let other = Url::parse("https://example.com/politics/feed.xml").expect("url");
    let other = destination
        .uris()
        .create(
            &rssa_core::model::FetchableUrl::of(&other).expect("fetchable"),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .expect("a second feed");
    let records: Vec<Record> = records
        .into_iter()
        .map(|r| match r {
            Record::Object(mut o) if o.key == "key-article" => {
                o.uris.push("https://example.com/politics/feed.xml".into());
                Record::Object(o)
            }
            other => other,
        })
        .collect();

    let report = destination
        .import(records)
        .await
        .expect("the second import");
    assert_eq!(report.objects_created, 0);

    let article = destination
        .objects()
        .id_by_key("key-article")
        .await
        .expect("looking up")
        .expect("the article");
    let sources = destination
        .objects()
        .get(&article)
        .await
        .expect("reading")
        .expect("the article")
        .sources;
    assert!(
        sources.contains(&other.id),
        "the second feed now holds the article too: {sources:?}"
    );
    let counted = destination
        .uris()
        .get(&other.id)
        .await
        .expect("fetching")
        .expect("the feed");
    assert_eq!(
        counted.object_count, 1,
        "and its counter says so, since that is what the counter counts"
    );
}
