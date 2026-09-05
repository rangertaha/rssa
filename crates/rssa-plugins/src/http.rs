//! The shared HTTP client.
//!
//! Downloaders receive this rather than building their own, so the user agent,
//! timeouts, redirect policy, body cap and conditional-request handling are
//! applied uniformly and configured in one place.

use async_trait::async_trait;
use rssa_core::config::HttpConfig;
use rssa_core::plugin::{HttpClient, HttpRequest, HttpResponse};
use rssa_core::{Error, Result};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// A `reqwest`-backed [`HttpClient`].
pub struct ReqwestClient {
    client: reqwest::Client,
    max_body_bytes: usize,
}

impl ReqwestClient {
    pub fn new(cfg: &HttpConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(&cfg.user_agent)
            .timeout(cfg.timeout)
            .connect_timeout(cfg.connect_timeout)
            .redirect(reqwest::redirect::Policy::limited(cfg.max_redirects))
            .build()
            .map_err(|e| Error::Http(format!("building the HTTP client: {e}")))?;
        Ok(Self {
            client,
            max_body_bytes: cfg.max_body_bytes,
        })
    }
}

#[async_trait]
impl HttpClient for ReqwestClient {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse> {
        let mut request = self.client.get(url.clone());

        // Conditional request: an unchanged feed then costs one 304 and no body.
        if let Some(etag) = &req.etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(lm) = &req.last_modified {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, lm);
        }
        if let Some(accept) = &req.accept {
            request = request.header(reqwest::header::ACCEPT, accept);
        }

        // Plugin-supplied headers last, so a downloader can override the
        // defaults above when an endpoint insists on something unusual.
        for (name, value) in &req.headers {
            // Validate here rather than letting reqwest fail at send time: the
            // error then names the header the user actually mistyped. The value
            // is deliberately left out of it — these carry API keys.
            let name = reqwest::header::HeaderName::try_from(name.as_str()).map_err(|_| {
                Error::plugin("http", anyhow::anyhow!("invalid header name {name:?}"))
            })?;
            let value = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
                Error::plugin("http", anyhow::anyhow!("invalid value for header {name:?}"))
            })?;
            request = request.header(name, value);
        }

        let response = request.send().await.map_err(|e| {
            // Timeouts, connection resets and DNS failures deserve a retry;
            // a malformed URL does not.
            if e.is_timeout() || e.is_connect() || e.is_request() {
                Error::transient("http", anyhow::anyhow!("{url}: {e}"))
            } else {
                Error::plugin("http", anyhow::anyhow!("{url}: {e}"))
            }
        })?;

        let status = response.status();
        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get(&name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let etag = header(reqwest::header::ETAG);
        let last_modified = header(reqwest::header::LAST_MODIFIED);
        let content_type = header(reqwest::header::CONTENT_TYPE);
        let final_url = response.url().clone();

        if status.as_u16() == 304 {
            return Ok(HttpResponse {
                status: 304,
                body: Vec::new(),
                etag,
                last_modified,
                content_type,
                final_url,
            });
        }

        if status.is_server_error() || status.as_u16() == 429 {
            return Err(Error::transient(
                "http",
                anyhow::anyhow!("{url}: server returned {status}"),
            ));
        }
        if !status.is_success() {
            return Err(Error::plugin(
                "http",
                anyhow::anyhow!("{url}: returned {status}"),
            ));
        }

        // Refuse an oversized body before it is buffered, when the server
        // declares one, and truncate defensively when it does not.
        if let Some(len) = response.content_length() {
            if len as usize > self.max_body_bytes {
                return Err(Error::plugin(
                    "http",
                    anyhow::anyhow!(
                        "{url}: body is {len} bytes, over the {} byte limit",
                        self.max_body_bytes
                    ),
                ));
            }
        }

        let body = read_capped(response, self.max_body_bytes, url).await?;

        Ok(HttpResponse {
            status: status.as_u16(),
            body,
            etag,
            last_modified,
            content_type,
            final_url,
        })
    }
}

/// Stream a body, stopping if it exceeds the cap, so a server that lies about
/// (or omits) `Content-Length` cannot exhaust memory.
async fn read_capped(mut response: reqwest::Response, cap: usize, url: &Url) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| Error::transient("http", anyhow::anyhow!("{url}: {e}")))?
    {
        if body.len() + chunk.len() > cap {
            return Err(Error::plugin(
                "http",
                anyhow::anyhow!("{url}: body exceeds the {cap} byte limit"),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Wraps another client and refuses anything the host's robots.txt disallows.
///
/// This sits in front of every downloader rather than inside each one, so a
/// third-party plugin honours robots.txt without having to remember to — and
/// so `[http].respect_robots` is a property of the system, not a convention.
pub struct RobotsAwareClient {
    inner: Arc<dyn HttpClient>,
    robots: crate::robots::Robots,
}

impl RobotsAwareClient {
    pub fn new(inner: Arc<dyn HttpClient>, user_agent: impl Into<String>) -> Self {
        let robots = crate::robots::Robots::new(inner.clone(), user_agent);
        Self { inner, robots }
    }
}

#[async_trait]
impl HttpClient for RobotsAwareClient {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse> {
        // robots.txt itself is always fetchable; asking permission to ask
        // permission does not terminate.
        if url.path() != "/robots.txt" && !self.robots.allows(url).await {
            return Err(Error::plugin(
                "robots",
                anyhow::anyhow!(
                    "{url} is disallowed by that host's robots.txt \
                     (set http.respect_robots = false to override)"
                ),
            ));
        }
        self.inner.get(url, req).await
    }
}

/// An [`HttpClient`] that serves canned responses. For tests, so downloader
/// behaviour can be exercised without a network.
///
/// It also records every request, because some of what a downloader does is
/// only visible in what it *sends* — an API key header that never leaves the
/// process looks exactly like one that was never configured.
pub struct FakeHttpClient {
    responses: std::collections::HashMap<String, HttpResponse>,
    state: std::sync::Mutex<FakeState>,
    /// An await point inside the request, so a test can have several callers
    /// genuinely in flight at once. Without it every fake request completes
    /// before the next caller starts, and a single-flight test passes against
    /// code that has no single-flight at all.
    delay: Option<Duration>,
}

#[derive(Default)]
struct FakeState {
    /// Transient failures still owed per URL, so a test can make a fetch blip
    /// once and then succeed — the shape caching has to survive.
    failures: std::collections::HashMap<String, usize>,
    requests: Vec<(Url, HttpRequest)>,
}

impl FakeHttpClient {
    pub fn new() -> Self {
        Self {
            responses: Default::default(),
            state: Default::default(),
            delay: None,
        }
    }

    /// Make every request take `delay`, so concurrent callers overlap.
    pub fn slow(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    /// Owe `count` transient failures for `url` from now on.
    ///
    /// The builder form takes `self` by value, which is no use once the client
    /// is behind an `Arc` — and "a host that answered, then stopped answering"
    /// is exactly the sequence caching has to survive.
    pub fn fail_next(&self, url: &str, count: usize) {
        self.state
            .lock()
            .expect("the fake client's lock is never poisoned")
            .failures
            .insert(url.to_string(), count);
    }

    /// Fail the next `count` requests for `url` transiently, as a timeout or a
    /// 5xx would, before serving whatever else is configured.
    pub fn failing_transiently(self, url: &str, count: usize) -> Self {
        self.state
            .lock()
            .expect("the fake client's lock is never poisoned")
            .failures
            .insert(url.to_string(), count);
        self
    }

    /// Every request made, in order.
    pub fn requests(&self) -> Vec<(Url, HttpRequest)> {
        self.state
            .lock()
            .expect("the fake client's lock is never poisoned")
            .requests
            .clone()
    }

    /// How many times `url` was requested.
    pub fn request_count(&self, url: &str) -> usize {
        self.state
            .lock()
            .expect("the fake client's lock is never poisoned")
            .requests
            .iter()
            .filter(|(u, _)| u.as_str() == url)
            .count()
    }

    /// Forget every request recorded so far.
    pub fn reset_requests(&self) {
        self.state
            .lock()
            .expect("the fake client's lock is never poisoned")
            .requests
            .clear();
    }

    pub fn with(mut self, url: &str, body: impl Into<Vec<u8>>, content_type: &str) -> Self {
        let parsed = Url::parse(url).expect("valid test URL");
        self.responses.insert(
            url.to_string(),
            HttpResponse {
                status: 200,
                body: body.into(),
                etag: None,
                last_modified: None,
                content_type: Some(content_type.to_string()),
                final_url: parsed,
            },
        );
        self
    }

    pub fn with_not_modified(mut self, url: &str) -> Self {
        let parsed = Url::parse(url).expect("valid test URL");
        self.responses.insert(
            url.to_string(),
            HttpResponse {
                status: 304,
                body: Vec::new(),
                etag: None,
                last_modified: None,
                content_type: None,
                final_url: parsed,
            },
        );
        self
    }
}

impl Default for FakeHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl HttpClient for FakeHttpClient {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        {
            let mut state = self
                .state
                .lock()
                .expect("the fake client's lock is never poisoned");
            state.requests.push((url.clone(), req));

            if let Some(owed) = state.failures.get_mut(url.as_str()) {
                if *owed > 0 {
                    *owed -= 1;
                    return Err(Error::transient(
                        "http",
                        anyhow::anyhow!("{url}: simulated network failure"),
                    ));
                }
            }
        }

        self.responses
            .get(url.as_str())
            .cloned()
            // A URL with no canned response stands in for a 404: an answer, and
            // a permanent one.
            .ok_or_else(|| Error::plugin("http", anyhow::anyhow!("no canned response for {url}")))
    }
}

/// Duration helper for plugins that expose their own timeouts.
pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}
