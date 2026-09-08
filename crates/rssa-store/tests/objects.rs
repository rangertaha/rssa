//! Objects: the spine/bag split, and the gate in front of it.
//!
//! Two things here are easy to get wrong in a way that looks fine.
//!
//! **The split.** Properties are one map in Rust and two columns in the
//! database, chosen by the type's bindings. A property written to the wrong
//! side, or lost between them, produces an object that reads back *almost*
//! right — and the missing one is only noticed when something that should have
//! matched a search does not.
//!
//! **The gate.** `Objects::insert` takes a `TypedObject`, which only
//! `Catalog::object` can build. If that gate ever stops refusing an undeclared
//! property, nothing else in the system will.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{DomainId, FetchableUrl, UriId};
use rssa_store::repo::{ObjectFilter, Stored};
use rssa_store::Store;
use std::collections::BTreeMap;
use url::Url;

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

/// A store with a URI to hang objects off.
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

fn article(title: &str, url: &str) -> BTreeMap<String, PropertyValue> {
    BTreeMap::from([
        ("title".to_string(), text(title)),
        ("url".to_string(), text(url)),
    ])
}

#[tokio::test]
async fn an_object_survives_a_round_trip_through_both_halves() {
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();

    let mut properties = article("Fed holds rates", "https://example.com/1");
    properties.insert("author".into(), text("J. Smith")); // bound -> spine
    properties.insert("guid".into(), text("tag:example,2026:1")); // unbound -> bag
    properties.insert(
        "categories".into(),
        PropertyValue::List(vec![text("business"), text("rates")]),
    );

    let typed = catalog
        .object("article", properties)
        .expect("a valid article");
    let id = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "key-1",
                provenance: &["feed".into()],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("a new key must store");

    let got = store
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("the object");

    assert_eq!(got.kind, "article");
    assert_eq!(got.key, "key-1");
    assert_eq!(got.title(), "Fed holds rates");
    assert_eq!(
        got.text("author"),
        Some("J. Smith"),
        "a BOUND property must come back from the indexed spine"
    );
    assert_eq!(
        got.text("guid"),
        Some("tag:example,2026:1"),
        "an UNBOUND property must come back from the flexible bag — the split is \
         a storage detail and a caller asks the same way either way"
    );
    assert_eq!(
        got.properties.get("categories"),
        Some(&PropertyValue::List(vec![text("business"), text("rates")])),
        "a list property must survive as a list, not as its debug form"
    );
    assert_eq!(got.provenance, vec!["feed".to_string()]);
}

#[tokio::test]
async fn a_property_the_type_never_declared_cannot_be_built() {
    let (store, ..) = store_with_uri().await;
    let mut properties = article("A story", "https://example.com/1");
    properties.insert("sentiment".into(), text("positive"));

    let err = store
        .types()
        .object("article", properties)
        .expect_err("an undeclared property must be refused");

    let message = err.to_string();
    assert!(
        message.contains("sentiment"),
        "the error must name the offending property, got: {message}"
    );
    assert!(
        message.contains("title"),
        "and list what IS declared, so the author can see what they meant: {message}"
    );
}

#[tokio::test]
async fn a_missing_required_property_cannot_be_built() {
    let (store, ..) = store_with_uri().await;
    // `url` is required on an article, and absent here.
    let properties = BTreeMap::from([("title".to_string(), text("A story"))]);

    let err = store
        .types()
        .object("article", properties)
        .expect_err("a missing required property must be refused");
    assert!(err.to_string().contains("url"), "got: {err}");
}

#[tokio::test]
async fn an_unknown_kind_cannot_be_built() {
    let (store, ..) = store_with_uri().await;
    let err = store
        .types()
        .object("sandwich", article("A story", "https://example.com/1"))
        .expect_err("an undeclared type must be refused");
    assert!(err.to_string().contains("sandwich"), "got: {err}");
}

#[tokio::test]
async fn a_duplicate_key_is_a_duplicate_not_an_error() {
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();
    let typed = catalog
        .object("article", article("A story", "https://example.com/1"))
        .expect("valid");

    let first = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "same-key",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing");
    let second = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "same-key",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing a duplicate must not be an error");

    assert!(first.is_some());
    assert!(
        second.is_none(),
        "two downloaders seeing one story, or a re-crawl of an unchanged page, \
         is the EXPECTED case — it reports as a duplicate, not a fault"
    );
    assert_eq!(store.objects().count().await.expect("counting"), 1);
}

#[tokio::test]
async fn existing_keys_answers_a_whole_batch_at_once() {
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();

    for n in 0..3 {
        let typed = catalog
            .object(
                "article",
                article(&format!("Story {n}"), &format!("https://example.com/{n}")),
            )
            .expect("valid");
        store
            .objects()
            .insert(
                &typed,
                &Stored {
                    uri: &uri,
                    domain: &domain,
                    key: &format!("key-{n}"),
                    provenance: &[],
                    property_source: &BTreeMap::new(),
                    extra: &BTreeMap::new(),
                },
            )
            .await
            .expect("storing");
    }

    let mut seen = store
        .objects()
        .existing_keys(&["key-0".into(), "key-2".into(), "key-99".into()])
        .await
        .expect("checking");
    seen.sort();

    assert_eq!(
        seen,
        vec!["key-0".to_string(), "key-2".to_string()],
        "dedupe asks this once per batch rather than once per object; a 200-item \
         feed must cost one query, not two hundred"
    );
}

#[tokio::test]
async fn property_provenance_is_stored() {
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();
    let typed = catalog
        .object("article", article("A story", "https://example.com/1"))
        .expect("valid");

    let sources = BTreeMap::from([("title".to_string(), "bbc-rules/h1".to_string())]);
    let id = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "key-1",
                provenance: &[],
                property_source: &sources,
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("stored");

    let got = store
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("it");
    assert_eq!(
        got.property_source.get("title").map(String::as_str),
        Some("bbc-rules/h1"),
        "which rule wrote a property cannot be recovered later — it is written \
         now or it is lost, and it is what makes a flagged extraction actionable"
    );
}

#[tokio::test]
async fn a_new_type_is_storable_and_searchable_without_a_migration() {
    // The whole argument for one object table with column bindings: `person`
    // was declared in the catalog, binds `full_name` to the same `title` column
    // an article uses, and needs no schema change to be stored or indexed.
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();

    let typed = catalog
        .object(
            "person",
            BTreeMap::from([
                ("full_name".to_string(), text("Jane Smith")),
                ("role".to_string(), text("correspondent")),
            ]),
        )
        .expect("a valid person");

    let id = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "person-1",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("stored");

    let got = store
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("it");
    assert_eq!(got.kind, "person");
    assert_eq!(
        got.title(),
        "Jane Smith",
        "`full_name` binds to the `title` column, so a type that did not exist \
         when the index was written is searchable through it anyway"
    );
    assert_eq!(got.text("role"), Some("correspondent"));
}

#[tokio::test]
async fn listing_is_scoped_to_a_kind() {
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();

    let a = catalog
        .object("article", article("A story", "https://example.com/1"))
        .expect("valid");
    store
        .objects()
        .insert(
            &a,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "a",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing");

    let p = catalog
        .object(
            "person",
            BTreeMap::from([("full_name".to_string(), text("Jane Smith"))]),
        )
        .expect("valid");
    store
        .objects()
        .insert(
            &p,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "p",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing");

    assert_eq!(
        store
            .objects()
            .list(&ObjectFilter::default().kind("article"))
            .await
            .expect("listing")
            .len(),
        1
    );
    assert_eq!(
        store
            .objects()
            .list(&ObjectFilter::default().kind("person"))
            .await
            .expect("listing")
            .len(),
        1
    );
    assert_eq!(store.objects().count().await.expect("counting"), 2);
}

#[tokio::test]
async fn a_bound_property_reaches_the_indexed_column() {
    // The round-trip test cannot prove this. `merge` reads the flexible bag
    // last, so an implementation that ignored bindings entirely and wrote
    // everything to the bag would still hand back a correct property map — and
    // would silently have no searchable content at all.
    //
    // Search is the only thing that can tell the two apart: the full-text index
    // is on the SPINE, so a bag-only object is invisible to it.
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();

    let typed = catalog
        .object(
            "article",
            article("Fed holds rates steady", "https://example.com/1"),
        )
        .expect("valid");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "key-1",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing");

    let hits = store
        .objects()
        .search("rates", Some("article"), &[], 10)
        .await
        .expect("searching");

    assert_eq!(
        hits.len(),
        1,
        "a title bound to the `title` column must be findable through the \
         full-text index. Nothing here means the binding was ignored and every \
         property went to the flexible bag, which round-trips correctly and is \
         entirely unsearchable."
    );
    assert_eq!(hits[0].object.title(), "Fed holds rates steady");
}

#[tokio::test]
async fn an_unbound_property_is_not_searchable_and_that_is_the_point() {
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();

    let mut properties = article("A story", "https://example.com/1");
    properties.insert("guid".into(), text("distinctivetoken"));
    let typed = catalog.object("article", properties).expect("valid");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "key-1",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing");

    assert!(
        store
            .objects()
            .search("distinctivetoken", None, &[], 10)
            .await
            .expect("searching")
            .is_empty(),
        "`guid` is deliberately unbound: it is compared, never searched. If this \
         ever finds something, a property landed in the spine that was not meant \
         to, and it is displacing one that was."
    );
}

#[tokio::test]
async fn plugin_scratch_survives_the_write() {
    // `extra` was written as a literal `{}` for a while. Everything else was
    // right: the merge lane filled it, the model declared it, the migration
    // defined the column, and the read decoded it — and the write overwrote it
    // with nothing, so every media enclosure a podcast feed carried was
    // silently discarded.
    //
    // Nothing failed and nothing could have: the field round-trips as an empty
    // map, which is indistinguishable from a feed that carried no enclosures.
    // Found by looking at a real podcast feed after a real crawl, not by
    // reading the code.
    let (store, uri, domain) = store_with_uri().await;
    let catalog = store.types();
    let typed = catalog
        .object("article", article("Episode 42", "https://example.fm/42"))
        .expect("valid");

    let extra = BTreeMap::from([(
        "media".to_string(),
        serde_json::json!([{ "url": "https://example.fm/42.mp3", "length": 18_446_744_073u64 }]),
    )]);

    let id = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &uri,
                domain: &domain,
                key: "key-1",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &extra,
            },
        )
        .await
        .expect("storing")
        .expect("stored");

    let got = store
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("it");

    assert_eq!(
        got.extra, extra,
        "an enclosure is the entire payload of a podcast item; losing it leaves \
         an object that says a media file exists and cannot say where"
    );
    assert!(
        !got.properties.contains_key("media"),
        "and it must NOT arrive in `properties`, which is the declared and \
         validated surface — merging the two would mean either validating \
         scratch or not validating properties"
    );
}
