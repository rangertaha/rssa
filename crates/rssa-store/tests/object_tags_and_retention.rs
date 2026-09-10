//! Topics as edges, the list filters, and what a prune leaves behind.
//!
//! # Why these are worth pinning
//!
//! `item.topics` was an array column. It is now an `object -tagged-> topic`
//! edge, and the two fail differently. An array is read back with the row; an
//! edge is a separate record that has to be *asked for*, so a read that forgets
//! the traversal returns an object whose tags have silently vanished — and
//! tagging is the one operation whose whole purpose is to be visible later.
//!
//! The same change makes deletion sharper. A relation table's `in`/`out` are
//! not enforced against a record that has gone, so pruning an object without
//! its edges leaves rows that traverse to nothing, for ever, with nothing to
//! find them by.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{FetchableUrl, ObjectId, TopicId, UriId};
use rssa_store::repo::{ObjectFilter, Stored};
use rssa_store::Store;
use std::collections::BTreeMap;
use url::Url;

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

async fn store_with_uri() -> (Store, UriId) {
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
    (store, uri.id)
}

/// Store one article and hand back its id.
async fn article(store: &Store, uri: &UriId, key: &str, title: &str) -> ObjectId {
    let typed = store
        .types()
        .object(
            "article",
            BTreeMap::from([
                ("title".to_string(), text(title)),
                (
                    "url".to_string(),
                    text(&format!("https://example.com/{key}")),
                ),
            ]),
        )
        .expect("a valid article");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri,
                key,
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("a new key must store")
}

async fn topic(store: &Store, name: &str) -> TopicId {
    store
        .topics()
        .create(name, None)
        .await
        .expect("creating a topic")
        .id
}

#[tokio::test]
async fn a_tag_survives_being_read_back() {
    let (store, uri) = store_with_uri().await;
    let id = article(&store, &uri, "a", "Fed holds rates").await;
    let business = topic(&store, "business").await;

    store
        .objects()
        .add_topic(&id, &business, false, 1.0)
        .await
        .expect("tagging");

    let got = store
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("the object");
    assert_eq!(
        got.topics,
        vec![business.clone()],
        "a topic is an edge now, so it comes back only if the read asks for the \
         traversal — a `SELECT *` that forgets it returns an object whose tags \
         have silently disappeared"
    );

    // And through the list path, which is a different query.
    let listed = store
        .objects()
        .list(&ObjectFilter::default())
        .await
        .expect("listing");
    assert_eq!(listed[0].topics, vec![business]);
}

#[tokio::test]
async fn tagging_twice_is_one_tag_and_not_an_error() {
    let (store, uri) = store_with_uri().await;
    let id = article(&store, &uri, "a", "A story").await;
    let business = topic(&store, "business").await;

    store
        .objects()
        .add_topic(&id, &business, false, 1.0)
        .await
        .expect("tagging");
    store
        .objects()
        .add_topic(&id, &business, false, 1.0)
        .await
        .expect("tagging again must not be an error");

    let got = store
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("it");
    assert_eq!(
        got.topics.len(),
        1,
        "two people tagging the same object, or one clicking twice, is the \
         expected case — it settles to one edge rather than two"
    );
}

#[tokio::test]
async fn tagging_with_a_topic_that_does_not_exist_is_refused() {
    let (store, uri) = store_with_uri().await;
    let id = article(&store, &uri, "a", "A story").await;

    let err = store
        .objects()
        .add_topic(&id, &TopicId::new("ghost"), false, 1.0)
        .await
        .expect_err("an edge to a topic that is not there must be refused");
    assert!(
        err.to_string().contains("no such topic"),
        "the check is inside the transaction so a concurrent DELETE conflicts \
         with it; got: {err}"
    );
}

#[tokio::test]
async fn untagging_something_untagged_is_not_an_error() {
    let (store, uri) = store_with_uri().await;
    let id = article(&store, &uri, "a", "A story").await;
    let business = topic(&store, "business").await;

    store
        .objects()
        .remove_topic(&id, &business)
        .await
        .expect("the caller asked for a state and it is already in it");
    assert!(store
        .objects()
        .get(&id)
        .await
        .expect("fetching")
        .expect("it")
        .topics
        .is_empty());
}

#[tokio::test]
async fn listing_narrows_by_topic() {
    let (store, uri) = store_with_uri().await;
    let tagged = article(&store, &uri, "a", "Tagged").await;
    article(&store, &uri, "b", "Untagged").await;
    let business = topic(&store, "business").await;
    store
        .objects()
        .add_topic(&tagged, &business, false, 1.0)
        .await
        .expect("tagging");

    let hits = store
        .objects()
        .list(&ObjectFilter {
            topic: Some(business),
            ..Default::default()
        })
        .await
        .expect("listing");

    assert_eq!(hits.len(), 1, "the topic filter traverses the edge");
    assert_eq!(hits[0].title(), "Tagged");
}

#[tokio::test]
async fn the_flags_are_independent() {
    let (store, uri) = store_with_uri().await;
    let id = article(&store, &uri, "a", "A story").await;

    let starred = store
        .objects()
        .set_flags(&id, None, Some(true))
        .await
        .expect("flagging")
        .expect("the object");
    assert!(starred.starred);
    assert!(
        !starred.read,
        "starring must not quietly mark something read — `None` means leave it \
         alone, and that is the whole reason the arguments are optional"
    );

    let read = store
        .objects()
        .set_flags(&id, Some(true), None)
        .await
        .expect("flagging")
        .expect("the object");
    assert!(read.read);
    assert!(read.starred, "and setting one must not clear the other");
}

#[tokio::test]
async fn flagging_something_that_is_not_there_is_a_miss_not_an_error() {
    let (store, ..) = store_with_uri().await;
    assert!(store
        .objects()
        .set_flags(&ObjectId::new("ghost"), Some(true), None)
        .await
        .expect("a missing row is not a failure")
        .is_none());
}

#[tokio::test]
async fn a_prune_takes_the_edges_with_the_object() {
    let (store, uri) = store_with_uri().await;
    let id = article(&store, &uri, "a", "Old news").await;
    let business = topic(&store, "business").await;
    store
        .objects()
        .add_topic(&id, &business, false, 1.0)
        .await
        .expect("tagging");

    let removed = store
        .objects()
        .prune_before(chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .expect("pruning");
    assert_eq!(removed, 1);
    assert_eq!(store.objects().count().await.expect("counting"), 0);

    let orphans = store
        .topics()
        .get(&business)
        .await
        .expect("fetching the topic")
        .expect("the topic outlives the objects tagged with it")
        .usage;
    assert_eq!(
        orphans, 0,
        "a relation's `in`/`out` are not enforced against a record that has \
         gone, so an edge left behind by a prune traverses to nothing for ever \
         and there is no query that finds it later"
    );
}

#[tokio::test]
async fn a_starred_object_survives_a_prune() {
    let (store, uri) = store_with_uri().await;
    let id = article(&store, &uri, "a", "Kept on purpose").await;
    store
        .objects()
        .set_flags(&id, None, Some(true))
        .await
        .expect("starring");

    let removed = store
        .objects()
        .prune_before(chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .expect("pruning");
    assert_eq!(
        removed, 0,
        "the user starred it precisely so it would not go, whatever the window \
         says"
    );
    assert_eq!(store.objects().count().await.expect("counting"), 1);
}

#[tokio::test]
async fn a_prune_brings_the_uris_count_down_with_the_rows() {
    let (store, uri) = store_with_uri().await;
    for n in 0..3 {
        article(&store, &uri, &format!("k{n}"), "A story").await;
    }
    let before = store
        .uris()
        .get(&uri)
        .await
        .expect("fetching")
        .expect("the uri");
    assert_eq!(
        before.object_count, 3,
        "the count is the number of `found` edges, read per read"
    );

    store
        .objects()
        .prune_before(chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .expect("pruning");

    let after = store
        .uris()
        .get(&uri)
        .await
        .expect("fetching")
        .expect("the uri");
    assert_eq!(
        after.object_count, 0,
        "derived from the edges, so it moves with the rows by construction. It \
         was a column once, raised by three writers that disagreed about what \
         it meant, and it drifted"
    );
}

#[tokio::test]
async fn a_prune_keeps_an_object_something_still_links_to() {
    // A person promoted sixty days ago and named in yesterday's article is
    // held by that article. Pruned by age, the article was left with a
    // byline and nobody behind it — the state the cascades exist to prevent.
    // Once nothing links to them any more, the next sweep takes them.
    let (store, uri) = store_with_uri().await;
    let properties = BTreeMap::from([
        ("title".to_string(), text("A story")),
        ("url".to_string(), text("https://example.com/s")),
        ("author".to_string(), text("Jane Smith")),
    ]);
    let typed = store
        .types()
        .object("article", properties.clone())
        .expect("a valid article");
    let about = Stored {
        uri: &uri,
        key: "s",
        provenance: &[],
        property_source: &BTreeMap::new(),
        extra: &BTreeMap::new(),
    };
    let story = store
        .objects()
        .insert(&typed, &about)
        .await
        .expect("storing")
        .expect("new");
    let promoted = store
        .promotions()
        .apply(&story, "article", &properties, &about)
        .await;
    assert!(promoted.refused.is_empty(), "{:?}", promoted.refused);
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
                .expect("listing")
                .len()
        }
    };
    assert_eq!(people(&store).await, 1);

    // Everything is older than the cutoff. The article goes; the person is
    // held by the article's edge at the moment the sweep looks, and stays.
    let cutoff = chrono::Utc::now() + chrono::Duration::seconds(1);
    let removed = store.objects().prune_before(cutoff).await.expect("pruning");
    assert_eq!(removed, 1, "the article, and only the article");
    assert_eq!(people(&store).await, 1, "held, whatever their age");

    // Now nothing links to them.
    let removed = store.objects().prune_before(cutoff).await.expect("pruning");
    assert_eq!(removed, 1, "and the next sweep takes them");
    assert_eq!(people(&store).await, 0);
}

#[tokio::test]
async fn scanning_resumes_after_a_cursor_and_visits_everything_once() {
    let (store, uri) = store_with_uri().await;
    for n in 0..5 {
        article(&store, &uri, &format!("k{n}"), &format!("Story {n}")).await;
    }

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<ObjectId> = None;
    loop {
        let page = store
            .objects()
            .scan_after(cursor.as_ref(), 2)
            .await
            .expect("scanning");
        if page.is_empty() {
            break;
        }
        cursor = page.last().and_then(|o| o.id.clone());
        seen.extend(page.into_iter().map(|o| o.key));
    }

    seen.sort();
    assert_eq!(
        seen,
        vec!["k0", "k1", "k2", "k3", "k4"],
        "keyset paging must visit each object exactly once — an offset scan \
         skips or repeats rows whenever the engine inserts or retention deletes \
         while it runs, and reports having scanned everything either way"
    );
}

#[tokio::test]
async fn a_topic_listing_can_ask_how_much_of_it_a_story_is() {
    // A story is rarely about one thing. Without a floor, a listing for
    // `politics` is everything that so much as mentioned it — which is the
    // difference between a topic and a keyword.
    let (store, uri) = store_with_uri().await;
    let politics = topic(&store, "politics").await;

    let mostly = article(&store, &uri, "a", "Budget passes").await;
    let barely = article(&store, &uri, "b", "Cricket result").await;

    store
        .objects()
        .add_topic(&mostly, &politics, true, 0.92)
        .await
        .expect("tagging");
    store
        .objects()
        .add_topic(&barely, &politics, true, 0.11)
        .await
        .expect("tagging");

    let listed = |min: Option<f64>| {
        let store = store.clone();
        let politics = politics.clone();
        async move {
            store
                .objects()
                .list(&rssa_store::repo::ObjectFilter {
                    topic: Some(politics),
                    min_topic_score: min,
                    limit: 50,
                    ..Default::default()
                })
                .await
                .expect("listing")
                .len()
        }
    };

    assert_eq!(
        listed(None).await,
        2,
        "with no floor, a tag is a tag: both are returned"
    );
    assert_eq!(
        listed(Some(0.4)).await,
        1,
        "above 0.4, only the story that is substantially about politics"
    );
    assert_eq!(listed(Some(0.95)).await, 0);
}

#[tokio::test]
async fn tagging_the_same_pair_again_updates_the_degree() {
    // A classifier re-running on a fuller body should be able to revise what it
    // thought. The alternative is that the first score it ever produced is
    // permanent, which makes re-classification pointless.
    let (store, uri) = store_with_uri().await;
    let politics = topic(&store, "politics").await;
    let id = article(&store, &uri, "a", "Budget passes").await;

    store
        .objects()
        .add_topic(&id, &politics, true, 0.2)
        .await
        .expect("tagging");
    store
        .objects()
        .add_topic(&id, &politics, true, 0.9)
        .await
        .expect("re-tagging");

    let above = store
        .objects()
        .list(&rssa_store::repo::ObjectFilter {
            topic: Some(politics.clone()),
            min_topic_score: Some(0.5),
            limit: 50,
            ..Default::default()
        })
        .await
        .expect("listing");
    assert_eq!(above.len(), 1, "the revised score is what counts");

    assert_eq!(
        store
            .topics()
            .get(&politics)
            .await
            .expect("fetching")
            .expect("the topic")
            .usage,
        1,
        "and it is still ONE tag, not two"
    );
}
