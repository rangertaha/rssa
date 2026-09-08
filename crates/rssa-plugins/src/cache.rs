//! A shared HTTP response cache.
//!
//! # Why this exists
//!
//! One fetch used to mean one request. A downloader was pointed at a feed URL,
//! issued a single conditional GET, and the validators lived on the `source`
//! row — so caching beyond that bought almost nothing.
//!
//! Crawling changes the arithmetic completely:
//!
//! - The same article is linked from the front page, a section index and a tag
//!   page, so one crawl can reach it three times.
//! - An hourly crawl re-reaches yesterday's articles every hour, and they have
//!   not changed.
//! - Crawled pages are **not** `source` rows — that was decided deliberately,
//!   because two thousand sites at fifty pages a day would be a hundred
//!   thousand new scheduled rows a day. So there is nowhere to hang an ETag,
//!   and without this cache every crawl re-downloads every page it can see.
//! - The `extract` stage fetches article bodies today with no caching at all.
//!
//! # Why it lives in the client, not in a downloader
//!
//! The same reason the robots check and the body cap do. A guarantee that every
//! caller has to remember is a guarantee that some caller will forget, and the
//! evidence is right here: `extract` has issued uncached per-item fetches since
//! it was written, and nothing noticed because nothing was watching. Put in the
//! client, the cache covers every fetch in the process — the feed downloader,
//! the HTML crawler, the extract stage, and whatever is written next.
//!
//! # What it does not do
//!
//! It is not an RFC 9111 cache. It does not parse `Cache-Control`, because news
//! sites set those headers for their CDN rather than for a crawler, and a
//! `max-age=60` on a front page would defeat the point. Freshness is rssa's
//! policy — `min_refetch` — and correctness comes from revalidating with the
//! validators the server gave us.

use rssa_core::config::HttpCacheConfig;
use rssa_core::plugin::{HttpClient, HttpClientRef, HttpRequest, HttpResponse};
use rssa_core::Result;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use url::Url;

/// One stored response.
struct Entry {
    /// What was last received, ready to be handed back on a hit.
    response: HttpResponse,
    /// Validators to revalidate with, kept separately because a 304 refresh
    /// must not lose them: a 304 need not repeat the `ETag` it is answering.
    etag: Option<String>,
    last_modified: Option<String>,
    stored_at: Instant,
    bytes: usize,
    /// Bumped on every hit and every store, so eviction can drop what is least
    /// recently useful rather than whatever the map happens to yield first.
    used: u64,
}

/// An [`HttpClient`] that serves and revalidates cached responses.
pub struct CachingClient {
    inner: HttpClientRef,
    cfg: HttpCacheConfig,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    bytes: usize,
    clock: u64,
}

/// The cache key.
///
/// A fragment never reaches the server, and `?utm_source=` and friends do not
/// change what is served — but stripping arbitrary query parameters would be
/// guessing, so only the fragment goes. Being conservative here costs a
/// duplicate entry; being clever would serve one page's content for another's
/// URL, which is the kind of bug that takes a week to believe.
fn key(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    url.into()
}

impl CachingClient {
    pub fn new(inner: HttpClientRef, cfg: HttpCacheConfig) -> Self {
        Self {
            inner,
            cfg,
            state: Mutex::new(State::default()),
        }
    }

    /// Entries currently held, for the meters.
    pub fn len(&self) -> usize {
        self.state.lock().map(|s| s.entries.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Store a response, evicting until both limits are satisfied.
    fn store(&self, key: String, response: &HttpResponse) {
        let bytes = response.body.len();
        if bytes > self.cfg.max_body_bytes {
            // Revalidated on every visit, never stored. One enormous page must
            // not be able to evict the whole cache to hold itself.
            return;
        }

        let Ok(mut state) = self.state.lock() else {
            return;
        };

        state.clock += 1;
        let used = state.clock;
        if let Some(old) = state.entries.remove(&key) {
            state.bytes -= old.bytes;
        }
        state.bytes += bytes;
        state.entries.insert(
            key,
            Entry {
                etag: response.etag.clone(),
                last_modified: response.last_modified.clone(),
                response: response.clone(),
                stored_at: Instant::now(),
                bytes,
                used,
            },
        );

        while state.entries.len() > self.cfg.max_entries || state.bytes > self.cfg.max_bytes {
            let Some(victim) = state
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(dropped) = state.entries.remove(&victim) {
                state.bytes -= dropped.bytes;
            }
        }
    }
}

/// What the cache decided to do about a request, before any I/O.
enum Plan {
    /// Fresh enough to answer without asking anyone.
    Serve(HttpResponse),
    /// Ask, but conditionally, using validators the cache is holding.
    Revalidate {
        key: String,
        etag: Option<String>,
        last_modified: Option<String>,
        cached: HttpResponse,
    },
    /// Nothing useful; fetch normally and store the result.
    Fetch { key: String },
    /// The caller is running its own conditional request. Stay out of the way.
    PassThrough,
}

#[async_trait::async_trait]
impl HttpClient for CachingClient {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse> {
        if !self.cfg.enabled {
            return self.inner.get(url, req).await;
        }

        let plan = self.plan(url, &req);

        match plan {
            Plan::PassThrough => self.inner.get(url, req).await,

            Plan::Serve(response) => Ok(response),

            Plan::Fetch { key } => {
                let response = self.inner.get(url, req).await?;
                if response.status == 200 {
                    self.store(key, &response);
                }
                Ok(response)
            }

            Plan::Revalidate {
                key,
                etag,
                last_modified,
                cached,
            } => {
                let conditional = HttpRequest {
                    etag,
                    last_modified,
                    ..req
                };
                let response = self.inner.get(url, conditional).await?;

                if response.status == 304 {
                    // The caller did not ask a conditional question, so it must
                    // not be given a conditional answer: a downloader that sees
                    // 304 concludes its *source* is unchanged and skips the
                    // batch. Hand back the body we already had, and mark the
                    // entry fresh so the window starts again.
                    self.refresh(&key);
                    return Ok(cached);
                }

                if response.status == 200 {
                    self.store(key, &response);
                }
                Ok(response)
            }
        }
    }
}

impl CachingClient {
    /// Decide what to do, holding the lock for as short a time as possible and
    /// never across an await.
    fn plan(&self, url: &Url, req: &HttpRequest) -> Plan {
        // A caller that supplied validators is asking the server on purpose —
        // a scheduled feed poll carrying the ETag from its `source` row. Its
        // 304 means something to it that ours does not, so the cache stays out
        // of the way entirely rather than second-guessing it.
        if req.etag.is_some() || req.last_modified.is_some() {
            return Plan::PassThrough;
        }

        let key = key(url);
        let Ok(mut state) = self.state.lock() else {
            return Plan::Fetch { key };
        };

        state.clock += 1;
        let now = state.clock;
        let Some(entry) = state.entries.get_mut(&key) else {
            return Plan::Fetch { key };
        };
        entry.used = now;

        if entry.stored_at.elapsed() < self.cfg.min_refetch {
            return Plan::Serve(entry.response.clone());
        }

        // Stale, but we have something to revalidate with. Without validators
        // there is nothing to ask, so fetch outright.
        if entry.etag.is_none() && entry.last_modified.is_none() {
            return Plan::Fetch { key };
        }

        Plan::Revalidate {
            etag: entry.etag.clone(),
            last_modified: entry.last_modified.clone(),
            cached: entry.response.clone(),
            key,
        }
    }

    /// Mark an entry fresh again after a 304.
    fn refresh(&self, key: &str) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(entry) = state.entries.get_mut(key) {
                entry.stored_at = Instant::now();
            }
        }
    }
}

/// How long an entry may be served without asking, for the meters and for
/// anything that wants to report the policy rather than restate it.
pub fn window(cfg: &HttpCacheConfig) -> Duration {
    cfg.min_refetch
}
