//! Two things an entity-relationship model has that a bare typed graph does not.
//!
//! **A shared property** is declared once and used by several types.
//! `organization.name` and `place.name` were the same three lines written twice
//! and nothing said so — which is how one ends up bound to a column and the
//! other not, reading identically in a diff and behaving completely
//! differently, because only one of them is searchable.
//!
//! **Cardinality** is how the catalog says "an article has exactly one
//! publisher". Without it, five `published_by` edges from one article were
//! accepted; the only reason it never happened is that promotion writes one.
//!
//! Both are stored, so both can vanish on a restart — which is the failure this
//! codebase has a guard for and a scar from: a SCHEMAFULL table silently drops
//! a field with no `DEFINE`, and `Domain::weight` looked like a feature for
//! months while every write discarded it. So each is asserted through a real
//! round trip, not only in memory.

use rssa_core::entity::{default_catalog, Cardinality, Column, PropertyKind};
use rssa_core::model::{FetchableUrl, UriId};
use rssa_store::repo::Stored;
use rssa_store::Store;
use std::collections::BTreeMap;
use url::Url;

#[test]
fn the_default_catalog_shares_what_was_declared_twice() {
    let catalog = default_catalog();
    catalog.validate().expect("valid");

    let shared: Vec<&str> = catalog.shared().iter().map(|s| s.name.as_str()).collect();
    assert!(shared.contains(&"name"), "{shared:?}");
    assert!(shared.contains(&"homepage"), "{shared:?}");
}

#[test]
fn a_use_takes_its_kind_and_column_from_the_shared_declaration() {
    // THE point. `organization.name` and `place.name` declare nothing of their
    // own, so they cannot disagree about the column — which is the drift that
    // makes one searchable and the other not.
    let catalog = default_catalog();
    for type_name in ["organization", "place"] {
        let def = catalog.get_type(type_name).expect(type_name);
        let name = def.property("name").expect("declares name");
        assert!(name.shared, "{type_name}.name should be a shared use");
        assert_eq!(name.kind, PropertyKind::String, "{type_name}");
        assert_eq!(
            name.column,
            Some(Column::Title),
            "{type_name}.name must land in the same column as every other `name`"
        );
    }
}

#[test]
fn what_legitimately_differs_still_can() {
    // `kind` and `column` are shared because they must agree. `required` and
    // `many` are not, because they genuinely differ: an organization must have
    // a name, and `person.homepage` is optional while sharing the declaration.
    let catalog = default_catalog();
    let org = catalog.get_type("organization").expect("organization");
    assert!(org.property("name").expect("name").required);
    assert!(!org.property("homepage").expect("homepage").required);
}

#[test]
fn a_use_naming_no_shared_declaration_is_refused() {
    use rssa_core::entity::{PropertyDef, TypeDef};
    let catalog = rssa_core::entity::Catalog::with_shared(
        vec![TypeDef {
            name: "thing".into(),
            label: None,
            plural: None,
            description: None,
            identity: vec![],
            properties: vec![PropertyDef {
                order: 0,
                name: "nickname".into(),
                kind: PropertyKind::String,
                label: None,
                plural: None,
                description: None,
                regex: None,
                required: false,
                many: false,
                column: None,
                shared: true,
            }],
        }],
        vec![],
        Vec::new(),
    );
    let error = catalog
        .validate()
        .expect_err("nothing is called `nickname`");
    assert!(format!("{error}").contains("nickname"), "{error}");
}

#[test]
fn the_default_catalog_declares_cardinality_that_means_something() {
    let catalog = default_catalog();

    // An article has one publisher; a publisher has many articles.
    let published_by = catalog
        .relation_of("article", "published_by")
        .expect("declared");
    assert_eq!(published_by.cardinality, Cardinality::ManyToOne);
    assert!(!published_by.cardinality.many_out());
    assert!(published_by.cardinality.many_in());

    // An article has several authors and a writer has many articles.
    assert_eq!(
        catalog
            .relation_of("article", "authored_by")
            .expect("declared")
            .cardinality,
        Cardinality::ManyToMany
    );
    assert_eq!(
        catalog
            .relation_of("article", "mentions_person")
            .expect("declared")
            .cardinality,
        Cardinality::ManyToMany
    );
}

fn text(s: &str) -> rssa_core::entity::PropertyValue {
    rssa_core::entity::PropertyValue::Text(s.to_string())
}

async fn store_with_uri() -> (Store, UriId) {
    let store = Store::memory().await.expect("an in-memory store");
    let url = Url::parse("https://example.com/feed.xml").expect("a url");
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
    (store, uri.id)
}

#[tokio::test]
async fn both_survive_a_restart() {
    // The `Domain::weight` scar: a SCHEMAFULL table silently drops a field with
    // no `DEFINE`, so the feature exists in Rust, looks right in every test
    // that never touches the database, and is gone the moment it is written.
    let (store, _uri) = store_with_uri().await;
    let catalog = store.types();

    assert!(
        catalog.shared_property("name").is_some(),
        "shared properties must come back from the seeded catalog"
    );
    assert_eq!(
        catalog
            .get_type("place")
            .expect("place")
            .property("name")
            .expect("name")
            .column,
        Some(Column::Title),
        "a shared use must be resolved on read, not left bare"
    );
    assert_eq!(
        catalog
            .relation_of("article", "published_by")
            .expect("declared")
            .cardinality,
        Cardinality::ManyToOne,
        "cardinality must come back from the database, not the default"
    );
}

#[tokio::test]
async fn a_second_publisher_is_refused_rather_than_silently_replacing_the_first() {
    // What cardinality is FOR. Two sources disagreeing about who published a
    // story is a real thing that happens on syndicated wire copy, and quietly
    // overwriting the first hides it.
    let (store, uri) = store_with_uri().await;
    let catalog = store.types();

    let mut ids = Vec::new();
    for (kind, name, key) in [
        ("article", "A story", "a1"),
        ("organization", "The Herald", "o1"),
        ("organization", "The Gazette", "o2"),
    ] {
        let properties = if kind == "article" {
            BTreeMap::from([
                (
                    "title".to_string(),
                    rssa_core::entity::PropertyValue::Text(name.into()),
                ),
                (
                    "url".to_string(),
                    rssa_core::entity::PropertyValue::Text("https://example.com/a".into()),
                ),
            ])
        } else {
            BTreeMap::from([(
                "name".to_string(),
                rssa_core::entity::PropertyValue::Text(name.into()),
            )])
        };
        let typed = catalog.object(kind, properties).expect("valid");
        let about = Stored {
            uri: &uri,
            key,
            provenance: &[],
            property_source: &BTreeMap::new(),
            extra: &BTreeMap::new(),
        };
        ids.push(
            store
                .objects()
                .insert(&typed, &about)
                .await
                .expect("storing")
                .expect("new"),
        );
    }

    let edge = catalog
        .edge("published_by", "article", "organization", BTreeMap::new())
        .expect("permitted endpoints");

    assert!(store
        .links()
        .relate(&edge, &ids[0], &ids[1])
        .await
        .expect("the first publisher is fine"));

    let error = store
        .links()
        .relate(&edge, &ids[0], &ids[2])
        .await
        .expect_err("a second publisher must be refused");
    let message = format!("{error}");
    assert!(
        message.contains("many_to_one") && message.contains("published_by"),
        "the refusal must say which rule it broke: {message}"
    );
}

#[tokio::test]
async fn many_to_many_still_accepts_several() {
    // The other direction: an article really does have several authors, and a
    // cardinality asserted wrongly would reject true data.
    let (store, uri) = store_with_uri().await;
    let catalog = store.types();

    let mut ids = Vec::new();
    for (kind, key, properties) in [
        (
            "article",
            "a1",
            BTreeMap::from([
                (
                    "title".to_string(),
                    rssa_core::entity::PropertyValue::Text("A story".into()),
                ),
                (
                    "url".to_string(),
                    rssa_core::entity::PropertyValue::Text("https://example.com/a".into()),
                ),
            ]),
        ),
        (
            "person",
            "p1",
            BTreeMap::from([(
                "full_name".to_string(),
                rssa_core::entity::PropertyValue::Text("Josh Baker".into()),
            )]),
        ),
        (
            "person",
            "p2",
            BTreeMap::from([(
                "full_name".to_string(),
                rssa_core::entity::PropertyValue::Text("Sara Obeidat".into()),
            )]),
        ),
    ] {
        let typed = catalog.object(kind, properties).expect("valid");
        let about = Stored {
            uri: &uri,
            key,
            provenance: &[],
            property_source: &BTreeMap::new(),
            extra: &BTreeMap::new(),
        };
        ids.push(
            store
                .objects()
                .insert(&typed, &about)
                .await
                .expect("storing")
                .expect("new"),
        );
    }

    let edge = catalog
        .edge("authored_by", "article", "person", BTreeMap::new())
        .expect("permitted");
    assert!(store
        .links()
        .relate(&edge, &ids[0], &ids[1])
        .await
        .expect("first"));
    assert!(
        store
            .links()
            .relate(&edge, &ids[0], &ids[2])
            .await
            .expect("second"),
        "a story really does have two writers"
    );
}

#[tokio::test]
async fn a_same_named_relationship_on_another_type_does_not_count_against_cardinality() {
    // A name is unique per OWNER now, so `place.leads` and `person.leads` may
    // both reach an organization. `link.kind` is the bare name, and the
    // cardinality check used to count every incoming edge of that name — an
    // edge of the first relationship refused the second.
    use rssa_core::entity::{Cardinality, Catalog, RelationDef};
    let (store, uri) = store_with_uri().await;

    let leads = |from: &str, cardinality: Cardinality| RelationDef {
        order: 0,
        name: "leads".into(),
        label: None,
        plural: None,
        description: None,
        from: from.into(),
        object: "organization".into(),
        required: false,
        cardinality,
        from_property: None,
        properties: vec![],
    };
    let seed = store.types();
    let mut relations = seed.relations().to_vec();
    // One leader per organization; a place may "lead" as many as it likes.
    relations.push(leads("person", Cardinality::OneToMany));
    relations.push(leads("place", Cardinality::ManyToMany));
    let catalog = Catalog::with_shared(seed.types().to_vec(), relations, seed.shared().to_vec());
    catalog.validate().expect("a valid catalog");
    store.catalog().write(&catalog).await.expect("writing");
    store.reload_catalog().await.expect("reloading");
    let catalog = store.types();

    let mut ids = Vec::new();
    for (kind, properties, key) in [
        (
            "organization",
            BTreeMap::from([("name".to_string(), text("Acme"))]),
            "o",
        ),
        (
            "place",
            BTreeMap::from([
                ("name".to_string(), text("Springfield")),
                ("country".to_string(), text("US")),
            ]),
            "pl",
        ),
        (
            "person",
            BTreeMap::from([("full_name".to_string(), text("Jane Smith"))]),
            "pe",
        ),
    ] {
        let typed = catalog.object(kind, properties).expect("valid");
        ids.push(
            store
                .objects()
                .insert(
                    &typed,
                    &Stored {
                        uri: &uri,
                        key,
                        provenance: &[],
                        property_source: &BTreeMap::new(),
                        extra: &BTreeMap::new(),
                    },
                )
                .await
                .expect("storing")
                .expect("new"),
        );
    }
    let (org, place, person) = (&ids[0], &ids[1], &ids[2]);

    let from_place = catalog
        .edge("leads", "place", "organization", BTreeMap::new())
        .expect("permitted");
    assert!(store
        .links()
        .relate(&from_place, place, org)
        .await
        .expect("the place's edge is fine"));

    let from_person = catalog
        .edge("leads", "person", "organization", BTreeMap::new())
        .expect("permitted");
    assert!(
        store
            .links()
            .relate(&from_person, person, org)
            .await
            .expect("the person's edge must not be refused for the place's"),
        "`place.leads` and `person.leads` are two relationships; the \
         organization's one leader is a rule about the second alone"
    );
}
