//! How many requests one publisher's server sees at once.
//!
//! # The defect this is written against
//!
//! The limit used to live in the download lane, as a semaphore around each
//! fetch job — and **one fetch job is not one request**. The `extract` stage
//! fetches the article behind every new object, so twenty objects from one feed
//! was twenty simultaneous requests to one server from inside a single job that
//! had taken a single permit. A redirect is another request; so is a
//! `robots.txt` lookup. All of them went straight past it.
//!
//! So the guarantee did not exist for most of what rssa sends, and nothing
//! reported that: the in-flight meter counts permits, so it read two while a
//! hundred connections were open.
//!
//! Every assertion here therefore counts **requests reaching the transport**,
//! which is the only place the truth is. A test that counted anything higher up
//! would be measuring the thing that was already right.

use rssa_core::config::HttpConfig;
use rssa_core::plugin::{HttpClient, HttpClientRef, HttpRequest, HttpResponse};
use rssa_core::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// A transport that records the HIGH-WATER MARK of concurrent requests.
///
/// Recording the peak rather than a running total is the point: a limiter that
/// allows everything through in sequence looks identical to one that allows
/// everything through at once, if you only count how many arrived.
struct Counting {
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    total: AtomicUsize,
    hold: Duration,
}

#[async_trait::async_trait]
impl HttpClient for Counting {
    async fn get(&self, url: &Url, _req: HttpRequest) -> Result<HttpResponse> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        self.total.fetch_add(1, Ordering::SeqCst);

        // Long enough that everything released early would overlap.
        tokio::time::sleep(self.hold).await;

        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(HttpResponse {
            status: 200,
            body: b"<rss/>".to_vec(),
            etag: None,
            last_modified: None,
            content_type: Some("application/rss+xml".into()),
            links: Vec::new(),
            final_url: url.clone(),
        })
    }
}

fn stack(limit: usize) -> (HttpClientRef, Arc<Counting>) {
    let counting = Arc::new(Counting {
        in_flight: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        total: AtomicUsize::new(0),
        hold: Duration::from_millis(40),
    });
    let transport: HttpClientRef = counting.clone();
    let client: HttpClientRef = Arc::new(rssa_plugins::politeness::PolitenessClient::new(
        transport, limit,
    ));
    (client, counting)
}

/// Fire `n` requests at once and wait for all of them.
async fn storm(client: &HttpClientRef, urls: &[&str]) {
    let mut set = tokio::task::JoinSet::new();
    for url in urls {
        let client = client.clone();
        let url = Url::parse(url).expect("a url");
        set.spawn(async move { client.get(&url, HttpRequest::default()).await });
    }
    while let Some(r) = set.join_next().await {
        r.expect("the task").expect("the request");
    }
}

#[tokio::test]
async fn twenty_requests_to_one_host_go_two_at_a_time() {
    // What the `extract` stage does to a feed of twenty new articles.
    let (client, counting) = stack(2);
    let urls: Vec<String> = (0..20)
        .map(|n| format!("https://example.com/article-{n}"))
        .collect();
    storm(
        &client,
        &urls.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;

    assert_eq!(
        counting.total.load(Ordering::SeqCst),
        20,
        "every request must still be made — this is a limiter, not a filter"
    );
    assert!(
        counting.peak.load(Ordering::SeqCst) <= 2,
        "twenty articles from one feed opened {} simultaneous connections to \
         one publisher. That is what the lane's per-JOB semaphore allowed, \
         because the whole `extract` stage ran inside one permit.",
        counting.peak.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn different_hosts_are_not_throttled_against_each_other() {
    // The other half. A limiter that serialised everything would also pass the
    // test above, and would make the crawler useless.
    let (client, counting) = stack(2);
    let urls: Vec<String> = (0..12)
        .map(|n| format!("https://host-{n}.example/feed.xml"))
        .collect();
    storm(
        &client,
        &urls.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;

    assert!(
        counting.peak.load(Ordering::SeqCst) > 2,
        "twelve different publishers were fetched {} at a time. The limit is \
         per HOST; applying it globally would throttle a crawl of two thousand \
         sites to the speed of one.",
        counting.peak.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn a_port_makes_it_a_different_host() {
    // Keyed the same way a domain is keyed everywhere else in rssa. Sharing a
    // limit between `example.com` and `example.com:8443` would throttle one
    // server for another's traffic.
    let (client, counting) = stack(1);
    storm(
        &client,
        &[
            "https://example.com/a",
            "https://example.com:8443/b",
            "https://example.com:9000/c",
        ],
    )
    .await;

    assert!(
        counting.peak.load(Ordering::SeqCst) > 1,
        "three different servers were serialised to one at a time"
    );
}

#[tokio::test]
async fn the_limit_survives_the_whole_response_not_just_the_headers() {
    // The permit is held across reading the body, because a server is still
    // serving us until the last byte. Released on headers, N+1 responses would
    // stream at once — which is exactly the load a publisher notices.
    //
    // The counting transport holds its permit for the whole of its sleep, so a
    // peak above the limit here means the release came too early.
    let (client, counting) = stack(3);
    let urls: Vec<String> = (0..15)
        .map(|n| format!("https://example.com/{n}"))
        .collect();
    storm(
        &client,
        &urls.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;
    assert!(counting.peak.load(Ordering::SeqCst) <= 3);
}

#[tokio::test]
async fn the_shipped_stack_applies_it() {
    // Through `http::policed`, so this is the real composition — cache,
    // politeness, robots, redirects — and not a layer assembled by the test.
    // A limiter that exists and is not wired in is the failure this catches.
    let counting = Arc::new(Counting {
        in_flight: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        total: AtomicUsize::new(0),
        hold: Duration::from_millis(40),
    });
    let cfg = HttpConfig {
        per_host_requests: 2,
        // Robots would add a request per host and its own caching; this test is
        // about the limit, and `robots.rs` has its own.
        respect_robots: false,
        ..HttpConfig::default()
    };
    let client = rssa_plugins::http::policed(counting.clone(), &cfg);

    let urls: Vec<String> = (0..10)
        .map(|n| format!("https://example.com/page-{n}"))
        .collect();
    storm(
        &client,
        &urls.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;

    assert!(
        counting.peak.load(Ordering::SeqCst) <= 2,
        "the shipped stack allowed {} at once. The limiter is not in it.",
        counting.peak.load(Ordering::SeqCst)
    );
}
