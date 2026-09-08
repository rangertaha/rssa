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
//!
//! **A failed refresh never discards an answer we already have.** Permissive is
//! for a host we have never heard from, not for one that told us `Disallow: /`
//! six hours ago and happened to time out just now. The old rules are kept and
//! retried shortly; the only thing the failure changes is when we ask again.
//! Overwriting them bought five minutes of crawling a forbidden host every time
//! a refresh blipped — and the refresh comes due precisely when a long-running
//! daemon has the most work queued against that host.
//!
//! `Crawl-delay` is parsed but **not honoured**. It had an accessor that
//! nothing called — a capability advertised and never delivered, which is worse
//! than not offering it. The politeness lever rssa actually has is
//! `scheduler.per_host_concurrent`, which bounds simultaneous connections to
//! one publisher; spacing successive requests out in time is a separate feature
//! with its own configuration, and it does not exist yet.
//!
//! Loads are **single-flight per host**: twenty feeds on one publisher coming
//! due together issue one `robots.txt` request between them, not twenty. That is
//! what "one extra request per host per TTL" at the top of this file means, and
//! it was not true until the per-host lock existed.

use rssa_core::plugin::{HttpClient, HttpRequest};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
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
    /// Set when these rules survived a refresh that failed. They are still the
    /// host's own answer and are honoured in full, but we ask again soon rather
    /// than sitting on them for the whole six hours.
    refresh_failed: bool,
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
            Rules::Known(_) if !self.refresh_failed => TTL,
            _ => UNAVAILABLE_TTL,
        };
        self.fetched_at.elapsed() > ttl
    }

    fn allows(&self, url: &Url) -> bool {
        match &self.rules {
            Rules::Known(Some(robot)) => robot.allowed(url.as_str()),
            Rules::Known(None) | Rules::Unavailable => true,
        }
    }

    /// Whether this entry carries restrictions the host actually stated.
    ///
    /// The only kind worth protecting from eviction: everything else already
    /// allows, so forgetting it changes nothing, while forgetting *these*
    /// means the next check refetches and, if that fails, gets `Unavailable` —
    /// which allows. That is the breach this module's header is about, reached
    /// through the cache rather than through a failed refresh.
    fn restricts(&self) -> bool {
        matches!(self.rules, Rules::Known(Some(_)))
    }
}

/// How many hosts' rules to keep.
///
/// The map only ever grew, and its keys are not ours: every hop of every
/// redirect chain adds one, so a feed whose server bounces through fresh
/// wildcard subdomains adds an entry and a robots.txt fetch per hop per poll —
/// unbounded, in a process meant to run for months. Four thousand hosts is far
/// more than any real installation tracks and small enough to stay cheap.
const MAX_HOSTS: usize = 4096;

/// Make room, cheapest first — and never cheaply.
///
/// **An entry that states restrictions is the last thing to go.** Dropping one
/// is not free: the next check refetches, and a refetch that fails yields
/// `Unavailable`, which allows everything. That is exactly the breach the
/// stale-entry logic in `allows` exists to prevent, reached through the cache
/// instead of through a failed refresh — a publisher's `Disallow: /` quietly
/// stopped applying while `respect_robots` was on and the run reported itself
/// obedient. The first version of this function swept every stale entry,
/// `Known(Some(_))` included.
///
/// So: expired entries that state nothing go first (they allow anyway, and
/// were due to be refetched). If the map is still full, the oldest go — but
/// ordered so that everything without restrictions is taken before anything
/// with them. A real installation never reaches four thousand hosts that
/// publish rules; the case this cap exists for is a redirect chain minting
/// fresh hosts, and those have no robots.txt to state.
///
/// Slots that are locked are a load in flight and are left alone.
fn evict(hosts: &mut HashMap<String, Arc<Mutex<Option<Entry>>>>) {
    hosts.retain(|_, slot| match slot.try_lock() {
        Ok(held) => match held.as_ref() {
            Some(entry) => !entry.is_stale() || entry.restricts(),
            // Never loaded, and nobody is holding it: nothing to keep.
            None => false,
        },
        // Locked: a load is in flight for this host.
        Err(_) => true,
    });

    if hosts.len() < MAX_HOSTS {
        return;
    }

    let mut order: Vec<(bool, Instant, String)> = hosts
        .iter()
        .filter_map(|(key, slot)| {
            let held = slot.try_lock().ok()?;
            let entry = held.as_ref()?;
            Some((entry.restricts(), entry.fetched_at, key.clone()))
        })
        .collect();
    // `false` sorts before `true`: everything that merely allows is taken
    // before anything that forbids.
    order.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

    // Down to three quarters, so this runs once in a while rather than on
    // every insertion at the cap.
    let target = MAX_HOSTS * 3 / 4;
    for (_, _, key) in order.into_iter().take(hosts.len().saturating_sub(target)) {
        hosts.remove(&key);
    }
}

/// Per-host robots.txt rules, fetched on demand and cached.
pub struct Robots {
    http: Arc<dyn HttpClient>,
    user_agent: String,
    /// One slot per host, each behind its own lock, so a load for one host
    /// neither blocks nor duplicates a load for another. The outer lock is held
    /// only long enough to clone the `Arc`; the inner one spans the request,
    /// which is what makes the load single-flight.
    hosts: RwLock<HashMap<String, Arc<Mutex<Option<Entry>>>>>,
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

        let slot = self.slot(&key).await;
        let mut held = slot.lock().await;

        // Re-checked under the per-host lock: several callers can arrive here
        // together, and only the first should make the request.
        if let Some(entry) = held.as_ref() {
            if !entry.is_stale() {
                return entry.allows(url);
            }
        }

        // Nothing is removed from the slot before the request. An earlier
        // version passed `held.take()` into the load, which empties the slot
        // and only then suspends — so a dropped future (the download lane runs
        // every `allows` inside a `select!` on the fetch timeout and the
        // cancellation token) left the slot at `None`. The nineteen other feeds
        // waiting on this host's lock would then see an empty cache, and one
        // more transient failure would give them `Unavailable`, which allows
        // everything. Preserving the rules through a failed refresh was the
        // entire point of the commit that introduced it.
        let refreshed = self.fetch_rules(url).await;

        match refreshed {
            Some(rules) => {
                *held = Some(Entry {
                    rules,
                    fetched_at: Instant::now(),
                    refresh_failed: false,
                });
            }
            // Unreachable. Keep what the host already told us, if anything, and
            // put it on the short retry clock.
            None => match held.as_mut() {
                Some(entry) if matches!(entry.rules, Rules::Known(_)) => {
                    tracing::debug!(
                        %url,
                        "keeping the rules this host last gave us; the refresh failed"
                    );
                    entry.fetched_at = Instant::now();
                    entry.refresh_failed = true;
                }
                _ => {
                    *held = Some(Entry {
                        rules: Rules::Unavailable,
                        fetched_at: Instant::now(),
                        refresh_failed: false,
                    })
                }
            },
        }

        held.as_ref().expect("just written").allows(url)
    }

    /// The lock for one host, created on first use.
    async fn slot(&self, key: &str) -> Arc<Mutex<Option<Entry>>> {
        if let Some(slot) = self.hosts.read().await.get(key) {
            return slot.clone();
        }

        let mut hosts = self.hosts.write().await;
        if !hosts.contains_key(key) && hosts.len() >= MAX_HOSTS {
            evict(&mut hosts);
        }
        hosts.entry(key.to_string()).or_default().clone()
    }

    /// Fetch and parse a host's robots.txt.
    ///
    /// `None` means the request did not complete, which is different from a
    /// host that answered "no rules" — see the module header. The caller keeps
    /// whatever it already knew in that case, which is why this returns the
    /// outcome rather than writing the cache itself.
    async fn fetch_rules(&self, url: &Url) -> Option<Rules> {
        match self.fetch(url).await {
            RobotsTxt::Body(body) => Some(Rules::Known(
                match texting_robots::Robot::new(&self.user_agent, body.as_bytes()) {
                    Ok(robot) => Some(robot),
                    Err(e) => {
                        // An unparseable file is not a reason to stop fetching,
                        // and re-reading it sooner would not make it parse.
                        tracing::debug!(%url, "ignoring an unparseable robots.txt: {e}");
                        None
                    }
                },
            )),
            RobotsTxt::NoRules => Some(Rules::Known(None)),
            RobotsTxt::Unavailable => None,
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
