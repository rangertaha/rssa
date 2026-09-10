//! Every column a type binds to must exist in the schema, and vice versa.
//!
//! # The defect this retires
//!
//! `domain` and `source` are `SCHEMAFULL` tables, and a SCHEMAFULL table
//! **silently discards** a field with no `DEFINE FIELD`. `Domain::weight` and
//! `Uri::weight` were added to the Rust model with no migration, so every
//! write dropped them and every read returned the default. Nothing failed:
//! not the build, not clippy, not the test suite. The feature simply did not
//! exist, and looked like it did.
//!
//! The entity catalog would reproduce that defect at scale, because a property
//! binds to a column *by name* and a name is exactly the thing nothing checks.
//! A type declaring `column = "titel"` would parse, store, and quietly never
//! fill.
//!
//! So the two ends are checked against each other here: the closed `Column`
//! enum in `rssa-core`, and the `DEFINE FIELD ... ON object` statements in
//! `migrations/`. Adding a column to one without the other fails the build.

use rssa_core::entity::{default_catalog, Column};

/// Bindable columns as the migration actually defines them.
///
/// Parsed from the file rather than restated here, because a second list of
/// column names in this test would be one more copy to drift.
fn columns_defined_in_migrations() -> Vec<String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .join("migrations");

    let mut found = Vec::new();
    let entries =
        std::fs::read_dir(&root).unwrap_or_else(|e| panic!("reading {}: {e}", root.display()));

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "surql") {
            continue;
        }
        let sql = std::fs::read_to_string(&path).expect("a readable migration");
        for line in sql.lines() {
            let line = line.trim();
            // `DEFINE FIELD IF NOT EXISTS <name> ON object TYPE ...`
            let Some(rest) = line.strip_prefix("DEFINE FIELD") else {
                continue;
            };
            let mut words = rest.split_whitespace();
            let mut name = words.next();
            // Step over `IF NOT EXISTS`.
            if name == Some("IF") {
                words.next();
                words.next();
                name = words.next();
            }
            let (Some(name), Some("ON"), Some("object")) = (name, words.next(), words.next())
            else {
                continue;
            };
            found.push(name.to_string());
        }
    }
    found
}

#[test]
fn every_bindable_column_is_defined_in_the_schema() {
    let defined = columns_defined_in_migrations();

    // Anti-vacuity. If the object migration has not been written yet, or the
    // parser stops matching the statements, this test would otherwise pass
    // against an empty list and go on passing forever.
    assert!(
        defined.iter().any(|c| c == "title"),
        "no `DEFINE FIELD ... ON object` statements were found in migrations/. \
         Either the object table does not exist yet, or this scanner no longer \
         matches how the statements are written — and either way it is passing \
         against nothing. Found: {defined:?}"
    );

    let missing: Vec<_> = Column::ALL
        .iter()
        .map(|c| c.as_str())
        .filter(|name| !defined.iter().any(|d| d == name))
        .collect();

    assert!(
        missing.is_empty(),
        "these columns can be bound by a type but have no DEFINE FIELD on \
         `object`: {missing:?}\n\n\
         A SCHEMAFULL table discards a field it was never told about, so a \
         property bound to one of these would be written, dropped, and read \
         back empty — with nothing failing anywhere. Add the DEFINE FIELD, or \
         remove the variant from `Column`."
    );
}

#[test]
fn every_column_the_default_catalog_binds_is_a_real_column() {
    let catalog = default_catalog();
    let mut bound = 0;

    for t in catalog.types() {
        for p in &t.properties {
            if let Some(column) = p.column {
                bound += 1;
                assert!(
                    Column::ALL.contains(&column),
                    "`{}.{}` binds to a column that is not in `Column::ALL`",
                    t.name,
                    p.name
                );
            }
        }
    }

    assert!(
        bound >= 8,
        "the default catalog binds only {bound} columns, which is too few to be \
         the shipped catalog — this test is checking something other than what \
         it claims to"
    );
}

#[test]
fn the_default_catalog_is_valid() {
    // The seed is the one catalog that has no author to correct it: it ships,
    // and the first sign of a broken one would be a property that never fills.
    default_catalog()
        .validate()
        .expect("the catalog rssa ships with must be valid");
}

#[test]
fn the_default_catalog_declares_what_a_news_crawler_needs() {
    let catalog = default_catalog();

    for kind in ["article", "person", "organization", "place"] {
        assert!(
            catalog.get_type(kind).is_some(),
            "the shipped catalog is missing `{kind}`"
        );
    }
    // Owner-qualified, because a name is only unique within its type. And
    // `mentions` is three relationships now — one per target kind — so that a
    // bare string can resolve to an object; a single one pointing at three
    // kinds never could.
    for (from, relation) in [
        ("article", "mentions_person"),
        ("article", "mentions_organization"),
        ("article", "mentions_place"),
        ("article", "authored_by"),
        ("person", "same_as"),
        ("organization", "same_as"),
        ("place", "same_as"),
    ] {
        assert!(
            catalog.relation_of(from, relation).is_some(),
            "the shipped catalog is missing the `{from}.{relation}` relationship"
        );
    }

    // Sameness must be assertable in both directions between the same kinds,
    // or resolution can only ever merge one way.
    let same_as = catalog
        .relation_of("person", "same_as")
        .expect("person.same_as");
    assert_eq!(
        same_as.from, same_as.object,
        "`same_as` must permit the same types at both ends"
    );
}

#[test]
fn a_url_property_refuses_something_that_is_not_a_url() {
    // The gate checked that a `url` value was TEXT, which every string is. A
    // relative path stored in a url property looks like a URL and 404s for
    // whoever finally fetches it, long after the crawl that could have said
    // what it was relative to has finished.
    use rssa_core::entity::{default_catalog, PropertyValue};
    use std::collections::BTreeMap;

    let catalog = default_catalog();
    let article = |url: &str| {
        catalog.object(
            "article",
            BTreeMap::from([
                ("title".to_string(), PropertyValue::Text("A story".into())),
                ("url".to_string(), PropertyValue::Text(url.into())),
            ]),
        )
    };

    assert!(article("https://example.com/story").is_ok());
    assert!(
        article("/story").is_err(),
        "a relative path is not a url, and storing it as one is the failure \
         `resolve_relative_urls` exists to prevent — caught here too, because \
         this is the last point anything can be"
    );
    assert!(article("not a url at all").is_err());
    assert!(article("").is_err());
}

#[test]
fn a_datetime_property_refuses_a_date_in_any_other_shape() {
    // Two dates that do not share a format do not compare equal, so a date in
    // any other shape silently breaks ordering and merging rather than
    // failing. RFC 3339 is what the datetime normalizer emits, so a value that
    // went through it already satisfies this; one that reached the property
    // another way is refused.
    use rssa_core::entity::{default_catalog, PropertyValue};
    use std::collections::BTreeMap;

    let catalog = default_catalog();
    let article = |at: &str| {
        catalog.object(
            "article",
            BTreeMap::from([
                ("title".to_string(), PropertyValue::Text("A story".into())),
                (
                    "url".to_string(),
                    PropertyValue::Text("https://example.com/s".into()),
                ),
                ("published_at".to_string(), PropertyValue::Text(at.into())),
            ]),
        )
    };

    assert!(article("2026-03-04T09:30:00Z").is_ok());
    assert!(
        article("Wed, 04 Mar 2026 09:30:00 +0000").is_err(),
        "RFC 2822 is a date a publisher emits and the normalizer's job to \
         convert — reaching the gate in that shape means it did not"
    );
    assert!(article("last Tuesday").is_err());
    assert!(article("2026-03-04").is_err());
}

#[test]
fn a_property_pattern_is_enforced_at_the_gate() {
    // `regex` on a property: the kind says a value is text, the pattern says
    // it is a postcode. Checked in `Catalog::object`, the sole constructor, so
    // a value that does not match cannot reach the database by any route —
    // not from a rule, not from a downloader, not from an agent POSTing.
    use rssa_core::entity::{Catalog, PropertyDef, PropertyKind, PropertyValue, TypeDef};
    use std::collections::BTreeMap;

    let catalog = Catalog::new(
        vec![TypeDef {
            name: "letter".into(),
            label: None,
            plural: None,
            description: None,
            identity: vec![],
            properties: vec![PropertyDef {
                order: 0,
                name: "postcode".into(),
                kind: PropertyKind::String,
                label: None,
                plural: None,
                description: None,
                regex: Some(r"^[A-Z]{1,2}\d[A-Z\d]? ?\d[A-Z]{2}$".into()),
                required: false,
                many: false,
                column: None,
                shared: false,
            }],
        }],
        vec![],
    );

    let letter = |postcode: &str| {
        catalog.object(
            "letter",
            BTreeMap::from([("postcode".to_string(), PropertyValue::Text(postcode.into()))]),
        )
    };

    assert!(letter("SW1A 1AA").is_ok());
    assert!(
        letter("not a postcode").is_err(),
        "a value that is the right KIND but the wrong SHAPE must be refused"
    );
    let err = letter("12345").expect_err("refused").to_string();
    assert!(
        err.contains("postcode") && err.contains("12345"),
        "the refusal names the property and the value: {err}"
    );
}

#[test]
fn a_pattern_that_does_not_compile_is_not_a_wall() {
    // A type carrying a bad regex would otherwise refuse every object of that
    // type — one typo in a declaration becoming a silent outage for a whole
    // kind. The write path is where an author can act on it; the gate treats
    // it as no pattern.
    use rssa_core::entity::{Catalog, PropertyDef, PropertyKind, PropertyValue, TypeDef};
    use std::collections::BTreeMap;

    let catalog = Catalog::new(
        vec![TypeDef {
            name: "t".into(),
            label: None,
            plural: None,
            description: None,
            identity: vec![],
            properties: vec![PropertyDef {
                order: 0,
                name: "p".into(),
                kind: PropertyKind::String,
                label: None,
                plural: None,
                description: None,
                regex: Some("(unclosed".into()),
                required: false,
                many: false,
                column: None,
                shared: false,
            }],
        }],
        vec![],
    );
    assert!(catalog
        .object(
            "t",
            BTreeMap::from([("p".to_string(), PropertyValue::Text("x".into()))])
        )
        .is_ok());
}
