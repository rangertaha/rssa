//! Downloader tests against fixture documents, with no network.
//!
//! These exercise the real parsers through the real `Downloader` trait, using
//! the fake HTTP client, so a change to feed parsing is caught here rather than
//! at the first live fetch.

use rssa_core::model::{DomainId, MediaKind, Source, SourceId, SourceStatus};
use rssa_core::plugin::*;
use rssa_core::registry::Registry;
use rssa_plugins::http::FakeHttpClient;
use std::sync::Arc;
use url::Url;

const RSS: &str = include_str!("fixtures/rss2.xml");
const ATOM: &str = include_str!("fixtures/atom.xml");
const JSON_FEED: &str = include_str!("fixtures/jsonfeed.json");
const INDEX: &str = include_str!("fixtures/index.html");

fn source(url: &str) -> Source {
    Source {
        id: SourceId::new("s1"),
        domain: DomainId::new("d1"),
        parent: None,
        url: Url::parse(url).unwrap(),
        title: None,
        downloaders: vec![],
        schedules: vec![],
        config: Default::default(),
        extract_rules: Vec::new(),
        enabled: true,
        stored_status: SourceStatus::Ok,
        etag: None,
        last_modified: None,
        last_run: None,
        next_run: None,
        last_error: None,
        failure_count: 0,
        backoff_until: None,
        item_count: 0,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn registry() -> Registry {
    Registry::builder()
        .downloaders(rssa_plugins::downloaders::builtin())
        .build()
        .unwrap()
}

/// Run a downloader against a canned response.
async fn fetch(name: &str, http: FakeHttpClient, url: &str, cfg: toml::Value) -> Fetched {
    try_fetch(name, http, url, cfg)
        .await
        .expect("the fetch should succeed")
}

async fn try_fetch(
    name: &str,
    http: FakeHttpClient,
    url: &str,
    cfg: toml::Value,
) -> rssa_core::Result<Fetched> {
    let downloader = registry().downloader(name, &PluginConfig::new(cfg))?;
    let ctx = FetchCtx {
        // Wrapped, not substituted. A fake transport dropped straight in here
        // bypasses the redirect loop, the robots check and the header rules —
        // which is how a change that broke every feed in the system on its
        // second poll passed this suite. `respect_robots` is off for these,
        // since a canned client has no robots.txt; `try_fetch_polite` is the
        // one that turns it on.
        http: rssa_plugins::http::policed(Arc::new(http), &no_robots()),
        run_id: uuid::Uuid::new_v4(),
        cancel: Default::default(),
    };
    let src = source(url);
    let target = Target {
        source: &src,
        url: &src.url,
    };
    downloader.fetch(&ctx, &target).await
}

fn empty() -> toml::Value {
    toml::Value::Table(Default::default())
}

// ------------------------------------------------------------------ feed

#[tokio::test]
async fn rss_two_parses_into_items() {
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with(url, RSS, "application/rss+xml");
    let fetched = fetch("feed", http, url, empty()).await;

    assert_eq!(fetched.items.len(), 2);
    assert_eq!(fetched.title.as_deref(), Some("Example News"));

    let first = &fetched.items[0];
    // Entities are decoded by the parser, not left raw.
    assert_eq!(first.title.as_deref(), Some("Bitcoin & friends surge"));
    assert_eq!(first.guid.as_deref(), Some("post-1"));
    assert!(first.url.as_deref().unwrap().contains("/posts/btc"));
    assert!(first.published.is_some());
    assert!(first.summary.is_some());
    assert_eq!(first.categories, vec!["finance", "markets"]);

    // An enclosure becomes typed media.
    assert_eq!(first.media.len(), 1);
    assert_eq!(first.media[0].kind, MediaKind::Image);
    assert_eq!(first.media[0].length, Some(1024));
}

#[tokio::test]
async fn a_relative_link_is_resolved_against_the_feed_url() {
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with(url, RSS, "application/rss+xml");
    let fetched = fetch("feed", http, url, empty()).await;

    let second = &fetched.items[1];
    assert_eq!(
        second.url.as_deref(),
        Some("https://example.com/posts/second")
    );
}

#[tokio::test]
async fn atom_parses_including_its_full_content() {
    let url = "https://example.com/atom.xml";
    let http = FakeHttpClient::new().with(url, ATOM, "application/atom+xml");
    let fetched = fetch("feed", http, url, empty()).await;

    assert_eq!(fetched.items.len(), 1);
    let entry = &fetched.items[0];
    assert_eq!(entry.title.as_deref(), Some("Atom entry one"));
    assert_eq!(entry.author.as_deref(), Some("Grace Hopper"));
    assert_eq!(entry.summary.as_deref(), Some("A short summary."));
    assert!(entry.content.as_deref().unwrap().contains("The full body"));
    assert_eq!(entry.url.as_deref(), Some("https://example.com/atom/1"));
}

#[tokio::test]
async fn json_feed_parses() {
    let url = "https://example.com/feed.json";
    let http = FakeHttpClient::new().with(url, JSON_FEED, "application/feed+json");
    let fetched = fetch("feed", http, url, empty()).await;

    assert_eq!(fetched.items.len(), 1);
    assert_eq!(fetched.items[0].title.as_deref(), Some("JSON Feed entry"));
    assert_eq!(fetched.items[0].author.as_deref(), Some("Alan Turing"));
}

#[tokio::test]
async fn a_not_modified_response_yields_no_items_and_says_so() {
    // The steady state of a polled feed.
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with_not_modified(url);
    let fetched = fetch("feed", http, url, empty()).await;

    assert!(fetched.not_modified);
    assert!(fetched.items.is_empty());
}

#[tokio::test]
async fn pointing_the_feed_parser_at_a_page_reports_the_feeds_it_advertises() {
    // `rssa feed create https://example.com` is the commonest mistake. Rather
    // than only failing, the downloader points at what the page offers.
    let url = "https://example.com/";
    let http = FakeHttpClient::new().with(url, INDEX, "text/html; charset=utf-8");
    let fetched = fetch("feed", http, url, empty()).await;

    assert!(fetched.items.is_empty());
    let found: Vec<String> = fetched.discovered.iter().map(|u| u.to_string()).collect();
    assert!(
        found.contains(&"https://example.com/feed.xml".to_string()),
        "{found:?}"
    );
    assert!(
        found.contains(&"https://example.com/atom.xml".to_string()),
        "{found:?}"
    );
    // A rel=alternate that is not a feed must not be picked up.
    assert!(
        !found.iter().any(|u| u.contains("other-language")),
        "{found:?}"
    );
}

#[tokio::test]
async fn a_document_that_is_neither_a_feed_nor_html_is_an_error() {
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with(url, "not a feed at all", "text/plain");
    let err = try_fetch("feed", http, url, empty()).await.unwrap_err();
    assert!(err.to_string().contains("not a parseable feed"), "{err}");
}

#[tokio::test]
async fn max_items_caps_what_one_document_can_contribute() {
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with(url, RSS, "application/rss+xml");
    let cfg = toml::Value::Table(toml::map::Map::from_iter([(
        "max_items".to_string(),
        toml::Value::Integer(1),
    )]));
    let fetched = fetch("feed", http, url, cfg).await;
    assert_eq!(fetched.items.len(), 1);
}

#[tokio::test]
async fn max_age_days_drops_entries_older_than_the_cut_off() {
    // Dated relative to now, so the test does not depend on when it is run.
    let old = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc2822();
    let fresh = chrono::Utc::now().to_rfc2822();
    let body = format!(
        r#"<?xml version="1.0"?><rss version="2.0"><channel>
             <title>Ages</title><link>https://example.com/</link><description>d</description>
             <item><title>Ancient</title><link>https://example.com/old</link>
                   <guid>old</guid><pubDate>{old}</pubDate></item>
             <item><title>Recent</title><link>https://example.com/new</link>
                   <guid>new</guid><pubDate>{fresh}</pubDate></item>
           </channel></rss>"#
    );

    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with(url, body, "application/rss+xml");
    let cfg = toml::Value::Table(toml::map::Map::from_iter([(
        "max_age_days".to_string(),
        toml::Value::Integer(7),
    )]));

    let fetched = fetch("feed", http, url, cfg).await;
    assert_eq!(fetched.items.len(), 1, "only the recent entry survives");
    assert_eq!(fetched.items[0].title.as_deref(), Some("Recent"));
}

#[tokio::test]
async fn max_age_days_of_zero_keeps_everything() {
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with(url, RSS, "application/rss+xml");
    let fetched = fetch("feed", http, url, empty()).await;
    assert_eq!(fetched.items.len(), 2, "0 disables the cut-off");
}

#[tokio::test]
async fn the_feed_downloader_recognises_feed_shaped_urls() {
    let d = registry()
        .downloader("feed", &PluginConfig::empty())
        .unwrap();
    for good in [
        "https://example.com/feed.xml",
        "https://example.com/index.rss",
        "https://example.com/blog/feed",
        "https://example.com/rss/all.atom",
    ] {
        assert!(d.accepts(&Url::parse(good).unwrap(), None), "{good}");
    }
    assert!(!d.accepts(&Url::parse("https://example.com/about").unwrap(), None));
    // Content type alone is enough.
    assert!(d.accepts(
        &Url::parse("https://example.com/x").unwrap(),
        Some("application/rss+xml")
    ));
}

// ------------------------------------------------------------------ html

#[tokio::test]
async fn html_scrapes_articles_and_resolves_their_links() {
    let url = "https://example.com/";
    let http = FakeHttpClient::new().with(url, INDEX, "text/html");
    let fetched = fetch("html", http, url, empty()).await;

    assert_eq!(fetched.items.len(), 2, "the sidebar div is not an article");
    assert_eq!(
        fetched.items[0].title.as_deref(),
        Some("First scraped headline")
    );
    assert_eq!(
        fetched.items[0].url.as_deref(),
        Some("https://example.com/posts/one")
    );
    assert_eq!(
        fetched.items[1].url.as_deref(),
        Some("https://example.com/posts/two")
    );
    assert!(fetched.items[0]
        .summary
        .as_deref()
        .unwrap()
        .starts_with("The opening paragraph"));
    assert_eq!(fetched.title.as_deref(), Some("Example News — home"));
}

#[tokio::test]
async fn html_discovers_advertised_feeds_by_default() {
    let url = "https://example.com/";
    let http = FakeHttpClient::new().with(url, INDEX, "text/html");
    let fetched = fetch("html", http, url, empty()).await;

    let found: Vec<String> = fetched.discovered.iter().map(|u| u.to_string()).collect();
    assert!(
        found.contains(&"https://example.com/feed.xml".to_string()),
        "{found:?}"
    );
    // Link discovery is off by default: on a real site it is a crawl.
    assert!(!found.iter().any(|u| u.ends_with("/about")), "{found:?}");
}

#[tokio::test]
async fn html_link_discovery_stays_on_the_same_host_when_enabled() {
    let url = "https://example.com/";
    let http = FakeHttpClient::new().with(url, INDEX, "text/html");
    let cfg = toml::Value::Table(toml::map::Map::from_iter([(
        "discover_links".to_string(),
        toml::Value::Boolean(true),
    )]));
    let fetched = fetch("html", http, url, cfg).await;

    let found: Vec<String> = fetched.discovered.iter().map(|u| u.to_string()).collect();
    assert!(found.iter().any(|u| u.ends_with("/about")), "{found:?}");
    assert!(
        !found.iter().any(|u| u.contains("elsewhere.example.org")),
        "an off-site link must not be followed: {found:?}"
    );
}

#[tokio::test]
async fn html_selectors_are_configurable_per_source() {
    let url = "https://example.com/";
    let http = FakeHttpClient::new().with(url, INDEX, "text/html");
    let cfg = toml::Value::Table(toml::map::Map::from_iter([(
        "item_selector".to_string(),
        toml::Value::String("div.sidebar".into()),
    )]));
    let fetched = fetch("html", http, url, cfg).await;

    assert_eq!(
        fetched.items.len(),
        1,
        "the selector chooses what counts as an item"
    );
    assert_eq!(fetched.items[0].title.as_deref(), Some("Sidebar heading"));
    assert!(fetched.items[0]
        .content
        .as_deref()
        .unwrap()
        .contains("Sidebar junk"));
}

#[tokio::test]
async fn a_block_with_neither_a_title_nor_a_link_is_not_an_article() {
    // Otherwise every wrapper div on the page becomes an empty item.
    let url = "https://example.com/";
    let http = FakeHttpClient::new().with(url, INDEX, "text/html");
    let cfg = toml::Value::Table(toml::map::Map::from_iter([(
        "item_selector".to_string(),
        toml::Value::String("div.empty-block".into()),
    )]));
    let fetched = fetch("html", http, url, cfg).await;
    assert!(fetched.items.is_empty());
}

#[tokio::test]
async fn an_unparseable_selector_yields_no_items_rather_than_panicking() {
    let url = "https://example.com/";
    let http = FakeHttpClient::new().with(url, INDEX, "text/html");
    let cfg = toml::Value::Table(toml::map::Map::from_iter([(
        "item_selector".to_string(),
        toml::Value::String(">>> not a selector".into()),
    )]));
    let fetched = fetch("html", http, url, cfg).await;
    assert!(fetched.items.is_empty());
}

// --------------------------------------------------------------- jsonapi

#[tokio::test]
async fn jsonapi_reads_a_mapped_payload_over_http() {
    let url = "https://api.example.com/news";
    let body = r#"{"articles":[
        {"id":"1","title":"Mapped","url":"https://example.com/1","publishedAt":"2026-09-04T09:00:00Z"}
    ]}"#;
    let http = FakeHttpClient::new().with(url, body, "application/json");
    let cfg = toml::Value::Table(toml::map::Map::from_iter([(
        "items_path".to_string(),
        toml::Value::String("articles".into()),
    )]));
    let fetched = fetch("jsonapi", http, url, cfg).await;

    assert_eq!(fetched.items.len(), 1);
    assert_eq!(fetched.items[0].title.as_deref(), Some("Mapped"));
    assert!(fetched.items[0].published.is_some());
}

#[tokio::test]
async fn jsonapi_sends_the_configured_headers() {
    // `headers` was accepted, validated and stored, but never reached the
    // request — so an endpoint needing an API key answered 401 and rssa
    // reported it as a plugin error rather than as the dropped header it was.
    let url = "https://api.example.com/news";
    let http = Arc::new(FakeHttpClient::new().with(url, r#"{"articles":[]}"#, "application/json"));

    let cfg = toml::Value::Table(toml::map::Map::from_iter([
        (
            "items_path".to_string(),
            toml::Value::String("articles".into()),
        ),
        (
            "headers".to_string(),
            toml::Value::Table(toml::map::Map::from_iter([
                (
                    "X-Api-Key".to_string(),
                    toml::Value::String("PLACEHOLDER-NOT-A-REAL-KEY".into()),
                ),
                (
                    "Authorization".to_string(),
                    toml::Value::String("Bearer PLACEHOLDER".into()),
                ),
            ])),
        ),
    ]));

    let downloader = registry()
        .downloader("jsonapi", &PluginConfig::new(cfg))
        .unwrap();
    let ctx = FetchCtx {
        http: http.clone(),
        run_id: uuid::Uuid::new_v4(),
        cancel: Default::default(),
    };
    let src = source(url);
    let target = Target {
        source: &src,
        url: &src.url,
    };
    downloader.fetch(&ctx, &target).await.unwrap();

    let requests = http.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0].1;
    assert_eq!(
        sent.headers.get("X-Api-Key").map(String::as_str),
        Some("PLACEHOLDER-NOT-A-REAL-KEY")
    );
    assert_eq!(
        sent.headers.get("Authorization").map(String::as_str),
        Some("Bearer PLACEHOLDER")
    );
    // The conditional-request handling is untouched by them.
    assert_eq!(sent.accept.as_deref(), Some("application/json"));
}

#[tokio::test]
async fn jsonapi_reports_invalid_json_clearly() {
    let url = "https://api.example.com/news";
    let http = FakeHttpClient::new().with(url, "{ not json", "application/json");
    let err = try_fetch("jsonapi", http, url, empty()).await.unwrap_err();
    assert!(err.to_string().contains("invalid JSON"), "{err}");
}

// ------------------------------------------------------------- transport

#[tokio::test]
async fn a_url_with_no_canned_response_is_a_plugin_error() {
    let http = FakeHttpClient::new();
    let err = try_fetch("feed", http, "https://example.com/missing.xml", empty())
        .await
        .unwrap_err();
    // Not transient: a fake client failing to find a route is a test mistake,
    // not a network blip.
    assert!(!err.is_transient(), "{err}");
}

// --------------------------------------------------------------- robots.txt

/// The engine's HTTP settings with robots.txt off, for the canned transport.
fn no_robots() -> rssa_core::config::HttpConfig {
    rssa_core::config::HttpConfig {
        respect_robots: false,
        ..Default::default()
    }
}

/// Fetch through the robots-aware wrapper, as the engine does.
async fn try_fetch_polite(
    name: &str,
    http: FakeHttpClient,
    url: &str,
) -> rssa_core::Result<Fetched> {
    let downloader = registry().downloader(name, &PluginConfig::empty())?;
    let polite =
        rssa_plugins::http::policed(Arc::new(http), &rssa_core::config::HttpConfig::default());
    let ctx = FetchCtx {
        http: polite,
        run_id: uuid::Uuid::new_v4(),
        cancel: Default::default(),
    };
    let src = source(url);
    let target = Target {
        source: &src,
        url: &src.url,
    };
    downloader.fetch(&ctx, &target).await
}

#[tokio::test]
async fn a_disallowed_feed_is_not_fetched() {
    let url = "https://example.com/private/feed.xml";
    let http = FakeHttpClient::new()
        .with(
            "https://example.com/robots.txt",
            "User-agent: *\nDisallow: /private\n",
            "text/plain",
        )
        .with(url, RSS, "application/rss+xml");

    let err = try_fetch_polite("feed", http, url).await.unwrap_err();
    assert!(err.to_string().contains("robots.txt"), "{err}");
    // The message should say how to override it.
    assert!(err.to_string().contains("respect_robots"), "{err}");
}

#[tokio::test]
async fn an_allowed_feed_is_fetched_normally_through_the_wrapper() {
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new()
        .with(
            "https://example.com/robots.txt",
            "User-agent: *\nDisallow: /private\n",
            "text/plain",
        )
        .with(url, RSS, "application/rss+xml");

    let fetched = try_fetch_polite("feed", http, url).await.unwrap();
    assert_eq!(fetched.items.len(), 2);
}

#[tokio::test]
async fn a_host_with_no_robots_txt_is_fetched() {
    // The overwhelmingly common case: no file means no rules.
    let url = "https://example.com/feed.xml";
    let http = FakeHttpClient::new().with(url, RSS, "application/rss+xml");
    let fetched = try_fetch_polite("feed", http, url).await.unwrap();
    assert_eq!(fetched.items.len(), 2);
}

// --- language: the ISO 639-1 to 639-3 table ---------------------------------

#[test]
fn the_language_code_table_has_no_wrong_or_duplicated_mappings() {
    use rssa_plugins::stages::language::to_iso_639_3;

    // `tg` is Tajik (tgk). It was mapped to `tgl` — Tagalog — which `tl`
    // already covers, so `only = ["tg"]` kept precisely the wrong language and
    // dropped everything else, silently.
    assert_eq!(to_iso_639_3("tg"), "tgk", "tg is Tajik");
    assert_eq!(to_iso_639_3("tl"), "tgl", "tl is Tagalog");
    assert_ne!(
        to_iso_639_3("tg"),
        to_iso_639_3("tl"),
        "two different languages must not share a code"
    );

    // Spot-check a few that must not drift.
    assert_eq!(to_iso_639_3("en"), "eng");
    assert_eq!(to_iso_639_3("de"), "deu");
    // An unknown code is passed through, so a typo filters nothing rather than
    // everything.
    assert_eq!(to_iso_639_3("zz"), "zz");
}

#[tokio::test]
async fn a_redirect_into_a_disallowed_path_is_refused() {
    // robots.txt used to be checked only against the URL the caller named,
    // while the client underneath followed up to five redirects on its own. A
    // feed at an allowed path that 302s to a disallowed one was therefore
    // fetched, parsed and stored — on every poll, with `respect_robots` on and
    // reporting itself obeyed. A policy that sees only the first hop is not a
    // policy.
    let http = FakeHttpClient::new()
        .with(
            "https://example.com/robots.txt",
            "User-agent: *\nDisallow: /private\n",
            "text/plain",
        )
        .redirecting(
            "https://example.com/feed.xml",
            "https://example.com/private/feed.xml",
        )
        .with(
            "https://example.com/private/feed.xml",
            RSS,
            "application/rss+xml",
        );

    let err = try_fetch_polite("feed", http, "https://example.com/feed.xml")
        .await
        .expect_err("the redirect target is disallowed");
    assert!(
        err.to_string().contains("private"),
        "the error must name the hop that was refused, not the one asked for: {err}"
    );
}

#[tokio::test]
async fn plugin_headers_do_not_follow_a_redirect_to_another_host() {
    // `jsonapi` documents its `headers` table as the place to put an API key.
    // reqwest strips only the `Authorization` family across origins, so
    // following redirects internally sent that key to whatever host the
    // endpoint named.
    use rssa_core::plugin::{HttpClient, HttpRequest};

    let http = Arc::new(
        FakeHttpClient::new()
            .redirecting("https://example.com/api", "https://elsewhere.example/api")
            .with("https://elsewhere.example/api", "[]", "application/json"),
    );
    let client = rssa_plugins::http::PolicedClient::new(http.clone(), 5);

    let mut request = HttpRequest::default();
    request.headers.insert("X-Api-Key".into(), "s3cret".into());

    client
        .get(
            &url::Url::parse("https://example.com/api").unwrap(),
            request,
        )
        .await
        .expect("the redirect is followed");

    let requests = http.requests();
    assert_eq!(requests.len(), 2, "one hop, then the target");
    assert!(
        requests[0].1.headers.contains_key("X-Api-Key"),
        "the key goes to the host the operator named"
    );
    assert!(
        requests[1].1.headers.is_empty(),
        "and not to the one that host redirected to: {:?}",
        requests[1].1.headers
    );
}

#[tokio::test]
async fn a_guid_feed_rs_invented_is_not_passed_on_as_the_publishers() {
    // `prefer_guid` exists for publishers who rewrite URLs and keep guids
    // stable. feed-rs fills `Entry::id` regardless, and when the entry carries
    // no `<guid>` it hashes the link AND THE TITLE — so that "guid" changes the
    // moment a headline is edited, the item fingerprints differently, `dedupe`
    // finds no match, and the article is stored again. On every edit. For ever.
    const NO_GUID: &str = r#"<?xml version="1.0"?>
        <rss version="2.0"><channel>
          <title>Example</title><link>https://example.com</link>
          <item>
            <title>Fed holds rates</title>
            <link>https://example.com/a</link>
          </item>
        </channel></rss>"#;

    const WITH_GUID: &str = r#"<?xml version="1.0"?>
        <rss version="2.0"><channel>
          <title>Example</title><link>https://example.com</link>
          <item>
            <title>Fed holds rates</title>
            <link>https://example.com/a</link>
            <guid isPermaLink="false">tag:example.com,2026:post-1</guid>
          </item>
        </channel></rss>"#;

    let invented = try_fetch(
        "feed",
        FakeHttpClient::new().with(
            "https://example.com/feed.xml",
            NO_GUID,
            "application/rss+xml",
        ),
        "https://example.com/feed.xml",
        toml::Value::Table(Default::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        invented.items[0].guid, None,
        "an id the parser made up must not reach the fingerprint stage as if \
         the publisher had supplied it"
    );

    let real = try_fetch(
        "feed",
        FakeHttpClient::new().with(
            "https://example.com/feed.xml",
            WITH_GUID,
            "application/rss+xml",
        ),
        "https://example.com/feed.xml",
        toml::Value::Table(Default::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        real.items[0].guid.as_deref(),
        Some("tag:example.com,2026:post-1"),
        "and a real one still comes through"
    );
}

#[tokio::test]
async fn a_not_modified_response_is_not_mistaken_for_a_redirect() {
    // 304 is a 3xx and is emphatically not a redirect — it is the documented
    // steady state of a polled feed, the whole point of sending a validator. A
    // `300..400` check in the hop loop swallowed it: the loop took `final_url`,
    // which for a 304 is the URL just requested, re-sent the identical
    // conditional request, and after `max_redirects` rounds failed the run with
    // a permanent error. Every feed that had ever been fetched once broke on
    // its next unchanged poll, after hammering the publisher six times.
    use rssa_core::plugin::{HttpClient, HttpRequest};

    let http = Arc::new(FakeHttpClient::new().with_not_modified("https://example.com/feed.xml"));
    let client = rssa_plugins::http::PolicedClient::new(http.clone(), 5);

    let response = client
        .get(
            &url::Url::parse("https://example.com/feed.xml").unwrap(),
            HttpRequest {
                etag: Some("\"abc\"".into()),
                ..Default::default()
            },
        )
        .await
        .expect("an unchanged feed is the normal case, not a failure");

    assert!(response.is_not_modified(), "status was {}", response.status);
    assert_eq!(
        http.request_count("https://example.com/feed.xml"),
        1,
        "and it costs exactly one request, not one per allowed redirect"
    );
}

#[tokio::test]
async fn a_redirecting_robots_txt_is_still_followed_and_honoured() {
    // `https://example.com/robots.txt` redirecting to the `www.` host is close
    // to universal. The robots fetcher used to get the bare transport, which
    // does not follow redirects, so it read the 301 as "the host answered and
    // has no rules" — cached for the full six hours as allow-everything. A host
    // whose file says `Disallow: /` was then crawled with `respect_robots` on
    // and reporting itself obeyed.
    let http = FakeHttpClient::new()
        .redirecting(
            "https://example.com/robots.txt",
            "https://www.example.com/robots.txt",
        )
        .with(
            "https://www.example.com/robots.txt",
            "User-agent: *\nDisallow: /\n",
            "text/plain",
        )
        .with("https://example.com/feed.xml", RSS, "application/rss+xml");

    let err = try_fetch_polite("feed", http, "https://example.com/feed.xml")
        .await
        .expect_err("the host forbids everything, via a redirected robots.txt");
    assert!(
        err.to_string().contains("robots"),
        "the refusal must name robots.txt rather than looking like a fetch \
         failure: {err}"
    );
}

#[tokio::test]
async fn a_page_advertising_a_flood_of_feeds_does_not_pin_a_worker_thread() {
    // Discovery de-duplicated with a linear `contains` over an uncapped Vec, so
    // the loop was quadratic in the number of `<link rel=alternate>` elements a
    // publisher chose to emit — and it is synchronous, with no await point, so
    // the fetch timeout around it cannot interrupt it. A page under the 16 MiB
    // body limit can carry hundreds of thousands of them; a few such sources
    // pin every tokio worker and the daemon stops.
    let mut page = String::from("<html><head>");
    for i in 0..40_000 {
        page.push_str(&format!(
            "<link rel=\"alternate\" type=\"application/rss+xml\" href=\"/f{i}.xml\">"
        ));
    }
    page.push_str("</head><body></body></html>");

    let http = FakeHttpClient::new().with("https://example.com/", &page[..], "text/html");

    let started = std::time::Instant::now();
    let fetched = try_fetch(
        "feed",
        http,
        "https://example.com/",
        toml::Value::Table(Default::default()),
    )
    .await
    .expect("an HTML page falls back to discovery");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "40k advertised feeds took {:?}; the de-duplication must not be \
         quadratic",
        started.elapsed()
    );
    assert!(
        fetched.discovered.len() <= 1_000,
        "and the result is capped: {}",
        fetched.discovered.len()
    );
}

#[tokio::test]
async fn a_documents_base_href_governs_its_relative_links() {
    // HTML has had `<base href>` since 1993 and CMSs emit it. Resolving against
    // the request URL instead sent every scraped link to the wrong path — and
    // those links are fingerprinted and stored as real articles, then, with
    // discovery on, registered as child sources that 404 on every poll.
    const PAGE: &str = r#"<html><head>
        <base href="https://example.com/">
        <link rel="alternate" type="application/rss+xml" href="feed.xml">
      </head><body>
        <article><h2><a href="story-1">One</a></h2></article>
      </body></html>"#;

    let http = FakeHttpClient::new().with("https://example.com/news/index.html", PAGE, "text/html");
    let mut cfg = toml::value::Table::new();
    cfg.insert(
        "item_selector".into(),
        toml::Value::String("article".into()),
    );
    cfg.insert("title_selector".into(), toml::Value::String("h2 a".into()));
    cfg.insert("link_selector".into(), toml::Value::String("h2 a".into()));
    cfg.insert("discover_links".into(), toml::Value::Boolean(true));

    let fetched = try_fetch(
        "html",
        http,
        "https://example.com/news/index.html",
        toml::Value::Table(cfg),
    )
    .await
    .unwrap();

    assert_eq!(
        fetched.items[0].url.as_deref(),
        Some("https://example.com/story-1"),
        "the page says its base is `/`, not `/news/`"
    );
}

#[tokio::test]
async fn feed_discovery_honours_base_href_too() {
    const PAGE: &str = r#"<html><head>
        <base href="https://example.com/">
        <link rel="alternate" type="application/rss+xml" href="feed.xml">
      </head><body></body></html>"#;

    let http = FakeHttpClient::new().with("https://example.com/news/index.html", PAGE, "text/html");
    let fetched = try_fetch(
        "feed",
        http,
        "https://example.com/news/index.html",
        toml::Value::Table(Default::default()),
    )
    .await
    .expect("an HTML page falls back to discovery");

    assert_eq!(
        fetched.discovered.first().map(|u| u.as_str()),
        Some("https://example.com/feed.xml"),
        "an advertised feed discovered at the wrong path fails on every poll"
    );
}

#[tokio::test]
async fn a_relative_base_href_is_applied_once_not_twice() {
    // The scraper resolves the base and then hands the resolved URL to feed
    // discovery, which resolved it again — so `<base href="blog/">` produced
    // `/blog/blog/feed.xml`, registered as a permanent child source that 404s
    // on every poll. That is the exact harm honouring `<base>` was meant to
    // remove. Both of the first base-href tests used an ABSOLUTE base, which is
    // idempotent under double application and so could not see it.
    const PAGE: &str = r#"<html><head>
        <base href="blog/">
        <link rel="alternate" type="application/rss+xml" href="feed.xml">
      </head><body>
        <article><h2><a href="story-1">One</a></h2></article>
      </body></html>"#;

    let http = FakeHttpClient::new().with("https://site.example/index.html", PAGE, "text/html");
    let mut cfg = toml::value::Table::new();
    cfg.insert(
        "item_selector".into(),
        toml::Value::String("article".into()),
    );
    cfg.insert("title_selector".into(), toml::Value::String("h2 a".into()));
    cfg.insert("link_selector".into(), toml::Value::String("h2 a".into()));
    cfg.insert("discover_feeds".into(), toml::Value::Boolean(true));

    let fetched = try_fetch(
        "html",
        http,
        "https://site.example/index.html",
        toml::Value::Table(cfg),
    )
    .await
    .unwrap();

    assert_eq!(
        fetched.items[0].url.as_deref(),
        Some("https://site.example/blog/story-1")
    );
    assert_eq!(
        fetched.discovered.first().map(|u| u.as_str()),
        Some("https://site.example/blog/feed.xml"),
        "the base is relative and must be applied once"
    );
}

#[tokio::test]
async fn a_page_cannot_point_link_discovery_at_another_host() {
    // `<base href>` is page-controlled, and the same-host guard used to compare
    // against it — so a `<base href="http://10.0.0.5:8080/">` made every
    // relative link on the page pass, and each was registered as a child source
    // polled for ever. The guard belongs against the URL we asked for.
    const PAGE: &str = r#"<html><head><base href="http://10.0.0.5:8080/"></head>
      <body><a href="admin">x</a><a href="/other">y</a></body></html>"#;

    let http = FakeHttpClient::new().with("https://site.example/index.html", PAGE, "text/html");
    let mut cfg = toml::value::Table::new();
    cfg.insert(
        "item_selector".into(),
        toml::Value::String("article".into()),
    );
    cfg.insert("discover_links".into(), toml::Value::Boolean(true));

    let fetched = try_fetch(
        "html",
        http,
        "https://site.example/index.html",
        toml::Value::Table(cfg),
    )
    .await
    .unwrap();

    assert!(
        fetched.discovered.is_empty(),
        "a page must not choose which host rssa talks to: {:?}",
        fetched.discovered
    );
}
