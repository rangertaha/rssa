//! The shared HTTP response cache.
//!
//! Every test here counts **requests that reached the transport**, because that
//! is the only thing a cache is for. A cache that stores diligently and never
//! serves a hit passes any test that only checks the returned bytes — the
//! bodies are identical either way. What differs is how many times the
//! publisher was asked.

use rssa_core::config::{HttpCacheConfig, HttpConfig};
use rssa_core::plugin::{HttpClientRef, HttpRequest, HttpResponse};
use rssa_plugins::http::{policed, FakeHttpClient};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

const PAGE: &str = "https://example.com/story";

fn config(cache: HttpCacheConfig) -> HttpConfig {
    HttpConfig {
        // The policy layer is not what these tests are about, and a robots
        // lookup would be a second request that muddies every count.
        respect_robots: false,
        cache,
        ..Default::default()
    }
}

fn caching(fake: Arc<FakeHttpClient>, cache: HttpCacheConfig) -> HttpClientRef {
    policed(fake as HttpClientRef, &config(cache))
}

async fn get(client: &HttpClientRef, url: &str) -> HttpResponse {
    client
        .get(&Url::parse(url).expect("a url"), HttpRequest::default())
        .await
        .expect("the fake always answers")
}

#[tokio::test]
async fn a_page_fetched_twice_is_requested_once() {
    let fake = Arc::new(FakeHttpClient::new().with(PAGE, "<h1>one</h1>", "text/html"));
    let client = caching(fake.clone(), HttpCacheConfig::default());

    let first = get(&client, PAGE).await;
    let second = get(&client, PAGE).await;

    assert_eq!(first.body, second.body, "a hit must return what was stored");
    assert_eq!(
        fake.request_count(PAGE),
        1,
        "the second fetch must not reach the network. This is the whole point: \
         a crawl reaches the same article from the front page, a section index \
         and a tag page, and an hourly crawl reaches yesterday's articles every \
         hour."
    );
}

#[tokio::test]
async fn a_caller_with_its_own_validators_always_reaches_the_server() {
    let fake = Arc::new(FakeHttpClient::new().with(PAGE, "<h1>one</h1>", "text/html"));
    let client = caching(fake.clone(), HttpCacheConfig::default());

    // Warm the cache with an unconditional fetch.
    get(&client, PAGE).await;

    // A scheduled feed poll carries the ETag from its own `source` row. Its
    // 304 means "this URI has not changed, skip the batch" — a meaning the
    // cache does not share and must not intercept.
    let conditional = HttpRequest {
        etag: Some("\"from-the-source-row\"".into()),
        ..Default::default()
    };
    client
        .get(&Url::parse(PAGE).unwrap(), conditional)
        .await
        .expect("answered");

    assert_eq!(
        fake.request_count(PAGE),
        2,
        "a caller running its own conditional request must not be served from \
         cache — it is asking the server on purpose"
    );
}

#[tokio::test]
async fn a_stale_entry_is_revalidated_and_a_304_returns_the_stored_body() {
    let fake =
        Arc::new(FakeHttpClient::new().with_etag(PAGE, "<h1>one</h1>", "text/html", "\"v1\""));
    // Nothing is ever fresh, so every visit must revalidate.
    let cache = HttpCacheConfig {
        min_refetch: Duration::ZERO,
        ..Default::default()
    };
    let client = caching(fake.clone(), cache);

    let first = get(&client, PAGE).await;
    assert_eq!(fake.request_count(PAGE), 1);
    assert_eq!(first.status, 200);

    let second = get(&client, PAGE).await;

    assert_eq!(
        fake.request_count(PAGE),
        2,
        "a stale entry must be revalidated, not served blind"
    );
    assert_eq!(
        second.body, first.body,
        "the origin answered 304 with no body, so the stored one must be \
         returned in its place"
    );
    assert_ne!(
        second.status, 304,
        "the caller did not ask a conditional question, so it must not be given \
         a conditional answer — a downloader reads 304 as \"my source is \
         unchanged\" and skips the whole batch"
    );
}

#[tokio::test]
async fn two_urls_are_two_entries() {
    let other = "https://example.com/other";
    let fake = Arc::new(
        FakeHttpClient::new()
            .with(PAGE, "<h1>one</h1>", "text/html")
            .with(other, "<h1>two</h1>", "text/html"),
    );
    let client = caching(fake.clone(), HttpCacheConfig::default());

    let a = get(&client, PAGE).await;
    let b = get(&client, other).await;

    assert_ne!(
        a.body, b.body,
        "two URLs must not share an entry — serving one page's content for \
         another's URL is the failure this key exists to prevent"
    );
    assert_eq!(fake.request_count(PAGE), 1);
    assert_eq!(fake.request_count(other), 1);
}

#[tokio::test]
async fn a_fragment_does_not_make_a_second_entry() {
    let fake = Arc::new(FakeHttpClient::new().with(PAGE, "<h1>one</h1>", "text/html"));
    let client = caching(fake.clone(), HttpCacheConfig::default());

    get(&client, PAGE).await;
    get(&client, &format!("{PAGE}#comments")).await;

    assert_eq!(
        fake.request_count(PAGE),
        1,
        "a fragment never reaches the server, so two URLs differing only by one \
         are the same request — and index pages link the same article with and \
         without anchors constantly"
    );
}

#[tokio::test]
async fn turning_the_cache_off_turns_it_off() {
    let fake = Arc::new(FakeHttpClient::new().with(PAGE, "<h1>one</h1>", "text/html"));
    let cache = HttpCacheConfig {
        enabled: false,
        ..Default::default()
    };
    let client = caching(fake.clone(), cache);

    get(&client, PAGE).await;
    get(&client, PAGE).await;

    assert_eq!(
        fake.request_count(PAGE),
        2,
        "`enabled = false` must mean no caching at all, not a smaller cache"
    );
}

#[tokio::test]
async fn a_body_over_the_limit_is_returned_but_not_stored() {
    let big = "x".repeat(4096);
    let fake = Arc::new(FakeHttpClient::new().with(PAGE, big.as_str(), "text/html"));
    let cache = HttpCacheConfig {
        max_body_bytes: 1024,
        ..Default::default()
    };
    let client = caching(fake.clone(), cache);

    let first = get(&client, PAGE).await;
    assert_eq!(
        first.body.len(),
        big.len(),
        "the caller still gets the page"
    );

    get(&client, PAGE).await;
    assert_eq!(
        fake.request_count(PAGE),
        2,
        "an oversized body must be fetched every time rather than stored — one \
         enormous page must not be able to evict the whole cache to hold itself"
    );
}

/// A scratch directory for the disk tier, removed when the guard drops.
///
/// Hand-rolled rather than a dependency: one test wants one directory, and the
/// workspace does not otherwise carry `tempfile`.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rssa-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        Self(dir)
    }

    /// Files the disk tier has written.
    fn entries(&self) -> usize {
        std::fs::read_dir(&self.0)
            .expect("the scratch directory still exists")
            .count()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn no_store_keeps_a_page_out_of_both_tiers() {
    // The caller this is for is `deep-crawl`: it walks an archive once, keeps
    // the bytes in its own corpus directory, and never asks for a URL twice.
    // Caching for it cannot produce a hit — it can only write the archive a
    // second time and evict what the engine's polls would have reused.
    let scratch = Scratch::new("no-store");
    let fake = Arc::new(FakeHttpClient::new().with(PAGE, "<h1>one</h1>", "text/html"));
    let client = caching(
        fake.clone(),
        HttpCacheConfig {
            dir: Some(scratch.0.clone()),
            ..Default::default()
        },
    );

    let url = Url::parse(PAGE).expect("a url");
    let request = || HttpRequest {
        no_store: true,
        ..HttpRequest::default()
    };
    for _ in 0..3 {
        client.get(&url, request()).await.expect("the fake answers");
    }

    assert_eq!(
        scratch.entries(),
        0,
        "`no_store` must reach the disk tier no more than it reaches the \
         memory one. A deep crawl of ten thousand pages writing a second copy \
         here is the defect this exists to prevent."
    );
    assert_eq!(
        fake.request_count(PAGE),
        3,
        "`no_store` must not be served from the cache either — a caller that \
         declines to store also declines to read"
    );

    // And the memory tier, which is only observable through the transport: an
    // ordinary caller must still find nothing stored.
    let plain = get(&client, PAGE).await;
    assert_eq!(plain.status, 200);
    assert_eq!(
        fake.request_count(PAGE),
        4,
        "the three `no_store` fetches must have left nothing in memory for an \
         ordinary caller to hit"
    );
}
