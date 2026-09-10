//! A URI's extraction rules run on the feed's document before the item is
//! keyed.
//!
//! # What this replaces
//!
//! The rules were a pipeline stage, and the stage ran after the key was fixed
//! and after the URL had been canonicalized. Two things were silently wrong:
//! a rule reading `link[rel=canonical]` — the shipped defaults' highest
//! priority rule, and the one the docs say deduplication wants — produced a
//! URL the key had not been computed from, so an AMP path and its canonical
//! address were two objects; and a rule matching a relative `img@src`
//! resolved against a link whose trailing slash canonicalization had already
//! dropped, so `/blog/post/images/lead.jpg` became `/blog/images/lead.jpg`.

use rssa_core::bus::{EventBus, SchedulerCmd};
use rssa_core::entity::PropertyValue;
use rssa_core::model::{ExtractRule, FetchableUrl, RawItem, RuleKind, Uri};
use rssa_core::plugin::{Batch, Fetched};
use rssa_plugins::item::{Identity, Item};
use rssa_server::engine::runs::Assembly;
use rssa_store::repo::Stored;
use rssa_store::Store;
use std::collections::BTreeMap;
use tokio::sync::mpsc;

fn rule(field: &str, kind: RuleKind, value: &str) -> ExtractRule {
    ExtractRule {
        field: Some(field.to_string()),
        kind,
        value: value.into(),
        priority: 10,
        validation: None,
        normalizer: None,
        rules: Vec::new(),
    }
}

async fn uri_with_rules(store: &Store, url: &str, rules: &[ExtractRule]) -> Uri {
    let url = url::Url::parse(url).expect("a url");
    let uri = store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            BTreeMap::new(),
        )
        .await
        .expect("creating a uri");
    store
        .uris()
        .set_extract_rules(&uri.id, rules)
        .await
        .expect("attaching rules");
    uri
}

/// Run one downloader's items through the assembly and collect what it emits.
async fn assemble(store: &Store, from: &Uri, items: Vec<RawItem>) -> Option<Batch> {
    let events = EventBus::new(16);
    let (commands, _rx) = mpsc::channel::<SchedulerCmd>(4);
    let (merged, mut batches) = mpsc::channel::<Batch>(4);

    let mut assembly = Assembly::new(from.id.clone(), from.domain.clone(), 1, Identity::default());
    assembly
        .absorb(
            "feed".to_string(),
            Ok(Fetched {
                items,
                ..Default::default()
            }),
            store,
            &commands,
            &events,
            false,
            false,
        )
        .await;
    assembly
        .finish(uuid::Uuid::new_v4(), store, &events, &merged)
        .await;
    drop(merged);
    batches.recv().await
}

fn entry(link: &str, content: &str) -> RawItem {
    RawItem {
        url: Some(link.to_string()),
        title: Some("A story".into()),
        content: Some(content.to_string()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_canonical_url_rule_is_what_the_key_is_made_from() {
    let store = Store::memory().await.expect("a store");
    let feed = uri_with_rules(
        &store,
        "https://example.com/feed.xml",
        &[rule("url", RuleKind::Attr, r#"link[rel="canonical"]@href"#)],
    )
    .await;
    let canonical = r#"<link rel="canonical" href="https://example.com/story"><p>Body</p>"#;

    // The story as first seen, through its AMP address.
    let batch = assemble(
        &store,
        &feed,
        vec![entry("https://example.com/amp/story", canonical)],
    )
    .await
    .expect("a batch");
    let first = &batch.objects[0];
    assert_eq!(
        first.text("url"),
        Some("https://example.com/story"),
        "the rule rewrote the URL before anything else saw it"
    );
    assert_eq!(
        first.key,
        rssa_plugins::item::key(
            &Item::new("article")
                .with("title", "A story")
                .with("url", "https://example.com/story"),
            &feed.id,
            &Identity::default(),
        ),
        "and the key is computed from the canonical address"
    );
    assert_eq!(
        first.property_source.get("url").map(String::as_str),
        Some(r#"attr:link[rel="canonical"]@href"#),
        "with the rule that wrote it on record"
    );

    // Store it, then see the same story arrive through its canonical address.
    let typed = store
        .types()
        .object(
            "article",
            BTreeMap::from([
                ("title".to_string(), PropertyValue::Text("A story".into())),
                (
                    "url".to_string(),
                    PropertyValue::Text("https://example.com/story".into()),
                ),
            ]),
        )
        .expect("valid");
    store
        .objects()
        .insert(
            &typed,
            &Stored {
                uri: &feed.id,
                key: &first.key,
                provenance: &[],
                property_source: &BTreeMap::new(),
                extra: &BTreeMap::new(),
            },
        )
        .await
        .expect("storing")
        .expect("new");

    let again = assemble(
        &store,
        &feed,
        vec![entry("https://example.com/story?utm_source=rss", canonical)],
    )
    .await;
    assert!(
        again.is_none(),
        "one story, whichever address the feed reached it through"
    );
}

#[tokio::test]
async fn a_relative_match_resolves_against_the_link_as_published() {
    let store = Store::memory().await.expect("a store");
    let feed = uri_with_rules(
        &store,
        "https://example.com/feed.xml",
        &[rule("image", RuleKind::Attr, "img@src")],
    )
    .await;

    let batch = assemble(
        &store,
        &feed,
        vec![entry(
            "https://example.com/blog/post/",
            r#"<p>Body</p><img src="images/lead.jpg">"#,
        )],
    )
    .await
    .expect("a batch");
    let object = &batch.objects[0];
    assert_eq!(
        object.text("image"),
        Some("https://example.com/blog/post/images/lead.jpg"),
        "resolved against `/blog/post/`, not against the slash-stripped `/blog/post`"
    );
    assert_eq!(
        object.text("url"),
        Some("https://example.com/blog/post"),
        "the URL itself is still canonical"
    );
}
