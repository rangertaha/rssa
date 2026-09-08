//! WebSub discovery: finding the hub a feed publishes through.
//!
//! # What is being looked for
//!
//! A feed that supports push declares two links:
//!
//! - `rel="hub"` — where to subscribe.
//! - `rel="self"` — the feed's **canonical** URL, which is the topic the hub
//!   publishes under.
//!
//! Both may appear in the document (an `<atom:link>` in RSS, a `<link>` in
//! Atom, a `<link>` in the `<head>` of HTML) or in HTTP `Link:` headers. The
//! headers take precedence, which is what the specification says and also what
//! is useful: a publisher moving hubs updates the header long before the
//! cached document catches up.
//!
//! # The mistake this module exists to avoid
//!
//! **`rel="self"` is not the URL you fetched.** A feed is commonly reachable at
//! several addresses — with and without `www`, with a tracking query, through a
//! redirect — and the hub publishes under exactly one of them. Subscribing with
//! the URL rssa happens to poll is accepted by the hub, verified successfully,
//! and then **never delivers anything**. It fails by going quiet, which is the
//! hardest failure to notice, so the canonical URL is taken from the feed's own
//! declaration and never assumed.
//!
//! If a feed declares a hub but no `self`, there is nothing to subscribe to and
//! this returns `None` rather than guessing.

use url::Url;

/// A feed's push endpoints, as the feed itself declares them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// Where to send the subscription.
    pub hub: Url,
    /// The topic the hub publishes under — the feed's canonical address.
    pub topic: Url,
}

/// Parse `Link:` headers for `rel="hub"` and `rel="self"`.
///
/// The header is a comma-separated list of `<url>; rel="…"; …`, and a single
/// entry may carry several relations (`rel="self alternate"`), which is why the
/// relation is split on whitespace rather than compared whole.
fn from_link_headers(headers: &[String], base: &Url) -> (Option<Url>, Option<Url>) {
    let mut hub = None;
    let mut topic = None;

    for header in headers {
        for entry in header.split(',') {
            let mut parts = entry.split(';');
            let Some(target) = parts.next() else { continue };
            let target = target.trim().trim_start_matches('<').trim_end_matches('>');
            let Ok(url) = base.join(target) else { continue };

            for param in parts {
                let Some((key, value)) = param.split_once('=') else {
                    continue;
                };
                if key.trim() != "rel" {
                    continue;
                }
                let value = value.trim().trim_matches('"');
                for rel in value.split_whitespace() {
                    match rel {
                        "hub" if hub.is_none() => hub = Some(url.clone()),
                        "self" if topic.is_none() => topic = Some(url.clone()),
                        _ => {}
                    }
                }
            }
        }
    }
    (hub, topic)
}

/// Parse a feed or HTML document for `rel="hub"` and `rel="self"`.
///
/// Deliberately not an XML parse. RSS carries these as `<atom:link>` in a
/// namespace the feed may declare under any prefix, Atom carries them as
/// `<link>`, and HTML carries them in `<head>` — three grammars for one fact.
/// A scan for the attributes finds all three and cannot be broken by a prefix
/// nobody anticipated.
fn from_document(document: &str, base: &Url) -> (Option<Url>, Option<Url>) {
    let mut hub = None;
    let mut topic = None;

    for tag in document.split('<').take(4000) {
        if !tag.contains("link") {
            continue;
        }
        let Some(rel) = attribute(tag, "rel") else {
            continue;
        };
        let Some(href) = attribute(tag, "href") else {
            continue;
        };
        let Ok(url) = base.join(&href) else { continue };

        for value in rel.split_whitespace() {
            match value {
                "hub" if hub.is_none() => hub = Some(url.clone()),
                "self" if topic.is_none() => topic = Some(url.clone()),
                _ => {}
            }
        }
    }
    (hub, topic)
}

/// The value of `name="…"` or `name='…'` in a tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let at = tag.find(&format!("{name}="))?;
    let rest = &tag[at + name.len() + 1..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let end = rest[1..].find(quote)?;
    Some(rest[1..1 + end].to_string())
}

/// Find a feed's push endpoints, headers first.
///
/// `base` is the URL actually fetched, used to resolve relative hrefs. Returns
/// `None` unless BOTH a hub and a canonical topic were found: a hub with no
/// topic cannot be subscribed to, and guessing the topic is the failure this
/// module exists to prevent.
pub fn discover(document: &str, link_headers: &[String], base: &Url) -> Option<Endpoints> {
    let (header_hub, header_topic) = from_link_headers(link_headers, base);
    let (doc_hub, doc_topic) = from_document(document, base);

    // Headers win. A publisher changing hubs updates the header long before a
    // cached document follows.
    let hub = header_hub.or(doc_hub)?;
    let topic = header_topic.or(doc_topic)?;
    Some(Endpoints { hub, topic })
}

// ------------------------------------------------------------------ sending
//
// Subscribing is a form POST to somebody else's hub. It gets its own client
// rather than the shared `HttpClientRef` for two reasons, and both are worth
// stating because "use the shared stack" is otherwise the right instinct:
//
// The shared client is `get`-only by design — it exists to enforce a crawler's
// obligations (robots.txt on every hop, no redirect following, a body cap,
// conditional headers), and none of those describe a POST to an API endpoint. A
// hub is not a page being crawled; `robots.txt` says nothing about it and
// asking would be a request per subscribe for an answer that cannot apply.
//
// The webhook exporter set the precedent for exactly this shape, including
// `redirect::Policy::none()`: a hub that answers a 3xx has moved, and following
// it would send our callback URL and shared secret to a host the feed never
// named.

use rssa_core::{Error, Result};
use std::time::Duration;

const NAME: &str = "websub";

/// What to ask a hub for.
pub struct Subscribe<'a> {
    pub hub: &'a str,
    /// The feed's canonical URL — the hub matches on this.
    pub topic: &'a str,
    /// Where the hub should call back. Must be reachable from the internet.
    pub callback: &'a str,
    /// Shared secret for the delivery HMAC. Never logged.
    pub secret: &'a str,
    /// How many seconds of lease to ask for. A hub may grant less.
    pub lease_seconds: u64,
}

/// Ask a hub to start, or renew, a subscription.
///
/// **Renewal is the same request.** WebSub has no distinct renew verb: sending
/// `subscribe` again for a topic already subscribed extends the lease, and the
/// hub re-verifies through the callback exactly as it did the first time. So
/// there is one function, and the sweep's renewal path is a second call to it.
///
/// A 2xx means the hub **accepted the request**, not that the subscription is
/// live. Verification arrives separately, at the callback, possibly seconds
/// later — which is the whole reason `pending` is a state rather than a moment.
pub async fn subscribe(request: Subscribe<'_>) -> Result<()> {
    send("subscribe", request).await
}

/// Ask a hub to stop delivering.
///
/// Called when a feed stops advertising a hub, or is deleted. Best-effort: a
/// hub that refuses leaves deliveries arriving for a subscription rssa no longer
/// wants, and those are already discarded at the callback.
pub async fn unsubscribe(request: Subscribe<'_>) -> Result<()> {
    send("unsubscribe", request).await
}

async fn send(mode: &str, request: Subscribe<'_>) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent(rssa_core::config::HttpConfig::default().user_agent)
        .timeout(Duration::from_secs(20))
        // A hub that answers a 3xx has moved. Following it would hand the
        // callback URL and the shared secret to a host the feed never named.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("building the client: {e}")))?;

    // Encoded through `url`, which is already a dependency, rather than pulling
    // in reqwest's form feature for five fields.
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("hub.mode", mode)
        .append_pair("hub.topic", request.topic)
        .append_pair("hub.callback", request.callback)
        .append_pair("hub.secret", request.secret)
        .append_pair("hub.lease_seconds", &request.lease_seconds.to_string())
        .finish();

    let response = client
        .post(request.hub)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        // Transient: a hub that is down comes back, and a subscription that
        // failed to send is retried by the next sweep rather than abandoned.
        .map_err(|e| Error::transient(NAME, anyhow::anyhow!("{mode} to {}: {e}", request.hub)))?;

    let status = response.status();
    if status.is_success() {
        return Ok(());
    }

    // The body carries the hub's own explanation, and it is the only thing that
    // tells "this topic has no hub here" from "you are rate limited". Truncated,
    // because it lands in `subscription.last_error` and is shown in a table.
    let body = response.text().await.unwrap_or_default();
    let detail: String = body.trim().chars().take(200).collect();

    if status.is_server_error() || status.as_u16() == 429 {
        return Err(Error::transient(
            NAME,
            anyhow::anyhow!("{mode} to {}: {status} {detail}", request.hub),
        ));
    }
    Err(Error::plugin(
        NAME,
        anyhow::anyhow!("{mode} to {}: {status} {detail}", request.hub),
    ))
}
