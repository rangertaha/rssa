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
//!
//! But permissive and *durable* are different things, and conflating them is a
//! real breach. "No rules" and "we could not ask" are cached separately: an
//! answer lasts the full TTL, while an unreachable host is retried within
//! minutes. Otherwise a single timeout against a host whose file reads
//! `Disallow: /` would buy six hours of crawling exactly what it forbade, with
//! `respect_robots` still switched on and reporting itself as obeyed.

use rssa_core::plugin::{HttpClient, HttpRequest};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use url::Url;

/// How long an answer from the host is trusted before being re-read.
const TTL: Duration = Duration::from_secs(6 * 3600);

/// How long an *unreachable* host is trusted. Short on purpose: allowing
/// everything is a guess made under uncertainty, not something the host told us,
/// and a guess should not outlive the blip that forced it.
const UNAVAILABLE_TTL: Duration = Duration::from_secs(5 * 60);

/// What we know about one host's rules.
struct Entry {
    rules: Rules,
    fetched_at: Instant,
}

/// What the host actually told us — as distinct from what we assume when it
/// tells us nothing. Both allow, but they are worth very different TTLs.
enum Rules {
    /// The host answered. `None` means it serves no usable robots.txt, which
    /// the standard says allows everything.
    Known(Option<texting_robots::Robot>),
    /// The request did not complete, so we know nothing about this host.
    Unavailable,
}

impl Entry {
    fn is_stale(&self) -> bool {
        let ttl = match self.rules {
            Rules::Known(_) => TTL,
            Rules::Unavailable => UNAVAILABLE_TTL,
        };
        self.fetched_at.elapsed() > ttl
    }

    fn allows(&self, url: &Url) -> bool {
        match &self.rules {
            Rules::Known(Some(robot)) => robot.allowed(url.as_str()),
            Rules::Known(None) | Rules::Unavailable => true,
        }
    }

    fn crawl_delay(&self) -> Option<Duration> {
        match &self.rules {
            Rules::Known(Some(robot)) => robot
                .delay
                .map(|secs| Duration::from_secs_f32(secs.max(0.0))),
            Rules::Known(None) | Rules::Unavailable => None,
        }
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
        let rules = match self.fetch(url).await {
            RobotsTxt::Body(body) => Rules::Known(
                match texting_robots::Robot::new(&self.user_agent, body.as_bytes()) {
                    Ok(robot) => Some(robot),
                    Err(e) => {
                        // An unparseable file is not a reason to stop fetching,
                        // and re-reading it sooner would not make it parse.
                        tracing::debug!(%url, "ignoring an unparseable robots.txt: {e}");
                        None
                    }
                },
            ),
            RobotsTxt::NoRules => Rules::Known(None),
            RobotsTxt::Unavailable => Rules::Unavailable,
        };

        Entry {
            rules,
            fetched_at: Instant::now(),
        }
    }

    async fn fetch(&self, url: &Url) -> RobotsTxt {
        let mut robots_url = url.clone();
        robots_url.set_path("/robots.txt");
        robots_url.set_query(None);
        robots_url.set_fragment(None);

        match self.http.get(&robots_url, HttpRequest::default()).await {
            Ok(response) if response.status == 200 => RobotsTxt::Body(response.text().into_owned()),
            // Some other status the server chose to return. It answered.
            Ok(_) => RobotsTxt::NoRules,
            // A timeout, a connection reset or a 5xx is our failure to ask, not
            // the host's answer. Assume nothing and come back shortly.
            Err(e) if e.is_transient() => {
                tracing::debug!(%robots_url, "could not reach robots.txt, retrying shortly: {e}");
                RobotsTxt::Unavailable
            }
            // 404 is the overwhelmingly common case here, and it is an answer:
            // the host serves no rules, and will still serve none in an hour.
            Err(e) => {
                tracing::debug!(%robots_url, "host serves no robots.txt: {e}");
                RobotsTxt::NoRules
            }
        }
    }

    /// Forget everything, so the next check refetches. For tests.
    pub async fn clear(&self) {
        self.hosts.write().await.clear();
    }

    /// Backdate every cached entry, so a test can watch a TTL expire without
    /// waiting out the clock.
    #[cfg(test)]
    async fn age_entries(&self, by: Duration) {
        for entry in self.hosts.write().await.values_mut() {
            entry.fetched_at = entry
                .fetched_at
                .checked_sub(by)
                .expect("the test clock does not run off the start of time");
        }
    }
}

/// The outcome of one attempt to read a host's robots.txt.
enum RobotsTxt {
    Body(String),
    /// The host answered that it has no rules for us.
    NoRules,
    /// We could not get an answer at all.
    Unavailable,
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
    async fn a_blip_does_not_buy_six_hours_of_crawling_a_forbidden_host() {
        // One timeout used to be cached as "allow everything" for the full TTL,
        // so a host saying `Disallow: /` got crawled anyway until the evening.
        let http = Arc::new(
            FakeHttpClient::new()
                .with(
                    "https://example.com/robots.txt",
                    "User-agent: *\nDisallow: /\n",
                    "text/plain",
                )
                .failing_transiently("https://example.com/robots.txt", 1),
        );
        let robots = Robots::new(http.clone(), "rssa/0.1");

        // The first check cannot reach the file, so it allows — as documented.
        assert!(robots.allows(&url("https://example.com/feed.xml")).await);

        // Past the short TTL, but nowhere near the full one.
        robots
            .age_entries(UNAVAILABLE_TTL + Duration::from_secs(1))
            .await;

        // The retry gets through, and the host's real rules take effect.
        assert!(!robots.allows(&url("https://example.com/feed.xml")).await);
        assert_eq!(
            http.request_count("https://example.com/robots.txt"),
            2,
            "the failed read should have been retried"
        );
    }

    #[tokio::test]
    async fn an_answer_is_not_refetched_on_the_transient_schedule() {
        // The other side of the trade: a 404 is a real answer, so it must not
        // turn into a request every five minutes for the rest of the day.
        let http = Arc::new(FakeHttpClient::new());
        let robots = Robots::new(http.clone(), "rssa/0.1");

        assert!(robots.allows(&url("https://example.com/a")).await);
        assert_eq!(http.request_count("https://example.com/robots.txt"), 1);

        robots
            .age_entries(UNAVAILABLE_TTL + Duration::from_secs(1))
            .await;
        assert!(robots.allows(&url("https://example.com/a")).await);

        assert_eq!(
            http.request_count("https://example.com/robots.txt"),
            1,
            "a 404 is an answer and should last the full TTL"
        );
    }

    #[tokio::test]
    async fn an_unreachable_host_still_allows_while_it_is_unreachable() {
        // The permissive default is deliberate and stays: a host we cannot
        // reach must not take the aggregator down with it.
        let http = Arc::new(
            FakeHttpClient::new().failing_transiently("https://example.com/robots.txt", 10),
        );
        let robots = Robots::new(http, "rssa/0.1");

        assert!(robots.allows(&url("https://example.com/anything")).await);
        robots
            .age_entries(UNAVAILABLE_TTL + Duration::from_secs(1))
            .await;
        assert!(robots.allows(&url("https://example.com/anything")).await);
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
