//! The catalog survives a trip through the database.
//!
//! Seeding writes types, relationships and properties across three tables and
//! reads them back reassembled. Plenty can be lost in that: a relationship's
//! endpoints are record links that have to resolve back to names, a column
//! binding is a string that has to parse back into a `Column`, and property
//! **order** is carried by a separate integer that nothing checks at compile
//! time.
//!
//! Order is the one worth naming. It decides what the rules pane lists, what an
//! object renders as, and what an identity key composes from — and a catalog
//! that came back alphabetised instead of declared would look entirely fine.

use rssa_core::entity::{default_catalog, Column};
use rssa_store::Store;

/// A store with the catalog already seeded, which `Store::connect` does.
async fn seeded() -> Store {
    Store::memory().await.expect("an in-memory store")
}

#[test]
fn the_shipped_catalog_is_valid_before_it_is_ever_written() {
    default_catalog()
        .validate()
        .expect("the catalog rssa ships with must be valid");
}

#[tokio::test]
async fn seeding_writes_the_shipped_catalog() {
    let store = seeded().await;
    let loaded = store.catalog().load().await.expect("loading the catalog");

    assert_eq!(
        loaded.types().len(),
        default_catalog().types().len(),
        "every shipped type must come back"
    );
    for expected in default_catalog().types() {
        assert!(
            loaded.get_type(&expected.name).is_some(),
            "`{}` did not survive the round trip",
            expected.name
        );
    }
}

#[tokio::test]
async fn property_order_survives_the_round_trip() {
    let store = seeded().await;
    let loaded = store.catalog().load().await.expect("loading");

    for expected in default_catalog().types() {
        let got = loaded
            .get_type(&expected.name)
            .unwrap_or_else(|| panic!("`{}` is missing", expected.name));

        let want: Vec<&str> = expected
            .properties
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let have: Vec<&str> = got.properties.iter().map(|p| p.name.as_str()).collect();

        assert_eq!(
            have, want,
            "`{}` came back with its properties in a different order. That order \
             decides what the rules pane lists, what an object renders as, and \
             what `identity` composes from — and a catalog sorted by name \
             instead of by declaration looks entirely correct.",
            expected.name
        );
    }
}

#[tokio::test]
async fn column_bindings_survive_as_columns_not_strings() {
    let store = seeded().await;
    let loaded = store.catalog().load().await.expect("loading");

    let article = loaded.get_type("article").expect("article");
    let title = article.property("title").expect("article.title");
    assert_eq!(
        title.column,
        Some(Column::Title),
        "a binding that came back as `None` would mean the property silently \
         stopped being indexed and searchable"
    );

    // The whole point of the binding design: a type that did not exist when the
    // index was written is searchable through it anyway.
    let person = loaded.get_type("person").expect("person");
    let name = person.property("full_name").expect("person.full_name");
    assert_eq!(name.column, Some(Column::Title));
}

#[tokio::test]
async fn relationship_endpoints_come_back_as_type_names() {
    let store = seeded().await;
    let loaded = store.catalog().load().await.expect("loading");

    let mentions = loaded
        .relation_of("article", "mentions_person")
        .expect("mentions_person");
    assert_eq!(mentions.from, "article");
    assert!(
        mentions.object == "person",
        "endpoints are stored as record links and must resolve back to names; \
         an empty list here would mean every edge is refused"
    );

    // Sameness has to be assertable both ways or resolution can only merge in
    // one direction.
    let same_as = loaded
        .relation_of("person", "same_as")
        .expect("person.same_as");
    assert_eq!(same_as.from, same_as.object, "same_as is per kind");
}

#[tokio::test]
async fn a_loaded_catalog_still_validates() {
    let store = seeded().await;
    let loaded = store.catalog().load().await.expect("loading");
    loaded
        .validate()
        .expect("what came out of the database must be as valid as what went in");
}

#[tokio::test]
async fn seeding_twice_does_not_duplicate_anything() {
    let store = seeded().await;
    // The store seeds on connect; a second call must be a no-op, because it is
    // a first-run action rather than something that fights an operator who has
    // since edited a type.
    let wrote = store.catalog().seed_default().await.expect("seeding again");
    assert!(!wrote, "a non-empty catalog must not be re-seeded");

    let loaded = store.catalog().load().await.expect("loading");
    assert_eq!(loaded.types().len(), default_catalog().types().len());

    let article = loaded.get_type("article").expect("article");
    assert_eq!(
        article.properties.len(),
        default_catalog()
            .get_type("article")
            .expect("article")
            .properties
            .len(),
        "properties are deleted and rewritten, so a second seed that ran would \
         double them"
    );
}

#[tokio::test]
async fn a_relationships_declaration_survives_the_round_trip() {
    // `RelType` gained `order`, `plural`, `description`, `required`, and went
    // from two lists of endpoints to one `from` and one `object`. Every one of
    // those is a column with no `DEFINE FIELD` until it has one, and a
    // SCHEMAFULL table drops an undefined field in silence — so "the write
    // succeeded" says nothing about whether the value is there.
    let store = Store::memory().await.expect("a store");
    let loaded = store.types();

    let works_for = loaded
        .relation_of("person", "works_for")
        .expect("person.works_for");
    assert_eq!(works_for.from, "person");
    assert_eq!(works_for.object, "organization");
    assert_eq!(
        works_for.cardinality,
        rssa_core::entity::Cardinality::ManyToOne
    );
    assert_eq!(works_for.label.as_deref(), Some("works for"));
    assert_eq!(
        works_for
            .properties
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["title"],
        "a relationship's own properties are filed under the owner-qualified id"
    );

    // Order is per owning type, in declaration order.
    let article_rels: Vec<(i32, &str)> = loaded
        .relations()
        .iter()
        .filter(|r| r.from == "article")
        .map(|r| (r.order, r.name.as_str()))
        .collect();
    let mut sorted = article_rels.clone();
    sorted.sort();
    assert_eq!(
        article_rels, sorted,
        "relationships come back in declared order"
    );
    assert_eq!(article_rels[0].1, "mentions_person");

    // Same name, two owners, two rows — which the old name-unique index
    // could not hold at all.
    assert!(loaded.relation_of("person", "same_as").is_some());
    assert!(loaded.relation_of("organization", "same_as").is_some());
    assert!(loaded.relation_of("place", "same_as").is_some());
    assert!(
        loaded.relation_of("article", "same_as").is_none(),
        "an article is not the same as anything"
    );
}
