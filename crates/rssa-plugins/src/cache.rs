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
    /// The second tier, when the operator named a directory. See [`DiskCache`].
    disk: Option<DiskCache>,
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
        let disk = cfg.dir.clone().map(DiskCache::new);
        Self {
            inner,
            cfg,
            state: Mutex::new(State::default()),
            disk,
        }
    }

    /// Look in the disk tier and promote a hit into memory.
    ///
    /// Promoted, because the tiers are a hierarchy and not two caches: a page
    /// read from disk once during a crawl will be read again minutes later, and
    /// paying a file read every time defeats the point of the fast tier.
    ///
    /// `None` when there is no disk tier, which is the default — a crawler
    /// wants one and a daemon polling twenty feeds does not, and turning it on
    /// by default would write every fetched page to somebody's disk without
    /// their asking.
    async fn disk_hit(&self, key: &str) -> Option<HttpResponse> {
        let (response, stored_at) = self.disk.as_ref()?.get(key).await?;
        let age = chrono::Utc::now() - stored_at;
        // Stale on disk is still stale. A cache that survives restarts and
        // ignores freshness is a stale copy of the web.
        if age > chrono::Duration::from_std(window(&self.cfg)).ok()? {
            return None;
        }
        Some(response)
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
                // The disk tier before the network. A restart mid-crawl would
                // otherwise re-fetch every page already walked, from a
                // publisher who did not ask to be crawled twice.
                if let Some(response) = self.disk_hit(&key).await {
                    self.store(key, &response);
                    return Ok(response);
                }

                let response = self.inner.get(url, req).await?;
                // EVERY response is kept on disk, not only the 200s the memory
                // tier holds. A 404 or a 301 is a fact about the site worth the
                // same as a page, and re-asking for it is the same request to
                // the same publisher — which is exactly what a crawl repeated
                // over days would do, thousands of times.
                //
                // Memory stays 200-only: it is bounded and competes with the
                // process for RAM, so it holds what a caller will actually read
                // back.
                if let Some(disk) = &self.disk {
                    disk.put(&key, &response).await;
                }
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

                if response.status == 200 {
                    if let Some(disk) = &self.disk {
                        disk.put(&key, &response).await;
                    }
                }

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
        // A caller that keeps its own copy of the bytes gets the transport and
        // nothing else. Reading is pointless for it and writing is harmful: a
        // one-pass walk of an archive would fill both tiers with entries it
        // will never ask for again, evicting the polls that would have.
        if req.no_store {
            return Plan::PassThrough;
        }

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

// ────────────────────────────────────────────────────────────── the disk tier

/// A second cache tier that survives a restart.
///
/// # Why memory alone is not enough for a crawler
///
/// The in-memory tier is bounded by entry count and bytes, and it is gone when
/// the process is. For polling a feed that hardly matters — the validators live
/// on the URI row and the next poll is conditional anyway. For crawling it
/// matters a great deal:
///
/// - A deep walk of a site is thousands of pages over hours. A restart in the
///   middle re-fetches every one of them, from a publisher who did not ask to
///   be crawled twice.
/// - The memory tier evicts what is least recently useful, so a long crawl
///   evicts its own beginning while it is still running.
/// - Writing rules against a corpus means reading the same pages repeatedly,
///   days apart. That is precisely what an in-memory cache with a window
///   cannot do.
///
/// # What it is not
///
/// Not a replacement for the memory tier — a hit there costs a hash lookup and
/// a hit here costs a file read, so the fast tier stays in front. And not
/// authoritative: a disk entry is still revalidated on the same rules, because
/// a cache that survives restarts and ignores freshness is just a stale copy
/// of the web.
///
/// # Layout
///
/// One file per entry, named by the hash of the cache key, holding a small
/// JSON header and then the body. Flat rather than nested: a directory of a
/// hundred thousand files is fine on every filesystem rssa targets, and a
/// scheme that shards by prefix is one more thing to get wrong for a benefit
/// nobody has measured.
pub struct DiskCache {
    dir: std::path::PathBuf,
}

/// What is stored beside the body, so an entry can be revalidated without
/// re-fetching it first.
#[derive(serde::Serialize, serde::Deserialize)]
struct Header {
    url: String,
    status: u16,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: Option<String>,
    links: Vec<String>,
    final_url: String,
    stored_at: chrono::DateTime<chrono::Utc>,
}

impl DiskCache {
    pub fn new(dir: std::path::PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self, key: &str) -> std::path::PathBuf {
        self.dir
            .join(format!("{}.bin", blake3::hash(key.as_bytes()).to_hex()))
    }

    /// Read an entry, or `None` for anything unreadable.
    ///
    /// A corrupt or half-written file is a miss, not an error. The cost of
    /// being wrong is one refetch; the cost of propagating it is a crawl that
    /// stops because a disk filled up once.
    pub async fn get(&self, key: &str) -> Option<(HttpResponse, chrono::DateTime<chrono::Utc>)> {
        let raw = tokio::fs::read(self.path(key)).await.ok()?;
        let split = raw.iter().position(|b| *b == b'\n')?;
        let header: Header = serde_json::from_slice(&raw[..split]).ok()?;
        Some((
            HttpResponse {
                status: header.status,
                body: raw[split + 1..].to_vec(),
                etag: header.etag,
                last_modified: header.last_modified,
                content_type: header.content_type,
                links: header.links,
                final_url: Url::parse(&header.final_url).ok()?,
            },
            header.stored_at,
        ))
    }

    /// Write an entry. Failures are logged and swallowed, for the same reason.
    pub async fn put(&self, key: &str, response: &HttpResponse) {
        let header = Header {
            url: key.to_string(),
            status: response.status,
            etag: response.etag.clone(),
            last_modified: response.last_modified.clone(),
            content_type: response.content_type.clone(),
            links: response.links.clone(),
            final_url: response.final_url.to_string(),
            stored_at: chrono::Utc::now(),
        };
        let Ok(mut bytes) = serde_json::to_vec(&header) else {
            return;
        };
        bytes.push(b'\n');
        bytes.extend_from_slice(&response.body);

        if let Err(e) = tokio::fs::create_dir_all(&self.dir).await {
            tracing::debug!("disk cache directory: {e}");
            return;
        }
        // Written to a temporary name and renamed, so a reader never sees half
        // a file — which on this layout would be a header with no body, and a
        // response with an empty body is worse than a miss.
        let final_path = self.path(key);
        let tmp = final_path.with_extension("tmp");
        if tokio::fs::write(&tmp, &bytes).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, &final_path).await;
        }
    }
}
