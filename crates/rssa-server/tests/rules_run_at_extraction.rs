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
        target: None,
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

#[tokio::test]
async fn a_url_rule_and_a_relative_match_on_the_same_page_resolve_the_same_way_every_time() {
    // Which field a rule set processes first was the hash seed's choice, and
    // the base a relative match resolved against was re-read per field — so
    // with a canonical-URL rule on the same page, the image resolved against
    // the published link on some runs and against the canonical address on
    // others.
    let store = Store::memory().await.expect("a store");
    let feed = uri_with_rules(
        &store,
        "https://example.com/feed.xml",
        &[
            rule("url", RuleKind::Attr, r#"link[rel="canonical"]@href"#),
            rule("image", RuleKind::Attr, "img@src"),
        ],
    )
    .await;
    let page =
        r#"<link rel="canonical" href="https://example.com/p/42"><img src="images/lead.jpg">"#;

    for _ in 0..8 {
        let batch = assemble(
            &store,
            &feed,
            vec![entry("https://example.com/blog/post/", page)],
        )
        .await
        .expect("a batch");
        let object = &batch.objects[0];
        assert_eq!(object.text("url"), Some("https://example.com/p/42"));
        assert_eq!(
            object.text("image"),
            Some("https://example.com/blog/post/images/lead.jpg"),
            "the base is the document's own address, read once before any rule"
        );
    }
}

#[tokio::test]
async fn a_feed_title_that_cleans_away_to_nothing_is_filled_by_the_defaults() {
    // Seeded raw, a `<title>` of markup and nothing else counted as present,
    // the shipped `h1` default stepped aside, normalization then cleaned the
    // title to nothing, and the item was dropped for having none.
    let store = Store::memory().await.expect("a store");
    let feed = uri_with_rules(&store, "https://example.com/feed.xml", &[]).await;

    let batch = assemble(
        &store,
        &feed,
        vec![RawItem {
            url: Some("https://example.com/story".into()),
            title: Some(r#"<img src="https://example.com/t.png">"#.into()),
            content: Some("<h1>The real headline</h1><p>Body</p>".into()),
            ..Default::default()
        }],
    )
    .await
    .expect("a batch");
    assert_eq!(
        batch.objects[0].text("title"),
        Some("The real headline"),
        "a default fills what normalization leaves unset"
    );
}

#[tokio::test]
async fn a_rule_on_a_property_declared_at_runtime_is_normalized_by_its_kind() {
    // A rule normalizes as it matches, by the DEFAULT catalog's idea of the
    // kind, and a property declared at runtime is one it has never heard of.
    // The value reached the gate raw and the whole article was refused.
    use rssa_core::entity::{Catalog, PropertyDef, PropertyKind};

    let store = Store::memory().await.expect("a store");
    let seed = store.types();
    let mut types = seed.types().to_vec();
    let article = types
        .iter_mut()
        .find(|t| t.name == "article")
        .expect("article");
    article.properties.push(PropertyDef {
        order: 99,
        name: "embargo_until".into(),
        kind: PropertyKind::Datetime,
        label: None,
        plural: None,
        description: None,
        regex: None,
        required: false,
        many: false,
        column: None,
        shared: false,
    });
    let catalog = Catalog::with_shared(types, seed.relations().to_vec(), seed.shared().to_vec());
    catalog.validate().expect("valid");
    store.write_catalog(&catalog).await.expect("writing");

    let feed = uri_with_rules(
        &store,
        "https://example.com/feed.xml",
        &[rule(
            "embargo_until",
            RuleKind::Attr,
            r#"meta[name="embargo"]@content"#,
        )],
    )
    .await;
    let batch = assemble(
        &store,
        &feed,
        vec![entry(
            "https://example.com/story",
            r#"<meta name="embargo" content="2026-09-09"><p>Body</p>"#,
        )],
    )
    .await
    .expect("a batch");
    assert_eq!(
        batch.objects[0].text("embargo_until"),
        Some("2026-09-09T00:00:00Z"),
        "normalized by the property's declared kind, whoever declared it"
    );
    store
        .types()
        .object("article", batch.objects[0].properties.clone())
        .expect("and so it passes the gate");
}

#[tokio::test]
async fn escaped_markup_in_a_headline_survives_as_text() {
    // `clean_text` strips tags and then decodes entities, deliberately: in a
    // document `&lt;div&gt;` is text meaning the characters `<div>`. That is
    // not idempotent, so a second cleaning — which the assembly did, and the
    // normalize stage did after it — deleted the subject of the headline.
    let store = Store::memory().await.expect("a store");
    let feed = uri_with_rules(&store, "https://example.com/feed.xml", &[]).await;

    let batch = assemble(
        &store,
        &feed,
        vec![RawItem {
            url: Some("https://example.com/story".into()),
            title: Some("Understanding &lt;div&gt; vs &lt;span&gt;".into()),
            content: Some("<p>Body</p>".into()),
            ..Default::default()
        }],
    )
    .await
    .expect("a batch");
    assert_eq!(
        batch.objects[0].text("title"),
        Some("Understanding <div> vs <span>"),
        "cleaned exactly once"
    );

    // And through the normalize stage, which used to clean it again.
    use rssa_core::plugin::Stage;
    let stage = rssa_plugins::stages::normalize::Normalize::new(Default::default());
    let ctx = rssa_core::plugin::PipeCtx {
        http: rssa_plugins::http::build(&rssa_core::config::HttpConfig::default())
            .expect("a client"),
        cancel: tokio_util::sync::CancellationToken::new(),
    };
    let batch = stage.process(&ctx, batch).await.expect("the stage runs");
    assert_eq!(
        batch.objects[0].text("title"),
        Some("Understanding <div> vs <span>"),
        "and not again in the pipeline"
    );
}
