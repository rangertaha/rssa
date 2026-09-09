//! The shared HTTP client.
//!
//! Downloaders receive this rather than building their own, so the user agent,
//! timeouts, redirect policy, body cap and conditional-request handling are
//! applied uniformly and configured in one place.

use async_trait::async_trait;
use rssa_core::config::HttpConfig;
use rssa_core::plugin::{HttpClient, HttpClientRef, HttpRequest, HttpResponse};
use rssa_core::{Error, Result};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// A `reqwest`-backed [`HttpClient`].
pub struct ReqwestClient {
    client: reqwest::Client,
    max_body_bytes: usize,
    /// Which browser to present as, per host. See `crate::agents`.
    agents: crate::agents::UserAgents,
}

impl ReqwestClient {
    pub fn new(cfg: &HttpConfig) -> Result<Self> {
        // Redirects are NOT followed here — `PolicedClient` follows them one hop
        // at a time so that each hop can be checked. reqwest following them
        // internally made the whole chain invisible: only the URL the caller
        // named was checked against robots.txt, so a `302` to a `Disallow`ed
        // path was fetched, parsed and stored on every poll; and reqwest strips
        // only `Authorization`-family headers on a cross-host redirect, so the
        // `X-Api-Key` that `jsonapi` documents as the place to put a key was
        // re-sent to whatever host the endpoint named.
        // `user_agents` is resolved once here rather than per request: the
        // shipped list is a constant and building it per fetch would be a
        // hundred allocations a second to answer a question whose answer never
        // changes.
        let agents = if cfg.user_agents.iter().any(|a| a == "default") {
            crate::agents::UserAgents::shipped(&cfg.user_agent)
        } else {
            crate::agents::UserAgents::new(&cfg.user_agent, cfg.user_agents.clone())
        };

        let client = reqwest::Client::builder()
            .user_agent(&cfg.user_agent)
            .timeout(cfg.timeout)
            .connect_timeout(cfg.connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Http(format!("building the HTTP client: {e}")))?;
        Ok(Self {
            client,
            max_body_bytes: cfg.max_body_bytes,
            agents,
        })
    }
}

/// Put the conditional, accept and plugin headers on a request.
///
/// **Plugin headers REPLACE.** They are collected into a `HeaderMap` and
/// applied with `headers()`, not added one at a time with `header()`, which
/// appends: a plugin setting `Accept: application/vnd.github+json` did not
/// override the downloader's `application/json`, both went on the wire, the
/// server answered with its default representation, and `items_path` then
/// failed to find its array on every poll. "Plugin headers last, so a
/// downloader can override the defaults" was a comment rather than a
/// behaviour, and a fake that records an `HttpRequest` cannot tell the
/// difference — which is why this is a function a test can build.
fn apply_headers(
    mut request: reqwest::RequestBuilder,
    req: &HttpRequest,
) -> Result<reqwest::RequestBuilder> {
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

    let overrides = header_overrides(&req.headers)?;
    if !overrides.is_empty() {
        request = request.headers(overrides);
    }

    Ok(request)
}

/// Turn configured headers into a map that REPLACES what is already set.
///
/// Every plugin that sends a request goes through this — the downloaders via
/// `apply_headers`, the webhook exporter directly. Adding them one at a time
/// with `RequestBuilder::header` appends instead, so an `Accept` or a
/// `Content-Type` the operator configured joined the plugin's own rather than
/// replacing it and the server picked whichever it liked. That was fixed for
/// the downloaders and left standing in the webhook, which is why the map is
/// built here rather than in each caller.
///
/// Names and values are validated here rather than at send time, so the error
/// names the header the user actually mistyped. The value is deliberately left
/// out of the message — these carry API keys.
pub fn header_overrides(
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<reqwest::header::HeaderMap> {
    let mut out = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        // `Error::config`, not `Error::plugin`: these come out of
        // `[downloaders.*.headers]` in `config.toml`, so a typo here is the
        // operator's and must not be charged to the publisher. As a plugin
        // error it read as "their server refused us" — a space in a header name
        // failed every fetch and walked each affected feed to the six-hour
        // backoff cap, recorded against the publisher's URL.
        let name = reqwest::header::HeaderName::try_from(name.as_str())
            .map_err(|_| Error::config(format!("invalid header name {name:?}")))?;
        let value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| Error::config(format!("invalid value for header {name:?}")))?;
        out.insert(name, value);
    }
    Ok(out)
}

#[async_trait]
impl HttpClient for ReqwestClient {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse> {
        let mut request = self.client.get(url.clone());
        // Per host, overriding the client default. Only when a pool is
        // configured — otherwise the builder's `user_agent` stands and this
        // adds nothing.
        if self.agents.rotates() {
            request = request.header(reqwest::header::USER_AGENT, self.agents.for_url(url));
        }
        let request = apply_headers(request, &req)?;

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
        // `get_all`, not `get`: a server may send several `Link:` headers, and
        // taking only the first would drop `rel="self"` whenever it followed
        // `rel="hub"` in a separate header — which produces a subscription the
        // hub verifies and never delivers to.
        let links: Vec<String> = response
            .headers()
            .get_all(reqwest::header::LINK)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::to_owned)
            .collect();
        let final_url = response.url().clone();

        if status.as_u16() == 304 {
            return Ok(HttpResponse {
                status: 304,
                body: Vec::new(),
                etag,
                last_modified,
                content_type,
                links,
                final_url,
            });
        }

        // A redirect is returned rather than followed, with `final_url` pointing
        // at the target. The caller decides whether that target may be fetched.
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|l| url.join(l).ok());
            return match location {
                Some(target) => Ok(HttpResponse {
                    status: status.as_u16(),
                    body: Vec::new(),
                    etag,
                    last_modified,
                    content_type,
                    links,
                    final_url: target,
                }),
                None => Err(Error::plugin(
                    "http",
                    anyhow::anyhow!("{url}: returned {status} with no usable Location"),
                )),
            };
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
            links,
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

/// Follows redirects one hop at a time, applying policy to every hop.
///
/// This sits in front of every downloader rather than inside each one, so a
/// third-party plugin honours robots.txt without having to remember to — and so
/// `[http].respect_robots` is a property of the system, not a convention.
///
/// **Why it owns the redirect loop.** It used to check the URL it was handed
/// and then delegate to a client that followed redirects internally, which made
/// the rest of the chain invisible. Two things went wrong there, and both are
/// the same mistake: a policy that sees only the first hop is not a policy.
///
/// - A feed at an allowed path that `302`s to a `Disallow`ed one was fetched,
///   parsed and stored — on every poll, with `respect_robots` on and reporting
///   itself obeyed.
/// - Plugin-supplied headers went wherever the chain led. reqwest strips
///   `Authorization`, `Cookie` and `Proxy-Authorization` across origins but
///   nothing else, and `jsonapi` documents its `headers` table as the place to
///   put an API key. A redirect to another host took the key with it.
///
/// Now each hop is checked before it is requested, and headers the plugin
/// supplied are dropped the moment the origin changes.
pub struct PolicedClient {
    inner: Arc<dyn HttpClient>,
    robots: Option<crate::robots::Robots>,
    max_redirects: usize,
}

impl PolicedClient {
    /// Follow redirects, without a robots.txt check.
    ///
    /// What `[http].respect_robots = false` gets: the hop loop is still needed,
    /// because the client underneath does not follow redirects at all.
    pub fn new(inner: Arc<dyn HttpClient>, max_redirects: usize) -> Self {
        Self {
            inner,
            robots: None,
            max_redirects,
        }
    }

    /// Check every hop against the host's robots.txt.
    ///
    /// The robots fetcher gets a redirect-following client of its own, not the
    /// bare transport. `https://example.com/robots.txt` redirecting to
    /// `https://www.example.com/robots.txt` is close to universal, and a client
    /// that does not follow it reads the 301 as "the host answered and has no
    /// rules" — cached for the full six hours as allow-everything. A host whose
    /// file says `Disallow: /` would then be crawled with `respect_robots` on
    /// and reporting itself obeyed: the same defect this type exists to
    /// prevent, moved from the feed URL to the robots URL.
    ///
    /// No robots check on that inner client, which would not terminate.
    pub fn with_robots(mut self, user_agent: impl Into<String>) -> Self {
        let fetcher = Arc::new(PolicedClient::new(self.inner.clone(), self.max_redirects));
        self.robots = Some(crate::robots::Robots::new(fetcher, user_agent));
        self
    }

    async fn allowed(&self, url: &Url) -> Result<()> {
        let Some(robots) = &self.robots else {
            return Ok(());
        };
        // robots.txt itself is always fetchable; asking permission to ask
        // permission does not terminate.
        if url.path() == "/robots.txt" || robots.allows(url).await {
            return Ok(());
        }
        Err(Error::plugin(
            "robots",
            anyhow::anyhow!(
                "{url} is disallowed by that host's robots.txt \
                 (set http.respect_robots = false to override)"
            ),
        ))
    }
}

/// The 3xx codes that actually mean "look somewhere else".
///
/// **Not every 3xx is a redirect**, and treating the range as if it were is a
/// mistake that cost every feed in the system. `304 Not Modified` is the
/// documented steady state of a polled feed — it is what a conditional request
/// is *for* — and a `300..400` check swallowed it: the loop took `final_url`,
/// which for a 304 is the URL just requested, re-sent the identical conditional
/// request, and after `max_redirects` rounds failed the run with a permanent
/// error. Every feed that had been fetched once broke on its next unchanged
/// poll, having hammered the publisher six times on the way.
///
/// `305` and `306` are excluded too: one is `Use Proxy` (deprecated, never to
/// be honoured automatically) and the other is unused.
fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Two URLs share an origin when scheme, host and port all match.
fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

#[async_trait]
impl HttpClient for PolicedClient {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse> {
        let mut current = url.clone();
        let mut request = req;

        for _ in 0..=self.max_redirects {
            self.allowed(&current).await?;
            let response = self.inner.get(&current, request.clone()).await?;

            if !is_redirect(response.status) {
                return Ok(response);
            }

            let next = response.final_url.clone();
            // Cross-origin: the headers the plugin supplied were addressed to
            // the host it named, not to whatever that host points at.
            if !same_origin(&current, &next) && !request.headers.is_empty() {
                tracing::debug!(
                    from = %current, to = %next,
                    "dropping plugin headers across a redirect to another origin"
                );
                request.headers.clear();
            }
            current = next;
        }

        Err(Error::plugin(
            "http",
            anyhow::anyhow!(
                "{url}: more than {} redirects; the last was to {current}",
                self.max_redirects
            ),
        ))
    }
}

/// The client stack a downloader should actually be given.
///
/// One function, so there is one stack. It used to be assembled inline inside
/// `Engine::new` and nowhere else, which meant tests wired a bare transport —
/// or a `FakeHttpClient` — straight into `FetchCtx` and never exercised the
/// policy layer at all. That is why a change that broke **every feed in the
/// system** on its second poll (a `300..400` check swallowing `304 Not
/// Modified`) passed the whole suite: the only 304 test bypassed the layer the
/// change was in.
///
/// Tests that want a canned transport should wrap it with [`policed`] rather
/// than substituting it, so the redirect loop, the robots check and the
/// header-stripping rule are on the test path by construction.
pub fn build(cfg: &rssa_core::config::HttpConfig) -> Result<HttpClientRef> {
    let transport: HttpClientRef = Arc::new(ReqwestClient::new(cfg)?);
    Ok(policed(transport, cfg))
}

/// Wrap a transport in the policy layer, honouring `cfg`.
///
/// Split from [`build`] so a test can supply its own transport and still get
/// the real policy stack.
pub fn policed(transport: HttpClientRef, cfg: &rssa_core::config::HttpConfig) -> HttpClientRef {
    let policed = PolicedClient::new(transport, cfg.max_redirects);
    let policed: HttpClientRef = if cfg.respect_robots {
        Arc::new(policed.with_robots(cfg.user_agent.clone()))
    } else {
        tracing::warn!("http.respect_robots is off; rssa will fetch disallowed paths");
        Arc::new(policed)
    };

    // Politeness OUTSIDE the policy layer but INSIDE the cache.
    //
    // Outside robots, because a `robots.txt` lookup is itself a request to that
    // host and should count as one. Inside the cache, because a hit sends
    // nothing — waiting for a slot there would be queuing for permission not to
    // make a request.
    let polite: HttpClientRef = Arc::new(crate::politeness::PolitenessClient::new(
        policed,
        cfg.per_host_requests,
    ));

    // The cache goes OUTSIDE everything, so a hit costs nothing at all — no
    // permit, no robots lookup, no redirect loop, no request. A miss falls
    // through to the full stack, so nothing below is skipped for any request
    // that actually reaches the network.
    Arc::new(crate::cache::CachingClient::new(polite, cfg.cache.clone()))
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
                links: Vec::new(),
                final_url: parsed,
            },
        );
        self
    }

    /// Answer `url` with `Link:` headers as well as a body.
    ///
    /// WebSub discovery reads headers *and* the document, and the headers win.
    /// Without this the fake could only exercise the losing half.
    pub fn with_links(
        mut self,
        url: &str,
        body: impl Into<Vec<u8>>,
        content_type: &str,
        links: &[&str],
    ) -> Self {
        let parsed = Url::parse(url).expect("valid test URL");
        self.responses.insert(
            url.to_string(),
            HttpResponse {
                status: 200,
                body: body.into(),
                etag: None,
                last_modified: None,
                content_type: Some(content_type.to_string()),
                links: links.iter().map(|l| (*l).to_string()).collect(),
                final_url: parsed,
            },
        );
        self
    }

    /// Answer `url` with a redirect to `target`.
    ///
    /// The response carries `final_url = target`, which is the contract
    /// [`HttpResponse::final_url`] declares for a 3xx: where it points, already
    /// resolved. `PolicedClient` is what follows it.
    pub fn redirecting(mut self, url: &str, target: &str) -> Self {
        let target = Url::parse(target).expect("valid test URL");
        self.responses.insert(
            url.to_string(),
            HttpResponse {
                status: 302,
                body: Vec::new(),
                etag: None,
                last_modified: None,
                content_type: None,
                links: Vec::new(),
                final_url: target,
            },
        );
        self
    }

    /// Answer `url` with a body **and an ETag**, and honour a conditional
    /// request for it.
    ///
    /// Without this the fake could not exercise revalidation at all: a canned
    /// response with no validator means the cache has nothing to ask with, so
    /// every "does it revalidate?" test would silently be testing the
    /// unconditional path instead.
    pub fn with_etag(
        mut self,
        url: &str,
        body: impl Into<Vec<u8>>,
        content_type: &str,
        etag: &str,
    ) -> Self {
        let parsed = Url::parse(url).expect("valid test URL");
        self.responses.insert(
            url.to_string(),
            HttpResponse {
                status: 200,
                body: body.into(),
                etag: Some(etag.to_string()),
                last_modified: None,
                content_type: Some(content_type.to_string()),
                links: Vec::new(),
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
            state.requests.push((url.clone(), req.clone()));
        }

        let response = self
            .responses
            .get(url.as_str())
            .cloned()
            // A URL with no canned response stands in for a 404: an answer, and
            // a permanent one.
            .ok_or_else(|| {
                Error::plugin("http", anyhow::anyhow!("no canned response for {url}"))
            })?;

        // Honour a conditional request, the way a real origin does. A fake that
        // ignored `If-None-Match` would answer 200 to every revalidation, and a
        // test asserting "an unchanged page costs no body" would pass against a
        // client that never sent a validator at all.
        if let (Some(asked), Some(have)) = (&req.etag, &response.etag) {
            if asked == have {
                return Ok(HttpResponse {
                    status: 304,
                    body: Vec::new(),
                    content_type: None,
                    ..response
                });
            }
        }

        Ok(response)
    }
}

/// Duration helper for plugins that expose their own timeouts.
pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}
