//! robots.txt enforcement.
//!
//! `[http].respect_robots` is on by default, and this is what makes that true.
//! Without it the setting would be a comment rather than a behaviour — which is
//! worse than not offering it, because the user believes they are being polite.
//!
//! One `robots.txt` is fetched per host and cached, so honouring it costs one
//! extra request per host per TTL rather than one per fetch.
//!
//! Failure is deliberately **permissive**: a host with no `robots.txt`, or one
//! that cannot be reached, is treated as allowing everything. That is what the
//! standard says a missing file means, and refusing to fetch anything because a
//! side-channel request failed would take the whole aggregator down with it.

use rssa_core::plugin::{HttpClient, HttpRequest};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use url::Url;

/// How long a fetched robots.txt is trusted before being re-read.
const TTL: Duration = Duration::from_secs(6 * 3600);

/// What we know about one host's rules.
struct Entry {
    /// `None` when the host has no usable robots.txt — everything is allowed.
    matcher: Option<texting_robots::Robot>,
    fetched_at: Instant,
}

impl Entry {
    fn is_stale(&self) -> bool {
        self.fetched_at.elapsed() > TTL
    }

    fn allows(&self, url: &Url) -> bool {
        match &self.matcher {
            Some(robot) => robot.allowed(url.as_str()),
            None => true,
        }
    }

    fn crawl_delay(&self) -> Option<Duration> {
        self.matcher
            .as_ref()
            .and_then(|r| r.delay)
            .map(|secs| Duration::from_secs_f32(secs.max(0.0)))
    }
}

/// Per-host robots.txt rules, fetched on demand and cached.
pub struct Robots {
    http: Arc<dyn HttpClient>,
    user_agent: String,
    hosts: RwLock<HashMap<String, Entry>>,
}

impl Robots {
    pub fn new(http: Arc<dyn HttpClient>, user_agent: impl Into<String>) -> Self {
        Self {
            http,
            user_agent: user_agent.into(),
            hosts: RwLock::new(HashMap::new()),
        }
    }

    /// Whether `url` may be fetched.
    pub async fn allows(&self, url: &Url) -> bool {
        let Some(key) = host_key(url) else {
            return true;
        };

        {
            let hosts = self.hosts.read().await;
            if let Some(entry) = hosts.get(&key) {
                if !entry.is_stale() {
                    return entry.allows(url);
                }
            }
        }

        let entry = self.load(url).await;
        let allowed = entry.allows(url);
        self.hosts.write().await.insert(key, entry);
        allowed
    }

    /// The host's `Crawl-delay`, if it declares one.
    pub async fn crawl_delay(&self, url: &Url) -> Option<Duration> {
        let key = host_key(url)?;
        let hosts = self.hosts.read().await;
        hosts.get(&key).and_then(|e| e.crawl_delay())
    }

    /// Fetch and parse a host's robots.txt.
    async fn load(&self, url: &Url) -> Entry {
        let matcher = self.fetch(url).await.and_then(|body| {
            match texting_robots::Robot::new(&self.user_agent, body.as_bytes()) {
                Ok(robot) => Some(robot),
                Err(e) => {
                    // An unparseable file is not a reason to stop fetching.
                    tracing::debug!(%url, "ignoring an unparseable robots.txt: {e}");
                    None
                }
            }
        });

        Entry {
            matcher,
            fetched_at: Instant::now(),
        }
    }

    async fn fetch(&self, url: &Url) -> Option<String> {
        let mut robots_url = url.clone();
        robots_url.set_path("/robots.txt");
        robots_url.set_query(None);
        robots_url.set_fragment(None);

        match self.http.get(&robots_url, HttpRequest::default()).await {
            Ok(response) if response.status == 200 => Some(response.text().into_owned()),
            // 404 is the common case and means "no rules".
            Ok(_) => None,
            Err(e) => {
                tracing::debug!(%robots_url, "could not read robots.txt: {e}");
                None
            }
        }
    }

    /// Forget everything, so the next check refetches. For tests.
    pub async fn clear(&self) {
        self.hosts.write().await.clear();
    }
}

/// Rules are per scheme+host+port, since those are different origins.
fn host_key(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FakeHttpClient;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[tokio::test]
    async fn a_disallowed_path_is_refused_and_others_are_allowed() {
        let http = FakeHttpClient::new().with(
            "https://example.com/robots.txt",
            "User-agent: *\nDisallow: /private\n",
            "text/plain",
        );
        let robots = Robots::new(Arc::new(http), "rssa/0.1");

        assert!(!robots.allows(&url("https://example.com/private/x")).await);
        assert!(robots.allows(&url("https://example.com/public/x")).await);
    }

    #[tokio::test]
    async fn a_rule_aimed_at_our_user_agent_wins_over_the_wildcard() {
        let http = FakeHttpClient::new().with(
            "https://example.com/robots.txt",
            "User-agent: *\nDisallow: /\n\nUser-agent: rssa\nDisallow: /admin\n",
            "text/plain",
        );
        let robots = Robots::new(Arc::new(http), "rssa");

        assert!(robots.allows(&url("https://example.com/feed.xml")).await);
        assert!(!robots.allows(&url("https://example.com/admin/x")).await);
    }

    #[tokio::test]
    async fn a_missing_robots_txt_allows_everything() {
        // 404 is the overwhelmingly common case and means "no rules".
        let robots = Robots::new(Arc::new(FakeHttpClient::new()), "rssa/0.1");
        assert!(robots.allows(&url("https://example.com/anything")).await);
    }

    #[tokio::test]
    async fn an_unparseable_robots_txt_allows_everything() {
        // Being unable to read the rules must not take the aggregator down.
        let http = FakeHttpClient::new().with(
            "https://example.com/robots.txt",
            "\u{0}\u{1}\u{2} not a robots file",
            "text/plain",
        );
        let robots = Robots::new(Arc::new(http), "rssa/0.1");
        assert!(robots.allows(&url("https://example.com/anything")).await);
    }

    #[tokio::test]
    async fn a_disallow_all_blocks_the_host() {
        let http = FakeHttpClient::new().with(
            "https://example.com/robots.txt",
            "User-agent: *\nDisallow: /\n",
            "text/plain",
        );
        let robots = Robots::new(Arc::new(http), "rssa/0.1");
        assert!(!robots.allows(&url("https://example.com/feed.xml")).await);
    }

    #[tokio::test]
    async fn rules_are_cached_so_one_file_serves_many_checks() {
        let http = FakeHttpClient::new().with(
            "https://example.com/robots.txt",
            "User-agent: *\nDisallow: /private\n",
            "text/plain",
        );
        let robots = Robots::new(Arc::new(http), "rssa/0.1");

        for _ in 0..5 {
            assert!(robots.allows(&url("https://example.com/a")).await);
        }
        assert_eq!(robots.hosts.read().await.len(), 1, "one entry per host");
    }

    #[tokio::test]
    async fn different_hosts_get_their_own_rules() {
        let http = FakeHttpClient::new()
            .with(
                "https://a.example.com/robots.txt",
                "User-agent: *\nDisallow: /\n",
                "text/plain",
            )
            .with(
                "https://b.example.com/robots.txt",
                "User-agent: *\nAllow: /\n",
                "text/plain",
            );
        let robots = Robots::new(Arc::new(http), "rssa/0.1");

        assert!(!robots.allows(&url("https://a.example.com/x")).await);
        assert!(robots.allows(&url("https://b.example.com/x")).await);
    }

    #[tokio::test]
    async fn a_declared_crawl_delay_is_reported() {
        let http = FakeHttpClient::new().with(
            "https://example.com/robots.txt",
            "User-agent: *\nCrawl-delay: 10\n",
            "text/plain",
        );
        let robots = Robots::new(Arc::new(http), "rssa/0.1");

        robots.allows(&url("https://example.com/x")).await;
        assert_eq!(
            robots.crawl_delay(&url("https://example.com/x")).await,
            Some(Duration::from_secs(10))
        );
    }
}
