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
pub struct FakeHttpClient {
    responses: std::collections::HashMap<String, HttpResponse>,
}

impl FakeHttpClient {
    pub fn new() -> Self {
        Self {
            responses: Default::default(),
        }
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
    async fn get(&self, url: &Url, _req: HttpRequest) -> Result<HttpResponse> {
        self.responses
            .get(url.as_str())
            .cloned()
            .ok_or_else(|| Error::plugin("http", anyhow::anyhow!("no canned response for {url}")))
    }
}

/// Duration helper for plugins that expose their own timeouts.
pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}
