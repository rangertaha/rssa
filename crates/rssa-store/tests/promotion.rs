//! Deterministic promotion: the byline becomes a person, and the same byline
//! twice becomes the same person.
//!
//! # What this is guarding
//!
//! The whole value of promotion is in the second sentence. Making a `person`
//! object per article is easy and worth nothing — it is a string copied into a
//! second table. What makes the graph a graph is that two articles by one
//! writer reach ONE object, so "everything by Paul Adams" is a traversal
//! rather than a text search, and that identity is the part with a way to go
//! quietly wrong: a key that varies with spelling, or with the source, or with
//! the moment, produces a database that looks right and answers that question
//! with one article.
//!
//! # And that promotion is declared, not remembered
//!
//! `RelationDef.from_property` is the whole declaration. There is no table in
//! the pipeline to keep in step, which is deliberate — a table is how you get a
//! relationship nothing ever builds, with nothing to say so.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{DomainId, FetchableUrl, ObjectId, UriId};
use rssa_store::repo::Stored;
use rssa_store::Store;
use std::collections::BTreeMap;
use url::Url;

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

async fn store_with_uri() -> (Store, UriId, DomainId) {
    let store = Store::memory().await.expect("an in-memory store");
    let url = Url::parse("https://example.com/feed.xml").expect("url");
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
    let domain = uri.domain.clone();
    (store, uri.id, domain)
}

/// Store an article and promote it, exactly as the store exporter does.
async fn store_and_promote(
    store: &Store,
    uri: &UriId,
    domain: &DomainId,
    key: &str,
    properties: BTreeMap<String, PropertyValue>,
) -> (ObjectId, rssa_store::repo::Promoted) {
    let catalog = store.types();
    let typed = catalog
        .object("article", properties.clone())
        .expect("a valid article");
    let about = Stored {
        uri,
        domain,
        key,
        provenance: &[],
        property_source: &BTreeMap::new(),
        extra: &BTreeMap::new(),
    };
    let id = store
        .objects()
        .insert(&typed, &about)
        .await
        .expect("storing")
        .expect("a new object");
    let report = store
        .promotions()
        .apply(&id, "article", &properties, &about)
        .await;
    assert!(
        report.refused.is_empty(),
        "promotion refused something: {:?}",
        report.refused
    );
    (id, report)
}

fn article(title: &str, url: &str, author: &str) -> BTreeMap<String, PropertyValue> {
    BTreeMap::from([
        ("title".to_string(), text(title)),
        ("url".to_string(), text(url)),
        ("author".to_string(), text(author)),
    ])
}

/// The kinds and titles at the far end of an object's edges.
async fn edges_from(store: &Store, id: &ObjectId) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for link in store.links().out_of(id).await.expect("listing edges") {
        let to = store
            .objects()
            .get(&link.to)
            .await
            .expect("reading")
            .expect("the far end exists");
        found.push((link.kind.clone(), to.kind.clone(), to.title().to_string()));
    }
    found.sort();
    found
}

#[tokio::test]
async fn an_articles_author_becomes_a_person_and_an_edge() {
    let (store, uri, domain) = store_with_uri().await;
    let (id, report) = store_and_promote(
        &store,
        &uri,
        &domain,
        "a1",
        article("A story", "https://example.com/a", "Paul Adams"),
    )
    .await;

    assert_eq!(report.objects_created, 1);
    assert_eq!(report.edges_created, 1);
    assert_eq!(
        edges_from(&store, &id).await,
        vec![(
            "authored_by".to_string(),
            "person".to_string(),
            "Paul Adams".to_string()
        )]
    );
}

#[tokio::test]
async fn two_articles_by_one_writer_reach_one_person() {
    // THE test. A person object per article is a string copied into a second
    // table; one object for both is what makes "everything by this writer" a
    // traversal.
    let (store, uri, domain) = store_with_uri().await;
    let (first, _) = store_and_promote(
        &store,
        &uri,
        &domain,
        "a1",
        article("A story", "https://example.com/a", "Paul Adams"),
    )
    .await;
    let (second, report) = store_and_promote(
        &store,
        &uri,
        &domain,
        "a2",
        article("Another story", "https://example.com/b", "Paul Adams"),
    )
    .await;

    assert_eq!(
        report.objects_created, 0,
        "the second article must REUSE the person, not make a second one"
    );
    assert_eq!(report.objects_reused, 1);
    assert_eq!(report.edges_created, 1, "but it is a new edge");

    let people = store
        .objects()
        .list(&rssa_store::repo::ObjectFilter {
            kind: Some("person".to_string()),
            ..Default::default()
        })
        .await
        .expect("listing people");
    assert_eq!(people.len(), 1, "one writer, one person: {people:?}");

    // Both articles point at that one person.
    let (_, to_first) = (
        edges_from(&store, &first).await,
        store.links().out_of(&first).await.expect("edges"),
    );
    let to_second = store.links().out_of(&second).await.expect("edges");
    assert_eq!(to_first[0].to, to_second[0].to);
}

#[tokio::test]
async fn a_byline_written_two_ways_is_one_person() {
    // Trimmed and lowercased for the key, because "Paul Adams" and "paul
    // adams " are one byline written twice — whitespace and casing differ
    // between a feed and a page for the same writer routinely.
    let (store, uri, domain) = store_with_uri().await;
    store_and_promote(
        &store,
        &uri,
        &domain,
        "a1",
        article("A story", "https://example.com/a", "Paul Adams"),
    )
    .await;
    let (_, report) = store_and_promote(
        &store,
        &uri,
        &domain,
        "a2",
        article("Another", "https://example.com/b", "  paul adams "),
    )
    .await;
    assert_eq!(report.objects_reused, 1);
}

#[tokio::test]
async fn two_different_writers_are_two_people() {
    // The other direction, and the one a too-clever key breaks: collapsing
    // everybody into one object also makes every traversal answer "everything".
    let (store, uri, domain) = store_with_uri().await;
    store_and_promote(
        &store,
        &uri,
        &domain,
        "a1",
        article("A story", "https://example.com/a", "Paul Adams"),
    )
    .await;
    let (_, report) = store_and_promote(
        &store,
        &uri,
        &domain,
        "a2",
        article("Another", "https://example.com/b", "Henry Moore"),
    )
    .await;
    assert_eq!(report.objects_created, 1);
    assert_eq!(report.objects_reused, 0);
}

#[tokio::test]
async fn a_person_and_an_organization_of_one_name_are_two_objects() {
    // "Reuters" is a byline AND a publisher on the same wire story, so one
    // page really does promote one name into two types.
    //
    // Note what this does NOT prove. These two keys differ because `person`
    // identifies by `full_name` and `organization` by `name`, and the property
    // NAME is in the hash — so they would differ even if the kind were not.
    // That the kind is in there too matters for a catalog where two types
    // identify by the same property name, which an agent may declare at any
    // time, and it is proved where it belongs: `identity_key`'s own tests in
    // `rssa_core::entity`.
    let (store, uri, domain) = store_with_uri().await;
    let mut properties = article("A story", "https://example.com/a", "Reuters");
    properties.insert("publisher".to_string(), text("Reuters"));

    let (id, report) = store_and_promote(&store, &uri, &domain, "a1", properties).await;
    assert_eq!(report.objects_created, 2, "a person AND an organization");
    assert_eq!(
        edges_from(&store, &id).await,
        vec![
            (
                "authored_by".to_string(),
                "person".to_string(),
                "Reuters".to_string()
            ),
            (
                "published_by".to_string(),
                "organization".to_string(),
                "Reuters".to_string()
            ),
        ]
    );
}

#[tokio::test]
async fn an_article_with_no_author_promotes_nothing() {
    let (store, uri, domain) = store_with_uri().await;
    let (id, report) = store_and_promote(
        &store,
        &uri,
        &domain,
        "a1",
        BTreeMap::from([
            ("title".to_string(), text("A story")),
            ("url".to_string(), text("https://example.com/a")),
        ]),
    )
    .await;
    assert_eq!(report, Default::default());
    assert!(edges_from(&store, &id).await.is_empty());
}

#[tokio::test]
async fn a_blank_author_promotes_nothing() {
    // An empty person is the worst possible object: it satisfies the type,
    // gets a stable key, and every article missing a byline points at it.
    let (store, uri, domain) = store_with_uri().await;
    let (_, report) = store_and_promote(
        &store,
        &uri,
        &domain,
        "a1",
        article("A story", "https://example.com/a", "   "),
    )
    .await;
    assert_eq!(report, Default::default());
}

#[tokio::test]
async fn promoting_the_same_article_twice_adds_no_second_edge() {
    // Not the crawl's path — the exporter skips a duplicate insert — but the
    // property that makes it safe if anything ever does call it twice.
    let (store, uri, domain) = store_with_uri().await;
    let properties = article("A story", "https://example.com/a", "Paul Adams");
    let (id, _) = store_and_promote(&store, &uri, &domain, "a1", properties.clone()).await;

    let about = Stored {
        uri: &uri,
        domain: &domain,
        key: "a1",
        provenance: &[],
        property_source: &BTreeMap::new(),
        extra: &BTreeMap::new(),
    };
    let again = store
        .promotions()
        .apply(&id, "article", &properties, &about)
        .await;
    assert_eq!(again.objects_reused, 1);
    assert_eq!(again.edges_created, 0);
    assert_eq!(again.edges_existing, 1);
    assert_eq!(edges_from(&store, &id).await.len(), 1);
}

#[tokio::test]
async fn a_promoted_object_records_where_it_came_from() {
    let (store, uri, domain) = store_with_uri().await;
    store_and_promote(
        &store,
        &uri,
        &domain,
        "a1",
        article("A story", "https://example.com/a", "Paul Adams"),
    )
    .await;

    let people = store
        .objects()
        .list(&rssa_store::repo::ObjectFilter {
            kind: Some("person".to_string()),
            ..Default::default()
        })
        .await
        .expect("listing");
    let person = people.first().expect("one person");
    assert!(
        person
            .provenance
            .iter()
            .any(|p| p == "promoted:authored_by"),
        "a person lifted out of a byline must say so — otherwise nothing \
         distinguishes it from one an agent asserted: {:?}",
        person.provenance
    );
    assert_eq!(
        person.property_source.get("full_name").map(String::as_str),
        Some("promotion:authored_by")
    );
}

#[test]
fn the_default_catalog_declares_the_promotions_it_should() {
    let catalog = rssa_core::entity::default_catalog();
    catalog.validate().expect("the default catalog is valid");

    let promotions = catalog.promotions();
    let named: Vec<&str> = promotions.iter().map(|p| p.relation).collect();
    assert_eq!(named, vec!["authored_by", "published_by"]);

    let authored = promotions
        .iter()
        .find(|p| p.relation == "authored_by")
        .expect("declared");
    assert_eq!(authored.from_property, "author");
    assert_eq!(authored.to_kind, "person");
    assert_eq!(
        authored.to_property, "full_name",
        "the target property is read off the type's `identity`, not named \
         anywhere else — that is what makes promotion declarative"
    );

    // `mentions` must NOT promote: it comes out of the article's text, which is
    // a model call, and the engine may never wait on one.
    assert!(
        !named.contains(&"mentions"),
        "`mentions` is inference and belongs in a job, not on the crawl's budget"
    );
    // `place` identifies itself by name AND country, so it cannot be promoted
    // from a single string — a bare place name is not an identity, and there is
    // a Springfield in most countries.
    assert!(!named.contains(&"located_in"));
}
