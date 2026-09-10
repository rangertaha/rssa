//! Where an object was found is an edge, and an object may be found by many.
//!
//! # What this replaces
//!
//! `object.uri` and `object.domain` were columns: one URI per object, and the
//! site that URI was on. That made an object specific to a website, which it
//! is not. One story is carried by a publisher's main feed and its section
//! feed; one person is named in bylines on three sites. A column held one of
//! those and the rest were either lost or a second copy.
//!
//! `uri -found-> object` holds them all. These pin what follows from that:
//! a second URI storing the same key adds an edge rather than an object, the
//! per-feed listing is a walk of that edge, and a URI's deletion takes only
//! what nobody else found.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{FetchableUrl, ObjectId, Uri, UriId};
use rssa_store::repo::{ObjectFilter, Stored, Upserted};
use rssa_store::Store;
use std::collections::BTreeMap;

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

async fn uri(store: &Store, url: &str) -> Uri {
    let url = url::Url::parse(url).expect("a url");
    store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri")
}

fn article(title: &str, url: &str, author: Option<&str>) -> BTreeMap<String, PropertyValue> {
    let mut properties = BTreeMap::from([
        ("title".to_string(), text(title)),
        ("url".to_string(), text(url)),
    ]);
    if let Some(author) = author {
        properties.insert("author".to_string(), text(author));
    }
    properties
}

/// Store `properties` as an article with `key`, found by `from`.
async fn store_from(
    store: &Store,
    from: &UriId,
    key: &str,
    properties: BTreeMap<String, PropertyValue>,
) -> (ObjectId, Upserted) {
    let (id, outcome, _) = store_from_counting(store, from, key, properties).await;
    (id, outcome)
}

/// As [`store_from`], and whether `from` had found the object before.
async fn store_from_counting(
    store: &Store,
    from: &UriId,
    key: &str,
    properties: BTreeMap<String, PropertyValue>,
) -> (ObjectId, Upserted, bool) {
    let typed = store
        .types()
        .object("article", properties)
        .expect("a valid article");
    store
        .objects()
        .upsert(
            &typed,
            &Stored {
                uri: from,
                key,
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
}

async fn sources_of(store: &Store, id: &ObjectId) -> Vec<UriId> {
    let mut sources = store
        .objects()
        .get(id)
        .await
        .expect("reading")
        .expect("the object")
        .sources;
    sources.sort();
    sources
}

#[tokio::test]
async fn a_second_uri_storing_the_same_key_adds_a_source_not_an_object() {
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let section = uri(&store, "https://example.com/politics/feed.xml").await;

    let (id, first) = store_from(
        &store,
        &main.id,
        "k",
        article("Budget passes", "https://example.com/1", None),
    )
    .await;
    let (again, second) = store_from(
        &store,
        &section.id,
        "k",
        article("Budget passes", "https://example.com/1", None),
    )
    .await;

    assert_eq!(first, Upserted::Created);
    assert_eq!(
        second,
        Upserted::Unchanged,
        "the section feed added nothing new"
    );
    assert_eq!(id, again, "one story, whichever feed carried it");
    assert_eq!(store.objects().count().await.expect("counting"), 1);

    let mut expected = vec![main.id.clone(), section.id.clone()];
    expected.sort();
    assert_eq!(
        sources_of(&store, &id).await,
        expected,
        "an object says every URI that found it, not the first"
    );
}

#[tokio::test]
async fn the_store_says_which_uris_found_each_key() {
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let section = uri(&store, "https://example.com/politics/feed.xml").await;
    store_from(
        &store,
        &main.id,
        "k",
        article("A", "https://example.com/1", None),
    )
    .await;
    store_from(
        &store,
        &section.id,
        "k",
        article("A", "https://example.com/1", None),
    )
    .await;

    let mut stored = store
        .objects()
        .stored_by(&["k".into(), "missing".into()])
        .await
        .expect("asking");
    stored.sort();
    let mut expected = vec![
        ("k".to_string(), main.id.clone()),
        ("k".to_string(), section.id.clone()),
    ];
    expected.sort();
    assert_eq!(
        stored, expected,
        "one pair per `found` edge: the assembly drops an item only when THIS \
         URI stored it, and lets another URI's contribution through"
    );
}

#[tokio::test]
async fn a_feed_lists_what_it_found_most_recently_found_first() {
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let other = uri(&store, "https://elsewhere.example/feed.xml").await;

    for n in 1..=3 {
        store_from(
            &store,
            &main.id,
            &format!("m{n}"),
            article(
                &format!("Main {n}"),
                &format!("https://example.com/{n}"),
                None,
            ),
        )
        .await;
    }
    store_from(
        &store,
        &other.id,
        "o1",
        article("Other", "https://elsewhere.example/1", None),
    )
    .await;
    // The other feed also carries the second story.
    store_from(
        &store,
        &other.id,
        "m2",
        article("Main 2", "https://example.com/2", None),
    )
    .await;

    let titles = |objects: Vec<rssa_core::model::Object>| -> Vec<String> {
        objects.iter().map(|o| o.title().to_string()).collect()
    };

    let mine = store
        .objects()
        .list(&ObjectFilter {
            uri: Some(main.id.clone()),
            ..Default::default()
        })
        .await
        .expect("listing");
    assert_eq!(
        titles(mine),
        vec!["Main 3", "Main 2", "Main 1"],
        "only what this feed found, in the order it found them"
    );

    let theirs = store
        .objects()
        .list(&ObjectFilter {
            uri: Some(other.id.clone()),
            ..Default::default()
        })
        .await
        .expect("listing");
    assert_eq!(
        titles(theirs),
        vec!["Main 2", "Other"],
        "a story two feeds carry is in both feeds' views, once each"
    );

    // Paging and the other filters apply on the walk.
    let page = store
        .objects()
        .list(&ObjectFilter {
            uri: Some(main.id.clone()),
            limit: 1,
            offset: 1,
            ..Default::default()
        })
        .await
        .expect("listing");
    assert_eq!(titles(page), vec!["Main 2"]);

    let people = store
        .objects()
        .list(&ObjectFilter {
            uri: Some(main.id.clone()),
            kind: Some("person".into()),
            ..Default::default()
        })
        .await
        .expect("listing");
    assert!(
        people.is_empty(),
        "the kind filter still applies within a feed"
    );
}

#[tokio::test]
async fn deleting_a_uri_takes_only_what_nobody_else_found() {
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let section = uri(&store, "https://example.com/politics/feed.xml").await;

    let (only_main, _) = store_from(
        &store,
        &main.id,
        "m",
        article("Only main", "https://example.com/m", None),
    )
    .await;
    let (both, _) = store_from(
        &store,
        &main.id,
        "b",
        article("Both", "https://example.com/b", None),
    )
    .await;
    store_from(
        &store,
        &section.id,
        "b",
        article("Both", "https://example.com/b", None),
    )
    .await;

    store
        .uris()
        .delete(&main.id)
        .await
        .expect("deleting the main feed");

    assert!(
        store
            .objects()
            .get(&only_main)
            .await
            .expect("reading")
            .is_none(),
        "found by the deleted feed and nobody else, so it goes"
    );
    let kept = store
        .objects()
        .get(&both)
        .await
        .expect("reading")
        .expect("still held by the section feed");
    assert_eq!(
        kept.sources,
        vec![section.id.clone()],
        "the deleted feed's edge is gone and the other's remains"
    );

    store
        .uris()
        .delete(&section.id)
        .await
        .expect("deleting the last feed");
    assert!(
        store.objects().get(&both).await.expect("reading").is_none(),
        "nothing holds it now"
    );
}

#[tokio::test]
async fn a_person_named_on_two_sites_survives_the_deletion_of_one() {
    // The rule a previous version had to guess at: it never deleted a
    // promoted person, for fear of taking somebody else's byline with it,
    // and left the ones nobody else had for a sweep that did not exist. With
    // the edge, the question has an exact answer.
    let store = Store::memory().await.expect("a store");
    let here = uri(&store, "https://example.com/feed.xml").await;
    let there = uri(&store, "https://elsewhere.example/feed.xml").await;

    for (from, key, url) in [
        (&here, "a1", "https://example.com/1"),
        (&there, "a2", "https://elsewhere.example/1"),
    ] {
        let properties = article("A story", url, Some("Jane Smith"));
        let (id, _) = store_from(&store, &from.id, key, properties.clone()).await;
        let about = Stored {
            uri: &from.id,
            key,
            provenance: &[],
            property_source: &BTreeMap::new(),
            extra: &BTreeMap::new(),
        };
        let promoted = store
            .promotions()
            .apply(&id, "article", &properties, &about)
            .await;
        assert!(promoted.refused.is_empty(), "{:?}", promoted.refused);
    }

    let person = |store: &Store| {
        let store = store.clone();
        async move {
            store
                .objects()
                .list(&ObjectFilter {
                    kind: Some("person".into()),
                    ..Default::default()
                })
                .await
                .expect("listing people")
        }
    };
    let before = person(&store).await;
    assert_eq!(before.len(), 1, "one writer, named on two sites");
    assert_eq!(before[0].sources.len(), 2, "and found from both");

    store
        .uris()
        .delete(&here.id)
        .await
        .expect("deleting one site");
    let after = person(&store).await;
    assert_eq!(after.len(), 1, "the other site still names them");
    assert_eq!(after[0].sources, vec![there.id.clone()]);

    store
        .uris()
        .delete(&there.id)
        .await
        .expect("deleting the other");
    assert!(
        person(&store).await.is_empty(),
        "nobody names them any more, so the person goes with the last site"
    );
}

#[tokio::test]
async fn deleting_a_domain_keeps_what_another_site_also_found() {
    let store = Store::memory().await.expect("a store");
    let here = uri(&store, "https://example.com/feed.xml").await;
    let there = uri(&store, "https://elsewhere.example/feed.xml").await;

    let (shared, _) = store_from(
        &store,
        &here.id,
        "s",
        article("Shared", "https://example.com/s", None),
    )
    .await;
    store_from(
        &store,
        &there.id,
        "s",
        article("Shared", "https://example.com/s", None),
    )
    .await;
    let (own, _) = store_from(
        &store,
        &here.id,
        "o",
        article("Own", "https://example.com/o", None),
    )
    .await;

    let removed = store
        .domains()
        .delete_cascade(&here.domain)
        .await
        .expect("deleting the site");
    assert_eq!(removed, vec![here.id.clone()]);

    assert!(store.objects().get(&own).await.expect("reading").is_none());
    assert_eq!(
        sources_of(&store, &shared).await,
        vec![there.id.clone()],
        "the other site's edge keeps the shared story"
    );
}

#[tokio::test]
async fn a_prune_brings_every_finders_counter_down() {
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let section = uri(&store, "https://example.com/politics/feed.xml").await;
    store_from(
        &store,
        &main.id,
        "k",
        article("A", "https://example.com/1", None),
    )
    .await;
    store_from(
        &store,
        &section.id,
        "k",
        article("A", "https://example.com/1", None),
    )
    .await;
    for from in [&main.id, &section.id] {
        let before = store
            .uris()
            .get(from)
            .await
            .expect("fetching")
            .expect("the uri");
        assert_eq!(before.object_count, 1, "{from} found the story");
    }

    store
        .objects()
        .prune_before(chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .expect("pruning");

    for from in [&main.id, &section.id] {
        let after = store
            .uris()
            .get(from)
            .await
            .expect("fetching")
            .expect("the uri");
        assert_eq!(
            after.object_count, 0,
            "{from} counted the story and lost it — the count is the edges"
        );
    }
}

#[tokio::test]
async fn a_person_promoted_by_one_feed_survives_while_an_article_another_carries_names_them() {
    // The section feed carries the same article the main feed stored. Its
    // contribution is `Unchanged`, so nothing is promoted again and the
    // person keeps ONE `found` edge — the main feed's. Deleting the main
    // feed removed the person while the article, held by the section feed,
    // survived with a byline and no person behind it. An object a surviving
    // object links to is held, and stays.
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let section = uri(&store, "https://example.com/politics/feed.xml").await;

    let properties = article("A story", "https://example.com/s", Some("Jane Smith"));
    let (story, _) = store_from(&store, &main.id, "s", properties.clone()).await;
    let about = Stored {
        uri: &main.id,
        key: "s",
        provenance: &[],
        property_source: &BTreeMap::new(),
        extra: &BTreeMap::new(),
    };
    let promoted = store
        .promotions()
        .apply(&story, "article", &properties, &about)
        .await;
    assert!(promoted.refused.is_empty(), "{:?}", promoted.refused);
    // The section feed: the same story, nothing new, no promotion.
    let (_, outcome) = store_from(&store, &section.id, "s", properties.clone()).await;
    assert_eq!(outcome, Upserted::Unchanged);

    let people = |store: &Store| {
        let store = store.clone();
        async move {
            store
                .objects()
                .list(&ObjectFilter {
                    kind: Some("person".into()),
                    ..Default::default()
                })
                .await
                .expect("listing people")
        }
    };
    assert_eq!(people(&store).await.len(), 1);
    assert_eq!(
        people(&store).await[0].sources,
        vec![main.id.clone()],
        "the premise: only the main feed's crawl reached the person"
    );

    store
        .uris()
        .delete(&main.id)
        .await
        .expect("deleting the main feed");

    let kept = store
        .objects()
        .get(&story)
        .await
        .expect("reading")
        .expect("the section feed still holds the article");
    assert_eq!(kept.sources, vec![section.id.clone()]);
    assert_eq!(
        people(&store).await.len(),
        1,
        "the article links to the person, and the article survived"
    );
    let links = store.links().out_of(&story).await.expect("edges");
    assert_eq!(links.len(), 1, "and the edge between them is intact");

    store
        .uris()
        .delete(&section.id)
        .await
        .expect("deleting the last feed");
    assert!(
        people(&store).await.is_empty(),
        "with the article gone nothing holds the person"
    );
}

#[tokio::test]
async fn a_feed_counts_what_it_found_not_what_it_created() {
    // `object_count` is the number of `found` edges, and `upsert` says
    // whether it added one. A run's "+N new" is what the run's URI had not
    // found before — a story the section feed carries after the main feed
    // stored it is new to the section feed.
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let section = uri(&store, "https://example.com/politics/feed.xml").await;
    let story = article("Shared", "https://example.com/1", None);

    let (_, _, new_to_main) = store_from_counting(&store, &main.id, "k", story.clone()).await;
    assert!(new_to_main, "a created object is new to its creator");

    let (_, outcome, new_to_section) =
        store_from_counting(&store, &section.id, "k", story.clone()).await;
    assert_eq!(outcome, Upserted::Unchanged, "the object did not change");
    assert!(
        new_to_section,
        "but the section feed had not found it before, and that is what its \
         counter counts"
    );

    let (_, _, again) = store_from_counting(&store, &section.id, "k", story).await;
    assert!(
        !again,
        "the second time it is a duplicate for the section feed"
    );
}

#[tokio::test]
async fn a_site_counts_the_distinct_objects_its_feeds_found() {
    // The per-domain total was the front ends summing each feed's count, so a
    // story every section feed carries was counted once per feed. The site's
    // own count is derived from the edges, distinct.
    let store = Store::memory().await.expect("a store");
    let main = uri(&store, "https://example.com/feed.xml").await;
    let section = uri(&store, "https://example.com/politics/feed.xml").await;
    let story = article("Shared", "https://example.com/1", None);
    store_from(&store, &main.id, "s", story.clone()).await;
    store_from(&store, &section.id, "s", story).await;
    store_from(
        &store,
        &main.id,
        "m",
        article("Main only", "https://example.com/2", None),
    )
    .await;

    let main_count = store
        .uris()
        .get(&main.id)
        .await
        .expect("fetching")
        .expect("the uri")
        .object_count;
    let section_count = store
        .uris()
        .get(&section.id)
        .await
        .expect("fetching")
        .expect("the uri")
        .object_count;
    assert_eq!(
        (main_count, section_count),
        (2, 1),
        "each feed counts what it found"
    );

    let site = store
        .domains()
        .get(&main.domain)
        .await
        .expect("fetching")
        .expect("the site");
    assert_eq!(
        site.object_count, 2,
        "the site found two distinct objects, whatever its feeds add up to"
    );
}
