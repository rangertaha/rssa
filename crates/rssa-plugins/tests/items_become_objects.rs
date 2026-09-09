//! An item's keys are a type's property and relationship names.
//!
//! # What the item buys
//!
//! Extraction produces a bag of key/value pairs read off a page, and its keys
//! are already the names the type declares — a rule's `field = "title"` IS the
//! article's `title` property. So turning an item into an object is a lookup,
//! and nothing in the pipeline has to know that an article's prose is called
//! `content`.
//!
//! The values arrive NORMALIZED. That happens at extraction, where the rule is:
//! the rule knows the selector it used, can name a normalizer itself, and still
//! has the document — which is the only moment anything knows what a relative
//! URL is relative to. These tests therefore pass clean values in, and assert
//! only about sorting them.

use rssa_core::entity::{default_catalog, PropertyValue};
use rssa_core::model::{DomainId, UriId};
use rssa_plugins::item::{transform, Item, Origin};

/// Where the item was found — what an object needs and an item does not carry.
fn origin() -> (UriId, DomainId) {
    (UriId::new("u"), DomainId::new("d"))
}

fn article() -> Item {
    Item::new("article")
        .with("title", "Fed holds rates steady")
        .with("url", "https://example.com/story")
}

#[test]
fn a_key_naming_a_property_becomes_one() {
    let out = {
        let (uri, domain) = origin();
        transform(
            &article(),
            &default_catalog(),
            Origin {
                uri: &uri,
                domain: &domain,
            },
        )
    };
    assert_eq!(
        out.object.properties.get("title"),
        Some(&PropertyValue::Text("Fed holds rates steady".into()))
    );
    assert!(out.links.is_empty());
    assert!(out.unknown.is_empty());
}

#[test]
fn a_many_property_keeps_every_value_and_a_single_one_takes_the_first() {
    let item = article()
        .with("categories", serde_json::json!(["Politics", "UK"]))
        // A page emitting two titles has not made the article have two titles.
        .with("title", serde_json::json!(["First", "Second"]));

    let out = {
        let (uri, domain) = origin();
        transform(
            &item,
            &default_catalog(),
            Origin {
                uri: &uri,
                domain: &domain,
            },
        )
    };
    assert_eq!(
        out.object.properties.get("categories"),
        Some(&PropertyValue::List(vec![
            PropertyValue::Text("Politics".into()),
            PropertyValue::Text("UK".into()),
        ])),
        "`categories` declares `many`"
    );
    assert_eq!(
        out.object.properties.get("title"),
        Some(&PropertyValue::Text("First".into())),
        "`title` does not"
    );
}

#[test]
fn a_key_naming_a_relationship_is_held_for_linking() {
    // Not made into a property — there is no `authored_by` property on
    // `article`, and storing the byline as one would be an object the catalog
    // refuses. It is held aside to be resolved and linked once the object it
    // hangs off exists.
    let item = article().with("authored_by", "Jane Smith");
    let out = {
        let (uri, domain) = origin();
        transform(
            &item,
            &default_catalog(),
            Origin {
                uri: &uri,
                domain: &domain,
            },
        )
    };

    assert!(
        !out.object.properties.contains_key("authored_by"),
        "a relationship is not a property"
    );
    assert_eq!(out.links.len(), 1);
    assert_eq!(out.links[0].relation, "authored_by");
    assert_eq!(out.links[0].value, "Jane Smith");
    assert!(out.unknown.is_empty());
}

#[test]
fn a_key_the_type_declares_nothing_for_is_reported() {
    // THE failure this makes visible. A rule pointing at a property that was
    // renamed, or never declared, used to run, match, produce a value, and send
    // it nowhere — with nothing anywhere saying so. Whoever is authoring rules
    // is exactly the person who needs to know.
    let item = article().with("headline", "Fed holds rates steady");
    let out = {
        let (uri, domain) = origin();
        transform(
            &item,
            &default_catalog(),
            Origin {
                uri: &uri,
                domain: &domain,
            },
        )
    };

    assert_eq!(out.unknown, vec!["headline"]);
    assert!(
        out.object.properties.contains_key("title"),
        "and the rest of a page that extracted correctly is not thrown away \
         over one bad key"
    );
}

#[test]
fn an_item_of_an_undeclared_type_reports_everything() {
    let item = Item::new("no-such-type").with("title", "x");
    let out = {
        let (uri, domain) = origin();
        transform(
            &item,
            &default_catalog(),
            Origin {
                uri: &uri,
                domain: &domain,
            },
        )
    };
    assert_eq!(out.unknown, vec!["title"]);
    assert!(
        out.object.properties.is_empty(),
        "the alternative is an object of a type that does not exist"
    );
}

#[test]
fn an_empty_value_does_not_set_a_property() {
    // A property set to nothing is a property that should not be set: an
    // empty title that EXISTS is a title, and `require_title` would keep the
    // item.
    let item = article().with("summary", "   ");
    let out = {
        let (uri, domain) = origin();
        transform(
            &item,
            &default_catalog(),
            Origin {
                uri: &uri,
                domain: &domain,
            },
        )
    };
    assert!(!out.object.properties.contains_key("summary"));
    assert!(
        out.unknown.is_empty(),
        "the key was right; the page just had nothing under it"
    );
}

#[test]
fn the_object_carries_its_kind_and_where_it_came_from() {
    // An item knows what it extracted; it does not know which URI produced it
    // or which site that URI is on. Those come from the crawl, and an object
    // needs all three.
    let (uri, domain) = origin();
    let out = transform(
        &article(),
        &default_catalog(),
        Origin {
            uri: &uri,
            domain: &domain,
        },
    );

    assert_eq!(out.object.kind, "article");
    assert_eq!(out.object.uri, uri);
    assert_eq!(out.object.domain, domain);
    assert!(
        out.object.key.is_empty(),
        "identity is `fingerprint`'s to compute, later in the pipeline"
    );
}
