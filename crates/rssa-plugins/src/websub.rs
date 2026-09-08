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
