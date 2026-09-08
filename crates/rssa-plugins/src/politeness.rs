//! The per-host request limit.
//!
//! # Why this is in the HTTP stack and not in the download lane
//!
//! It was in the lane, as a semaphore around each fetch job, and that counts
//! the wrong thing: **one fetch job is not one request.**
//!
//! - The `extract` stage fetches the article behind every new object — twenty
//!   objects from one feed is twenty requests to one server, from inside a
//!   single job that took a single permit.
//! - A crawler will fetch a page per link it follows.
//! - A redirect is another request. So is a `robots.txt` lookup.
//!
//! Every one of those went straight past the lane's semaphore, so a single feed
//! could open a hundred connections to one publisher while the meter read two.
//! That is not a tuning problem; it is the politeness guarantee not existing for
//! most of what rssa actually sends.
//!
//! Here, it is impossible to route around by not being a downloader — anything
//! holding an [`HttpClientRef`] is subject to it, which is everything.
//!
//! # The lane's limit still exists, and must
//!
//! They are different limits and removing either reintroduces a real bug.
//!
//! The lane's is **admission**: it is taken *before* the global permit, so a
//! task never holds a global slot while queuing for a host slot. Without it,
//! twenty feeds on one publisher take the whole global budget and stall every
//! other host — sixteen slots held while two fetches are on the wire.
//!
//! This one is **politeness**: what the publisher's server actually sees.
//!
//! # Where it sits in the stack
//!
//! Inside the cache and outside everything else:
//!
//! ```text
//! cache -> politeness -> robots -> redirects -> transport
//! ```
//!
//! Inside the cache because a hit sends nothing, and making it wait for a slot
//! would be queuing for permission to not make a request. Outside robots
//! because a `robots.txt` lookup *is* a request to that host and should count
//! as one.

use async_trait::async_trait;
use rssa_core::plugin::{HttpClient, HttpClientRef, HttpRequest, HttpResponse};
use rssa_core::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};
use url::Url;

/// How many hosts to keep permits for.
///
/// The same bound, and the same reason, as the lane's map: a crawl discovers
/// hosts from other people's markup, and a map that only grows is a slow leak
/// in a process meant to run for months. Eviction is safe because a host being
/// fetched right now holds an `Arc` and survives losing its map entry — the
/// worst case is that a host briefly gets a fresh semaphore, which is a moment
/// of extra concurrency rather than a fault.
const MAX_TRACKED_HOSTS: usize = 4096;

pub struct PolitenessClient {
    inner: HttpClientRef,
    limit: usize,
    per_host: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl PolitenessClient {
    pub fn new(inner: HttpClientRef, limit: usize) -> Self {
        Self {
            inner,
            // Zero would deadlock every request rather than disabling the
            // limit, which is the kind of configuration mistake that looks like
            // a hang. `Config::validate` refuses it too; this is the belt.
            limit: limit.max(1),
            per_host: Mutex::new(HashMap::new()),
        }
    }

    async fn permit_for(&self, host: &str) -> Arc<Semaphore> {
        let mut map = self.per_host.lock().await;
        if map.len() >= MAX_TRACKED_HOSTS && !map.contains_key(host) {
            map.clear();
        }
        map.entry(host.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.limit)))
            .clone()
    }
}

#[async_trait]
impl HttpClient for PolitenessClient {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse> {
        // Keyed by host WITH the port, matching how a domain is keyed
        // everywhere else: `example.com:8080` and `example.com` are different
        // servers, and sharing a limit between them would throttle one for the
        // other's traffic.
        let host = match url.host_str() {
            Some(h) => match url.port() {
                Some(port) => format!("{}:{port}", h.to_ascii_lowercase()),
                None => h.to_ascii_lowercase(),
            },
            // No host to be polite to. `FetchableUrl` refuses these at the
            // source, so this is a plugin passing something odd — let it
            // through to the transport, which will say what is wrong with it.
            None => return self.inner.get(url, req).await,
        };

        let semaphore = self.permit_for(&host).await;
        // Held across the whole request, including reading the body: a server
        // is still serving us until the last byte, and releasing on headers
        // would let N+1 responses stream at once.
        let _permit = semaphore.acquire().await;
        self.inner.get(url, req).await
    }
}
