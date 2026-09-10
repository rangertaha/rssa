//! The `fields` stage runs rules against a page `extract` fetched, and
//! against nothing else.
//!
//! The feed's own document is handled at extraction, before the item is
//! keyed (see `rssa_server::engine::runs`). By the time an object reaches a
//! stage its body is prose — `normalize` and `extract` both keep readable
//! text — so a selector would match nothing and a regex rule would match the
//! wrong thing in the prose. Running the rules a second time there was a way
//! for a regex rule to overwrite a value the first run got right.

use rssa_core::model::{DomainId, ExtractRule, FetchableUrl, Object, RuleKind, UriId};
use rssa_core::plugin::{Batch, PipeCtx, Stage};
use rssa_store::Store;

fn regex_rule(field: &str, pattern: &str) -> ExtractRule {
    ExtractRule {
        field: Some(field.to_string()),
        kind: RuleKind::Regex,
        value: pattern.into(),
        priority: 10,
        validation: None,
        normalizer: None,
        rules: Vec::new(),
    }
}

fn ctx() -> PipeCtx {
    PipeCtx {
        http: rssa_plugins::http::build(&rssa_core::config::HttpConfig::default())
            .expect("a client"),
        cancel: tokio_util::sync::CancellationToken::new(),
    }
}

#[tokio::test]
async fn an_object_without_fetched_markup_is_left_alone() {
    let store = Store::memory().await.expect("a store");
    let url = url::Url::parse("https://example.com/feed.xml").expect("a url");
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
    store
        .uris()
        .set_extract_rules(
            &uri.id,
            &[regex_rule("author", r"By ([A-Z][a-z]+ [A-Z][a-z]+)")],
        )
        .await
        .expect("attaching a rule");

    let mut object = Object::empty("article");
    object.set_text("url", "https://example.com/story");
    object.set_text("author", "Jane Smith");
    // Prose, as an object's body is by the time a stage sees it — and it
    // happens to mention another name in the shape the rule matches.
    object.set_text("content", "A story. By Paul Adams the film was praised.");

    let mut batch = Batch::new(
        uuid::Uuid::nil(),
        UriId::new(uri.id.0.clone()),
        DomainId::new(uri.domain.0.clone()),
        vec![object],
    );
    let stage = rssa_plugins::stages::fields::Fields::new(store.clone());
    batch = stage.process(&ctx(), batch).await.expect("the stage runs");
    assert_eq!(
        batch.objects[0].text("author"),
        Some("Jane Smith"),
        "no fetched page, so the rules did not run against the prose"
    );

    // With a fetched page on the batch, the same rule applies to it.
    let mut object = Object::empty("article");
    object.set_text("url", "https://example.com/story");
    let mut batch = Batch::new(
        uuid::Uuid::nil(),
        UriId::new(uri.id.0.clone()),
        DomainId::new(uri.domain.0.clone()),
        vec![object],
    );
    batch.markup.insert(
        "https://example.com/story".into(),
        "<html><body><p class=\"byline\">By Paul Adams</p></body></html>".into(),
    );
    let batch = stage.process(&ctx(), batch).await.expect("the stage runs");
    assert_eq!(
        batch.objects[0].text("author"),
        Some("Paul Adams"),
        "a page `extract` fetched is exactly what the stage is for"
    );
}

#[tokio::test]
async fn a_rule_on_the_fetched_page_cannot_change_the_url_the_key_was_made_from() {
    // Identity was settled at extraction. A canonical-URL rule running on
    // the fetched page cannot re-key the object, so rewriting `url` only
    // moved the AMP-versus-canonical duplication one stage later — and
    // un-filed the markup, which is keyed by that URL.
    let store = Store::memory().await.expect("a store");
    let url = url::Url::parse("https://example.com/feed.xml").expect("a url");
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
    store
        .uris()
        .set_extract_rules(
            &uri.id,
            &[ExtractRule {
                field: Some("url".into()),
                kind: RuleKind::Attr,
                value: r#"link[rel="canonical"]@href"#.into(),
                priority: 10,
                validation: None,
                normalizer: None,
                rules: Vec::new(),
            }],
        )
        .await
        .expect("attaching a rule");

    let mut object = Object::empty("article");
    object.set_text("url", "https://example.com/amp/story");
    object.key = "the-key-made-from-the-amp-url".into();
    let mut batch = Batch::new(
        uuid::Uuid::nil(),
        UriId::new(uri.id.0.clone()),
        DomainId::new(uri.domain.0.clone()),
        vec![object],
    );
    batch.markup.insert(
        "https://example.com/amp/story".into(),
        r#"<html><head><link rel="canonical" href="https://example.com/story"></head></html>"#
            .into(),
    );
    let stage = rssa_plugins::stages::fields::Fields::new(store.clone());
    let batch = stage.process(&ctx(), batch).await.expect("the stage runs");
    assert_eq!(
        batch.objects[0].text("url"),
        Some("https://example.com/amp/story"),
        "the URL the key was made from stays"
    );
    assert!(!batch.objects[0].property_source.contains_key("url"));
}
