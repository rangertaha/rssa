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

/// A property with a pattern, on a type with nothing else.
fn patterned(kind: &str, property: &str, many: bool, regex: &str) -> rssa_core::entity::TypeDef {
    use rssa_core::entity::{PropertyDef, PropertyKind, TypeDef};
    TypeDef {
        name: kind.into(),
        label: None,
        plural: None,
        description: None,
        identity: vec![],
        properties: vec![PropertyDef {
            order: 0,
            name: property.into(),
            kind: PropertyKind::String,
            label: None,
            plural: None,
            description: None,
            regex: Some(regex.into()),
            required: false,
            many,
            column: None,
            shared: false,
        }],
    }
}

#[test]
fn a_pattern_applies_to_every_element_of_a_list() {
    // A `many` property was a way past the pattern: a list of one bad value
    // stored what the same value on a scalar property is refused.
    use rssa_core::entity::{Catalog, PropertyValue};
    use std::collections::BTreeMap;

    let catalog = Catalog::new(vec![patterned("t", "tags", true, r"^[a-z]+$")], vec![]);
    let tags = |values: &[&str]| {
        catalog.object(
            "t",
            BTreeMap::from([(
                "tags".to_string(),
                PropertyValue::List(
                    values
                        .iter()
                        .map(|v| PropertyValue::Text((*v).into()))
                        .collect(),
                ),
            )]),
        )
    };
    assert!(tags(&["politics", "sport"]).is_ok());
    assert!(
        tags(&["politics", "NOT VALID!"]).is_err(),
        "one bad element is enough to refuse the list"
    );
}

#[test]
fn a_pattern_that_does_not_compile_is_refused_when_the_catalog_is_validated() {
    // The gate treats a pattern that does not compile as no pattern, so
    // without this a typo in a declaration was persisted silently and the
    // property was unconstrained for ever, with nobody told. Every write of a
    // catalog validates first; this is where the author hears about it.
    use rssa_core::entity::Catalog;
    let catalog = Catalog::new(vec![patterned("t", "p", false, "(unclosed")], vec![]);
    let error = catalog
        .validate()
        .expect_err("a pattern that does not compile must be refused");
    let message = error.to_string();
    assert!(
        message.contains("t.p") && message.contains("does not compile"),
        "the refusal must name the property and say why: {message}"
    );
}

/// The seeded catalog with one relationship replaced, for the relationship
/// checks below.
fn with_relation(relation: rssa_core::entity::RelationDef) -> rssa_core::entity::Catalog {
    use rssa_core::entity::{default_catalog, Catalog};
    let seed = default_catalog();
    let mut relations: Vec<_> = seed
        .relations()
        .iter()
        .filter(|r| !(r.from == relation.from && r.name == relation.name))
        .cloned()
        .collect();
    relations.push(relation);
    Catalog::with_shared(seed.types().to_vec(), relations, seed.shared().to_vec())
}

fn authored_by(required: bool, from_property: Option<&str>) -> rssa_core::entity::RelationDef {
    use rssa_core::entity::{Cardinality, RelationDef};
    RelationDef {
        order: 0,
        name: "authored_by".into(),
        label: None,
        plural: None,
        description: None,
        from: "article".into(),
        object: "person".into(),
        required,
        cardinality: Cardinality::ManyToMany,
        from_property: from_property.map(str::to_string),
        properties: vec![],
    }
}

#[test]
fn a_required_relationship_is_enforced_through_its_source_property() {
    // `required` on a relationship used to be stored, exported, imported and
    // read by nothing. The edge is written after the object exists, so the
    // gate is the only place it can be enforced — through the property the
    // edge is built from.
    use rssa_core::entity::PropertyValue;
    use std::collections::BTreeMap;

    let catalog = with_relation(authored_by(true, Some("author")));
    catalog
        .validate()
        .expect("a required relationship with a source is fine");

    let article = |author: Option<&str>| {
        let mut properties = BTreeMap::from([
            ("title".to_string(), PropertyValue::Text("A story".into())),
            (
                "url".to_string(),
                PropertyValue::Text("https://example.com/a".into()),
            ),
        ]);
        if let Some(author) = author {
            properties.insert("author".to_string(), PropertyValue::Text(author.into()));
        }
        catalog.object("article", properties)
    };

    assert!(article(Some("Jane Smith")).is_ok());
    let missing = article(None).expect_err("no author, so no authored_by");
    assert!(
        missing.to_string().contains("authored_by") && missing.to_string().contains("author"),
        "the refusal names the relationship and the property it needs: {missing}"
    );
    assert!(article(Some("   ")).is_err(), "a blank byline is no byline");
}

#[test]
fn a_required_relationship_with_no_source_property_is_refused() {
    // A promise nothing could keep: with no source property there is no
    // moment at which the gate can see whether an edge will exist.
    let catalog = with_relation(authored_by(true, None));
    let error = catalog
        .validate()
        .expect_err("required without from_property is unenforceable");
    assert!(
        error.to_string().contains("from_property"),
        "the refusal says what is missing: {error}"
    );
}

#[test]
fn a_relationship_declaring_a_property_twice_is_refused() {
    // Validation passed and the store's unique index refused it — after the
    // relationship's old properties had already been deleted.
    use rssa_core::entity::{PropertyDef, PropertyKind};
    let confidence = || PropertyDef {
        order: 0,
        name: "confidence".into(),
        kind: PropertyKind::Float,
        label: None,
        plural: None,
        description: None,
        regex: None,
        required: false,
        many: false,
        column: None,
        shared: false,
    };
    let mut relation = authored_by(false, Some("author"));
    relation.properties = vec![confidence(), confidence()];
    let error = with_relation(relation)
        .validate()
        .expect_err("a duplicate property on a relationship must be refused");
    assert!(
        error.to_string().contains("article.authored_by") && error.to_string().contains("twice"),
        "{error}"
    );
}

#[test]
fn a_required_relationship_property_is_enforced_at_the_edge() {
    // The object gate enforced `required` and the edge gate did not — two
    // hand-copied loops, the second lagging the first. A relationship
    // property declared required was written, exported and imported, and
    // refused by nothing.
    use rssa_core::entity::{PropertyDef, PropertyKind, PropertyValue};
    use std::collections::BTreeMap;

    let mut relation = authored_by(false, Some("author"));
    relation.properties = vec![PropertyDef {
        order: 0,
        name: "confidence".into(),
        kind: PropertyKind::Float,
        label: None,
        plural: None,
        description: None,
        regex: None,
        required: true,
        many: false,
        column: None,
        shared: false,
    }];
    let catalog = with_relation(relation);
    catalog.validate().expect("valid");

    let without = catalog.edge("authored_by", "article", "person", BTreeMap::new());
    let error = without.expect_err("a required edge property must be present");
    assert!(
        error.to_string().contains("confidence"),
        "the refusal names the property: {error}"
    );
    assert!(catalog
        .edge(
            "authored_by",
            "article",
            "person",
            BTreeMap::from([("confidence".to_string(), PropertyValue::Float(0.9))])
        )
        .is_ok());
}
