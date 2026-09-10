//! The classifier maps the values an item carries to objects by learning
//! from reviews, and nothing in it knows what any kind is.
//!
//! The catalog here is deliberately NOT the default one: a `story` with a
//! `byline` and a `desk`, a `writer` and an `outlet`. If any code path had
//! "author means person" in it, this catalog would not exercise it.

use rssa_core::classify::Decision;
use rssa_core::config::ClassifierConfig;
use rssa_core::entity::{
    Cardinality, Catalog, Column, PropertyDef, PropertyKind, PropertyValue, RelationDef, TypeDef,
};
use rssa_core::model::{
    DomainId, FetchableUrl, MappingDecision, MappingFilter, ObjectId, Review, UriId,
};
use rssa_store::repo::{Scope, Stored};
use rssa_store::Store;
use std::collections::BTreeMap;
use url::Url;

fn prop(name: &str, kind: PropertyKind, column: Option<Column>, many: bool) -> PropertyDef {
    PropertyDef {
        order: 0,
        name: name.into(),
        kind,
        label: None,
        plural: None,
        description: None,
        regex: None,
        required: false,
        many,
        column,
        shared: false,
    }
}

fn relation(from: &str, name: &str, to: &str) -> RelationDef {
    RelationDef {
        order: 0,
        name: name.into(),
        label: None,
        plural: None,
        description: None,
        from: from.into(),
        object: to.into(),
        required: false,
        cardinality: Cardinality::ManyToMany,
        from_property: None,
        properties: vec![],
    }
}

fn catalog() -> Catalog {
    Catalog::new(
        vec![
            TypeDef {
                name: "story".into(),
                label: None,
                plural: None,
                description: None,
                identity: vec![],
                properties: vec![
                    prop("headline", PropertyKind::String, Some(Column::Title), false),
                    prop("byline", PropertyKind::String, None, false),
                    prop("desk", PropertyKind::String, None, true),
                ],
            },
            TypeDef {
                name: "writer".into(),
                label: None,
                plural: None,
                description: None,
                identity: vec!["full_name".into()],
                properties: vec![prop(
                    "full_name",
                    PropertyKind::String,
                    Some(Column::Title),
                    false,
                )],
            },
            // No text at all: an object of this kind has nothing to embed.
            TypeDef {
                name: "marker".into(),
                label: None,
                plural: None,
                description: None,
                identity: vec![],
                properties: vec![prop("n", PropertyKind::Int, None, false)],
            },
            TypeDef {
                name: "outlet".into(),
                label: None,
                plural: None,
                description: None,
                identity: vec!["name".into()],
                properties: vec![prop(
                    "name",
                    PropertyKind::String,
                    Some(Column::Title),
                    false,
                )],
            },
        ],
        vec![
            relation("story", "written_by", "writer"),
            relation("story", "syndicated_from", "outlet"),
        ],
    )
}

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

async fn store() -> Store {
    let store = Store::memory()
        .await
        .expect("an in-memory store")
        .with_classifier(ClassifierConfig {
            min_samples: 6,
            ..Default::default()
        });
    store
        .write_catalog(&catalog())
        .await
        .expect("a catalog with no articles in it");
    store
}

async fn uri(store: &Store, url: &str) -> (UriId, DomainId) {
    let url = Url::parse(url).expect("a url");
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
    (uri.id, uri.domain)
}

/// Store a story and classify its values, exactly as the exporter does.
async fn story(
    store: &Store,
    at: &(UriId, DomainId),
    key: &str,
    headline: &str,
    byline: &str,
    desks: &[&str],
) -> (ObjectId, rssa_store::repo::Classified) {
    let catalog = store.types();
    let mut properties = BTreeMap::from([
        ("headline".to_string(), text(headline)),
        ("byline".to_string(), text(byline)),
    ]);
    if !desks.is_empty() {
        properties.insert(
            "desk".into(),
            PropertyValue::List(desks.iter().map(|d| text(d)).collect()),
        );
    }
    let typed = catalog
        .object("story", properties.clone())
        .expect("a valid story");
    let id = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &at.0,
                key,
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("a new story");
    let scope = Scope {
        uri: &at.0,
        domain: &at.1,
        tags: &[],
        rules: &[],
    };
    let report = store
        .mappings()
        .classify(&id, "story", &properties, &scope)
        .await;
    (id, report)
}

async fn links_of(store: &Store, id: &ObjectId) -> Vec<(String, ObjectId)> {
    store
        .links()
        .out_of(id)
        .await
        .expect("links")
        .into_iter()
        .map(|l| (l.kind, l.to))
        .collect()
}

#[tokio::test]
async fn a_value_nobody_has_reviewed_is_a_proposal_that_writes_nothing() {
    let store = store().await;
    let at = uri(&store, "https://a.example/feed.xml").await;

    let (id, report) = story(&store, &at, "s1", "Rates rise", "J. Smith", &["Business"]).await;

    assert_eq!(report.proposed, 2, "the byline and the desk: {report:?}");
    assert_eq!(report.mapped + report.created + report.remembered, 0);
    assert!(
        links_of(&store, &id).await.is_empty(),
        "a proposal links nothing"
    );
    assert_eq!(
        store.objects().count().await.expect("count"),
        1,
        "a proposal creates nothing"
    );

    let queue = store
        .mappings()
        .list(&MappingFilter {
            status: Some("unreviewed".into()),
            ..Default::default()
        })
        .await
        .expect("listing");
    let byline = queue
        .iter()
        .find(|m| m.property == "byline")
        .expect("the byline is queued");
    assert_eq!(byline.input, "J. Smith");
    assert_eq!(byline.decision, MappingDecision::Proposed);
    assert!(byline.target.is_none() && byline.valid.is_none());
    assert_eq!(byline.sources, vec![id.clone()]);
    assert_eq!(byline.uri.as_ref(), Some(&at.0));
    assert_eq!(
        byline
            .topics
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["business"],
        "the desk rides along as the topic the value was seen with"
    );
}

#[tokio::test]
async fn the_headline_is_not_a_value_to_map() {
    // A thing's own name does not name another thing. That is read off the
    // catalog — the property bound to the title column — not off a name.
    let store = store().await;
    let at = uri(&store, "https://a.example/feed.xml").await;
    story(&store, &at, "s1", "Rates rise", "J. Smith", &[]).await;
    let all = store
        .mappings()
        .list(&MappingFilter::default())
        .await
        .expect("listing");
    assert!(
        all.iter().all(|m| m.property != "headline"),
        "the headline was queued: {all:?}"
    );
}

#[tokio::test]
async fn a_valid_review_with_a_kind_creates_the_object_and_the_memory_replays_it() {
    let store = store().await;
    let at = uri(&store, "https://a.example/feed.xml").await;
    let (first, _) = story(&store, &at, "s1", "Rates rise", "J. Smith", &[]).await;

    let queue = store
        .mappings()
        .list(&MappingFilter {
            property: Some("byline".into()),
            ..Default::default()
        })
        .await
        .expect("listing");
    let row = &queue[0];

    // The relation is the only one from story to writer, so it need not be
    // named.
    let reviewed = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
        )
        .await
        .expect("a review that creates");
    assert_eq!(reviewed.decision, MappingDecision::Created);
    assert_eq!(reviewed.valid, Some(true));
    assert_eq!(reviewed.relation.as_deref(), Some("written_by"));
    let writer = reviewed.target.clone().expect("a writer was made");
    let made = store
        .objects()
        .get(&writer)
        .await
        .expect("get")
        .expect("the writer exists");
    assert_eq!(made.kind, "writer");
    assert_eq!(made.properties.get("full_name"), Some(&text("J. Smith")));
    assert_eq!(
        links_of(&store, &first).await,
        vec![("written_by".to_string(), writer.clone())]
    );

    // The same byline on the same feed again: no model, no proposal — the
    // reviewed row is replayed.
    let (second, report) = story(&store, &at, "s2", "Rates fall", "J. Smith", &[]).await;
    assert_eq!(report.remembered, 1, "{report:?}");
    assert_eq!(report.proposed, 0);
    assert_eq!(
        links_of(&store, &second).await,
        vec![("written_by".to_string(), writer.clone())]
    );
    let again = store
        .mappings()
        .get(&row.id)
        .await
        .expect("get")
        .expect("still there");
    assert_eq!(again.count, 2);
    assert_eq!(again.sources, vec![first, second]);
}

#[tokio::test]
async fn a_new_site_sees_the_writer_as_a_candidate_and_a_review_can_pick_it() {
    let store = store().await;
    let a = uri(&store, "https://a.example/feed.xml").await;
    let (_, _) = story(&store, &a, "s1", "Rates rise", "J. Smith", &[]).await;
    let row = &store
        .mappings()
        .list(&MappingFilter {
            property: Some("byline".into()),
            ..Default::default()
        })
        .await
        .expect("listing")[0];
    let writer = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
        )
        .await
        .expect("review")
        .target
        .expect("a writer");

    // Another site, a variant spelling. Untrained, so still a proposal — but
    // the writer is the nearest object and leads the candidates.
    let b = uri(&store, "https://b.example/rss").await;
    let (story_b, report) = story(&store, &b, "s3", "Bonds", "John Smith", &[]).await;
    assert_eq!(report.proposed, 1, "{report:?}");
    let proposal = store
        .mappings()
        .list(&MappingFilter {
            status: Some("unreviewed".into()),
            ..Default::default()
        })
        .await
        .expect("listing")
        .into_iter()
        .find(|m| m.input == "John Smith")
        .expect("queued");
    assert_eq!(
        proposal.candidates.first().map(|c| &c.object),
        Some(&writer),
        "the writer is the nearest object: {:?}",
        proposal.candidates
    );
    assert!(proposal.candidates[0].score > 0.3);

    let reviewed = store
        .mappings()
        .review(
            &proposal.id,
            &Review {
                valid: true,
                target: Some(writer.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("picking the candidate");
    assert_eq!(reviewed.decision, MappingDecision::Mapped);
    assert_eq!(
        links_of(&store, &story_b).await,
        vec![("written_by".to_string(), writer)]
    );
}

#[tokio::test]
async fn a_review_that_cannot_be_applied_is_refused_not_stored() {
    let store = store().await;
    let a = uri(&store, "https://a.example/feed.xml").await;
    story(&store, &a, "s1", "Rates rise", "J. Smith", &[]).await;
    let row = store
        .mappings()
        .list(&MappingFilter {
            property: Some("byline".into()),
            ..Default::default()
        })
        .await
        .expect("listing")
        .remove(0);

    // Valid with nothing named: what would the memory replay?
    let err = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                ..Default::default()
            },
        )
        .await
        .expect_err("a valid review must say what the value means");
    assert!(err.to_string().contains("target"), "{err}");

    // A kind the catalog has no relationship to from a story.
    let err = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                kind: Some("story".into()),
                ..Default::default()
            },
        )
        .await
        .expect_err("no relationship from story to story");
    assert!(err.to_string().contains("no relationship"), "{err}");

    let still = store
        .mappings()
        .get(&row.id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(still.valid, None, "a refused review must not be recorded");
    assert_eq!(store.objects().count().await.expect("count"), 1);
}

#[tokio::test]
async fn an_invalid_review_takes_back_the_edge() {
    let store = store().await;
    let a = uri(&store, "https://a.example/feed.xml").await;
    let (id, _) = story(&store, &a, "s1", "Rates rise", "J. Smith", &[]).await;
    let row = store
        .mappings()
        .list(&MappingFilter {
            property: Some("byline".into()),
            ..Default::default()
        })
        .await
        .expect("listing")
        .remove(0);
    store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
        )
        .await
        .expect("create");
    assert_eq!(links_of(&store, &id).await.len(), 1);

    let reviewed = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: false,
                ..Default::default()
            },
        )
        .await
        .expect("retract");
    assert_eq!(reviewed.valid, Some(false));
    assert!(links_of(&store, &id).await.is_empty(), "the edge must go");
}

#[tokio::test]
async fn reviews_train_a_model_that_then_maps_on_its_own() {
    let store = store().await;
    let cfg = store.classifier_config().clone();
    assert_eq!(cfg.min_samples, 6);

    // Six sites each name the same writer once; the reviewer creates the
    // writer on the first and picks it on the rest — six valid rows whose
    // top candidate was right. Six more sites carry bylines the reviewer
    // says name nothing — invalid rows whose top candidate was wrong.
    let mut writer: Option<ObjectId> = None;
    for i in 0..6 {
        let at = uri(&store, &format!("https://site{i}.example/feed.xml")).await;
        story(&store, &at, &format!("k{i}"), "News", "Paula Adams", &[]).await;
        let row = store
            .mappings()
            .list(&MappingFilter {
                status: Some("unreviewed".into()),
                property: Some("byline".into()),
                ..Default::default()
            })
            .await
            .expect("listing")
            .remove(0);
        let review = match &writer {
            None => Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
            Some(w) => Review {
                valid: true,
                target: Some(w.clone()),
                ..Default::default()
            },
        };
        let reviewed = store
            .mappings()
            .review(&row.id, &review)
            .await
            .expect("review");
        writer.get_or_insert(reviewed.target.expect("a target"));
    }
    for i in 0..6 {
        let at = uri(&store, &format!("https://other{i}.example/feed.xml")).await;
        story(
            &store,
            &at,
            &format!("n{i}"),
            "News",
            &format!("Staff Desk {i}"),
            &[],
        )
        .await;
        let row = store
            .mappings()
            .list(&MappingFilter {
                status: Some("unreviewed".into()),
                property: Some("byline".into()),
                ..Default::default()
            })
            .await
            .expect("listing")
            .remove(0);
        store
            .mappings()
            .review(
                &row.id,
                &Review {
                    valid: false,
                    ..Default::default()
                },
            )
            .await
            .expect("review");
    }

    let before = store.models();
    assert!(!before.map.is_trained());

    let report = store.classifiers().train().await.expect("training");
    let map = report
        .outcomes
        .iter()
        .find(|o| o.decision == Decision::Map)
        .expect("a map outcome");
    assert!(map.promoted, "{report:?}");
    // Eleven, not twelve: the very first byline had no candidate to score,
    // because no writer existed yet, and a row with no features is no lesson.
    assert!(map.samples >= 11, "{report:?}");
    assert!(map.accuracy.unwrap_or(0.0) > 0.7, "{report:?}");

    let after = store.models();
    assert!(after.map.is_trained() && after.map.samples >= 11);

    // A thirteenth site: the model maps the byline without anyone.
    let at = uri(&store, "https://thirteen.example/feed.xml").await;
    let (id, report) = story(&store, &at, "z", "News", "Paula Adams", &[]).await;
    assert_eq!(report.mapped, 1, "{report:?}");
    assert_eq!(
        links_of(&store, &id).await,
        vec![("written_by".to_string(), writer.clone().expect("writer"))]
    );
    let row = store
        .mappings()
        .list(&MappingFilter {
            decision: Some(MappingDecision::Mapped),
            ..Default::default()
        })
        .await
        .expect("listing")
        .into_iter()
        .find(|m| m.uri.as_ref() == Some(&at.0))
        .expect("the automatic mapping is on the queue for review");
    assert_eq!(row.valid, None);
    assert!(row.score >= after.map.threshold);

    // And a byline like the ones marked invalid stays a proposal.
    let at = uri(&store, "https://fourteen.example/feed.xml").await;
    let (id, report) = story(&store, &at, "y", "News", "Staff Desk 9", &[]).await;
    assert_eq!(report.proposed, 1, "{report:?}");
    assert!(links_of(&store, &id).await.is_empty());
}

#[tokio::test]
async fn the_nearest_query_walks_the_vector_index() {
    let store = store().await;
    let plan = store
        .explain("SELECT id, kind FROM object WHERE vector <|5,40|> [0.0] AND space = 'x'")
        .await
        .expect("explain");
    assert!(
        plan.contains("KnnScan"),
        "candidate generation must be an index scan, not a table scan:\n{plan}"
    );
}

#[tokio::test]
async fn deleting_the_target_removes_its_rows_and_deleting_the_uri_keeps_them() {
    let store = store().await;
    let a = uri(&store, "https://a.example/feed.xml").await;
    story(&store, &a, "s1", "Rates rise", "J. Smith", &["Business"]).await;
    let row = store
        .mappings()
        .list(&MappingFilter {
            property: Some("byline".into()),
            ..Default::default()
        })
        .await
        .expect("listing")
        .remove(0);
    let writer = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
        )
        .await
        .expect("review")
        .target
        .expect("writer");

    // Another site also names the writer, so the writer outlives site A.
    let b = uri(&store, "https://b.example/feed.xml").await;
    store
        .objects()
        .sight(&b.0, &writer)
        .await
        .expect("sighting the writer from b");

    // Site A goes: the row stays, unscoped.
    store.uris().delete(&a.0).await.expect("deleting the uri");
    let kept = store
        .mappings()
        .get(&row.id)
        .await
        .expect("get")
        .expect("a reviewed row is a lesson, not the site's property");
    assert_eq!(kept.uri, None);
    assert_eq!(kept.valid, Some(true));

    // The writer goes: the row about it goes too.
    store
        .objects()
        .delete(&writer)
        .await
        .expect("deleting the writer");
    assert!(
        store.mappings().get(&row.id).await.expect("get").is_none(),
        "a row whose target is gone has nothing left to say"
    );
}

#[tokio::test]
async fn a_row_the_classifier_applied_links_every_later_story_on_the_feed() {
    // Same set-up as the training test, then a second story on the
    // thirteenth site: the row is the classifier's own, unreviewed, and it
    // must still apply to the second story. It used to link only the first.
    let store = store().await;
    let mut writer: Option<ObjectId> = None;
    for i in 0..6 {
        let at = uri(&store, &format!("https://site{i}.example/feed.xml")).await;
        story(&store, &at, &format!("k{i}"), "News", "Paula Adams", &[]).await;
        let row = store
            .mappings()
            .list(&MappingFilter {
                status: Some("unreviewed".into()),
                property: Some("byline".into()),
                ..Default::default()
            })
            .await
            .expect("listing")
            .remove(0);
        let review = match &writer {
            None => Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
            Some(w) => Review {
                valid: true,
                target: Some(w.clone()),
                ..Default::default()
            },
        };
        let reviewed = store
            .mappings()
            .review(&row.id, &review)
            .await
            .expect("review");
        writer.get_or_insert(reviewed.target.expect("a target"));
    }
    for i in 0..6 {
        let at = uri(&store, &format!("https://other{i}.example/feed.xml")).await;
        story(
            &store,
            &at,
            &format!("n{i}"),
            "News",
            &format!("Staff Desk {i}"),
            &[],
        )
        .await;
        let row = store
            .mappings()
            .list(&MappingFilter {
                status: Some("unreviewed".into()),
                property: Some("byline".into()),
                ..Default::default()
            })
            .await
            .expect("listing")
            .remove(0);
        store
            .mappings()
            .review(
                &row.id,
                &Review {
                    valid: false,
                    ..Default::default()
                },
            )
            .await
            .expect("review");
    }
    store.classifiers().train().await.expect("training");
    let writer = writer.expect("writer");

    let at = uri(&store, "https://thirteen.example/feed.xml").await;
    let (first, report) = story(&store, &at, "z1", "News", "Paula Adams", &[]).await;
    assert_eq!(report.mapped, 1, "{report:?}");
    let (second, report) = story(&store, &at, "z2", "More news", "Paula Adams", &[]).await;
    assert_eq!(report.remembered, 1, "{report:?}");
    for id in [&first, &second] {
        assert_eq!(
            links_of(&store, id).await,
            vec![("written_by".to_string(), writer.clone())],
            "every story carrying the value gets the edge"
        );
    }
}

#[tokio::test]
async fn a_review_that_points_elsewhere_takes_the_old_edge_back() {
    let store = store().await;
    let a = uri(&store, "https://a.example/feed.xml").await;
    let (id, _) = story(&store, &a, "s1", "Rates rise", "J. Smith", &[]).await;
    let row = store
        .mappings()
        .list(&MappingFilter {
            property: Some("byline".into()),
            ..Default::default()
        })
        .await
        .expect("listing")
        .remove(0);
    // The first verdict creates a writer.
    let first = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
        )
        .await
        .expect("create")
        .target
        .expect("a writer");

    // A second verdict says: no, it is this other writer.
    let other = store.types();
    let typed = other
        .object(
            "writer",
            BTreeMap::from([("full_name".to_string(), text("John Smith"))]),
        )
        .expect("a writer");
    let other = store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &a.0,
                key: "w-other",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("new");
    let corrected = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                target: Some(other.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("re-target");
    assert_eq!(corrected.decision, MappingDecision::Mapped);
    assert_eq!(corrected.target.as_ref(), Some(&other));
    assert_eq!(
        links_of(&store, &id).await,
        vec![("written_by".to_string(), other)],
        "the edge to the first writer must go: {first}"
    );

    // Invalid clears the answer, so a bare `valid` afterwards is refused
    // rather than confirming an edge that no longer exists.
    store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: false,
                ..Default::default()
            },
        )
        .await
        .expect("retract");
    assert!(links_of(&store, &id).await.is_empty());
    let cleared = store
        .mappings()
        .get(&row.id)
        .await
        .expect("get")
        .expect("row");
    assert!(cleared.target.is_none() && cleared.relation.is_none());
    let err = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                ..Default::default()
            },
        )
        .await
        .expect_err("nothing to confirm");
    assert!(err.to_string().contains("target"), "{err}");
}

/// An embedder that refuses an empty text, as an HTTP endpoint does, and
/// lives in its own space so everything stored before it is stale.
struct Strict;

#[async_trait::async_trait]
impl rssa_core::vector::Embedder for Strict {
    fn space(&self) -> &str {
        "test-strict"
    }
    async fn embed(&self, texts: &[String]) -> rssa_core::Result<Vec<Vec<f32>>> {
        if texts.iter().any(|t| t.is_empty()) {
            return Err(rssa_core::Error::Invalid("empty input".into()));
        }
        Ok(texts.iter().map(|t| rssa_core::vector::embed(t)).collect())
    }
}

#[tokio::test]
async fn a_reindex_never_sends_an_empty_text_and_a_zero_vector_is_no_vector() {
    let store = store().await;
    let at = uri(&store, "https://a.example/feed.xml").await;
    story(&store, &at, "s1", "Rates rise", "J. Smith", &[]).await;

    // A writer whose name has no letters hashes to the zero vector. It must
    // be stored with no vector at all: cosine distance to zero is NaN.
    let catalog = store.types();
    let typed = catalog
        .object(
            "writer",
            BTreeMap::from([("full_name".to_string(), text("???"))]),
        )
        .expect("a writer");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &at.0,
                key: "w-q",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("new");
    let near = store
        .objects()
        .nearest(&rssa_core::vector::embed("anything"), 5, None)
        .await
        .expect("nearest");
    assert!(
        near.iter().all(|c| c.score.is_finite()),
        "a NaN score means a zero vector reached the index: {near:?}"
    );

    let typed = catalog
        .object(
            "marker",
            BTreeMap::from([("n".to_string(), PropertyValue::Int(1))]),
        )
        .expect("a marker");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &at.0,
                key: "m-1",
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("new");

    // Switch embedders: every object is stale, and one has no text at all.
    let strict = store.clone().with_embedder(std::sync::Arc::new(Strict));
    let done = strict
        .classifiers()
        .reindex()
        .await
        .expect("reindex must skip the empty text");
    assert!(done.objects >= 3, "{done:?}");
    assert_eq!(strict.objects().count_unembedded().await.expect("count"), 0);
}

#[tokio::test]
async fn a_refused_correction_leaves_the_old_answer_in_place() {
    // A valid review naming a target that does not exist must change nothing:
    // not the row, and not the edges the row's current answer made.
    let store = store().await;
    let a = uri(&store, "https://a.example/feed.xml").await;
    let (id, _) = story(&store, &a, "s1", "Rates rise", "J. Smith", &[]).await;
    let row = store
        .mappings()
        .list(&MappingFilter {
            property: Some("byline".into()),
            ..Default::default()
        })
        .await
        .expect("listing")
        .remove(0);
    let writer = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                kind: Some("writer".into()),
                ..Default::default()
            },
        )
        .await
        .expect("create")
        .target
        .expect("writer");

    let err = store
        .mappings()
        .review(
            &row.id,
            &Review {
                valid: true,
                target: Some(ObjectId::new("object:nope")),
                ..Default::default()
            },
        )
        .await
        .expect_err("no such object");
    assert!(
        err.to_string().contains("not found") || err.to_string().contains("nope"),
        "{err}"
    );
    assert_eq!(
        links_of(&store, &id).await,
        vec![("written_by".to_string(), writer.clone())],
        "the edge to the standing answer must survive a refused correction"
    );
    let still = store
        .mappings()
        .get(&row.id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(still.target.as_ref(), Some(&writer));
}
