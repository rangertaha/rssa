//! Tests for the `extract` stage.

use rssa_core::model::{DomainId, Item, SourceId};
use rssa_core::plugin::*;
use rssa_plugins::http::FakeHttpClient;
use rssa_plugins::stages::extract::{Extract, ExtractOptions};
use std::sync::Arc;

const ARTICLE: &str = r#"
<!doctype html>
<html><head><title>A story</title><style>.x{color:red}</style></head>
<body>
  <nav>Home About Contact Subscribe Login Register Search Archive</nav>
  <header>Masthead and a great deal of navigational chrome that is not the article</header>
  <article>
    <h1>The headline</h1>
    <p>The first paragraph of the real article, which carries the actual reporting and
       goes on for long enough to be recognisably a body rather than a teaser.</p>
    <p>A second paragraph continuing the story with further detail, quotes and context,
       so that the extracted text comfortably clears the minimum length threshold.</p>
    <script>console.log("tracking pixel");</script>
    <aside class="related">Related stories you might also enjoy reading next</aside>
  </article>
  <footer>Copyright and yet more chrome</footer>
</body></html>
"#;

fn item(url: &str, content: Option<&str>) -> Item {
    Item {
        id: None,
        source: SourceId::new("s1"),
        domain: DomainId::new("d1"),
        url: url.to_string(),
        guid: None,
        fingerprint: "fp".into(),
        title: "The headline".into(),
        summary: Some("A teaser".into()),
        content: content.map(str::to_owned),
        author: None,
        lang: None,
        published_at: None,
        fetched_at: chrono::Utc::now(),
        categories: vec![],
        topics: vec![],
        media: vec![],
        provenance: vec!["feed".into()],
        read: false,
        starred: false,
        extra: Default::default(),
    }
}

fn ctx(http: FakeHttpClient) -> PipeCtx {
    PipeCtx {
        http: Arc::new(http),
        topics: Arc::new(Vec::new()),
        cancel: Default::default(),
    }
}

fn batch(items: Vec<Item>) -> Batch {
    Batch::new(uuid::Uuid::new_v4(), SourceId::new("s1"), items)
}

#[test]
fn the_article_body_is_extracted_and_the_chrome_is_not() {
    let stage = Extract::new(ExtractOptions::default());
    let body = stage.extract(ARTICLE).expect("a body should be found");

    assert!(body.contains("The first paragraph of the real article"));
    assert!(body.contains("A second paragraph"));

    // Everything outside the article, and the noise inside it, is dropped.
    for noise in [
        "Masthead",
        "Copyright",
        "tracking pixel",
        "Related stories",
        "Home About",
    ] {
        assert!(
            !body.contains(noise),
            "`{noise}` should not be in the body:\n{body}"
        );
    }
}

#[test]
fn a_page_with_no_recognisable_body_yields_nothing_rather_than_chrome() {
    let stage = Extract::new(ExtractOptions::default());
    let thin = "<html><body><nav>Just navigation</nav><div>tiny</div></body></html>";
    assert_eq!(stage.extract(thin), None);
}

#[test]
fn extraction_is_capped() {
    let stage = Extract::new(ExtractOptions {
        max_chars: 100,
        ..Default::default()
    });
    let body = stage.extract(ARTICLE).expect("a body");
    assert!(body.chars().count() <= 100);
}

#[tokio::test]
async fn a_truncated_item_gets_its_body_fetched() {
    let url = "https://example.com/story";
    let http = FakeHttpClient::new().with(url, ARTICLE, "text/html");
    let stage = Extract::new(ExtractOptions::default());

    let out = stage
        .process(&ctx(http), batch(vec![item(url, Some("Truncated…"))]))
        .await
        .unwrap();

    let content = out.items[0].content.as_deref().unwrap();
    assert!(
        content.contains("The first paragraph"),
        "the body should be replaced: {content}"
    );
}

#[tokio::test]
async fn an_item_that_already_has_a_full_body_is_not_fetched() {
    // No canned response: if the stage tried to fetch, it would get nothing and
    // we would see the content cleared or replaced.
    let full = "x".repeat(2000);
    let stage = Extract::new(ExtractOptions::default());

    let out = stage
        .process(
            &ctx(FakeHttpClient::new()),
            batch(vec![item("https://example.com/s", Some(&full))]),
        )
        .await
        .unwrap();

    assert_eq!(out.items[0].content.as_deref(), Some(full.as_str()));
}

#[tokio::test]
async fn a_failed_fetch_leaves_the_item_alone_rather_than_failing_the_batch() {
    // The article 404s. A missing body is a poorer item, not a broken run.
    let stage = Extract::new(ExtractOptions::default());
    let out = stage
        .process(
            &ctx(FakeHttpClient::new()),
            batch(vec![item("https://example.com/gone", Some("Teaser"))]),
        )
        .await
        .expect("the batch must survive a failed article fetch");

    assert_eq!(out.items.len(), 1);
    assert_eq!(out.items[0].content.as_deref(), Some("Teaser"));
}

#[tokio::test]
async fn an_item_with_no_url_is_skipped() {
    let stage = Extract::new(ExtractOptions::default());
    let out = stage
        .process(
            &ctx(FakeHttpClient::new()),
            batch(vec![item("", Some("Teaser"))]),
        )
        .await
        .unwrap();
    assert_eq!(out.items[0].content.as_deref(), Some("Teaser"));
}

#[tokio::test]
async fn a_whole_batch_is_extracted_concurrently() {
    let mut http = FakeHttpClient::new();
    let mut items = Vec::new();
    for i in 0..10 {
        let url = format!("https://example.com/story-{i}");
        http = http.with(&url, ARTICLE, "text/html");
        items.push(item(&url, Some("Teaser")));
    }

    let stage = Extract::new(ExtractOptions {
        concurrency: 4,
        ..Default::default()
    });
    let out = stage.process(&ctx(http), batch(items)).await.unwrap();

    assert_eq!(out.items.len(), 10);
    for item in &out.items {
        assert!(
            item.content
                .as_deref()
                .unwrap()
                .contains("The first paragraph"),
            "every item should have been extracted"
        );
    }
}

#[tokio::test]
async fn an_empty_batch_does_nothing() {
    let stage = Extract::new(ExtractOptions::default());
    let out = stage
        .process(&ctx(FakeHttpClient::new()), batch(vec![]))
        .await
        .unwrap();
    assert!(out.items.is_empty());
}

// --- normalize: an over-long tag must not spill into the text ---------------

#[test]
fn a_tag_with_a_very_long_attribute_is_stripped_not_emitted() {
    use rssa_plugins::stages::normalize::clean_text;

    // A base64 data: URI in an <img> is routine in newsletter-style feeds, and
    // longer than the tag window. Emitting it as prose put kilobytes of base64
    // into the summary and pushed the actual article out, because truncation
    // runs afterwards.
    let payload = "A".repeat(4000);
    let html =
        format!("<p>Real text.</p><img src=\"data:image/jpeg;base64,{payload}\"><p>More.</p>");

    let cleaned = clean_text(&html);
    assert!(cleaned.contains("Real text."), "{cleaned}");
    assert!(
        !cleaned.contains("base64"),
        "the tag body leaked into the text: {}",
        &cleaned[..cleaned.len().min(120)]
    );
    assert!(
        cleaned.len() < 200,
        "cleaned text should be short, got {}",
        cleaned.len()
    );
}

#[test]
fn a_bare_less_than_in_prose_is_still_kept() {
    use rssa_plugins::stages::normalize::clean_text;
    // The other half of the same judgement: `<3` is not a tag.
    assert_eq!(
        clean_text("<3 the new Rust release"),
        "<3 the new Rust release"
    );
}
