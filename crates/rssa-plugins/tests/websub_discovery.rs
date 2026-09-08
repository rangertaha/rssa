//! Finding the hub, and the canonical topic that goes with it.
//!
//! The failure this guards is quiet by nature. Subscribing with the wrong topic
//! is **accepted by the hub and verified successfully**, and then simply never
//! delivers — so a feed that looks subscribed silently stops updating. That is
//! worse than not subscribing at all, because polling has been turned off in
//! the belief that push is working.

use rssa_plugins::websub::discover;
use url::Url;

fn base() -> Url {
    Url::parse("https://example.com/blog/feed?utm_source=rssa").expect("a url")
}

const ATOM: &str = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Example</title>
  <link rel="hub" href="https://hub.example.net/" />
  <link rel="self" href="https://example.com/blog/feed" />
  <entry><title>A story</title></entry>
</feed>"#;

/// RSS carries the same two links in the Atom namespace, under whatever prefix
/// the publisher chose.
const RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:a10="http://www.w3.org/2005/Atom">
  <channel>
    <title>Example</title>
    <a10:link rel="hub" href="https://hub.example.net/" />
    <a10:link rel="self" href="https://example.com/blog/feed" />
  </channel>
</rss>"#;

#[test]
fn a_feed_declaring_a_hub_and_a_self_is_subscribable() {
    let found = discover(ATOM, &[], &base()).expect("both links are present");
    assert_eq!(found.hub.as_str(), "https://hub.example.net/");
    assert_eq!(found.topic.as_str(), "https://example.com/blog/feed");
}

#[test]
fn the_topic_is_the_feeds_canonical_url_not_the_one_we_fetched() {
    // Fetched with a tracking parameter the publisher knows nothing about. The
    // hub publishes under the clean URL, and subscribing with ours would be
    // accepted, verified, and then never deliver.
    let found = discover(ATOM, &[], &base()).expect("subscribable");
    assert_ne!(
        found.topic.as_str(),
        base().as_str(),
        "the topic must come from the feed's own rel=self, never from the URL \
         rssa happened to poll — that mistake fails by going quiet"
    );
    assert_eq!(found.topic.as_str(), "https://example.com/blog/feed");
}

#[test]
fn an_rss_feed_using_a_namespace_prefix_is_read_the_same_way() {
    let found = discover(RSS, &[], &base()).expect("a10:link is still a link");
    assert_eq!(found.hub.as_str(), "https://hub.example.net/");
    assert_eq!(found.topic.as_str(), "https://example.com/blog/feed");
}

#[test]
fn link_headers_win_over_the_document() {
    // A publisher moving hubs updates the header first; the document may be
    // cached for hours.
    let headers = vec![
        "<https://newhub.example.net/>; rel=\"hub\"".to_string(),
        "<https://example.com/canonical>; rel=\"self\"".to_string(),
    ];
    let found = discover(ATOM, &headers, &base()).expect("subscribable");
    assert_eq!(found.hub.as_str(), "https://newhub.example.net/");
    assert_eq!(found.topic.as_str(), "https://example.com/canonical");
}

#[test]
fn one_header_entry_may_carry_several_relations() {
    let headers = vec![
        "<https://example.com/canonical>; rel=\"self alternate\", <https://hub.example.net/>; rel=\"hub\""
            .to_string(),
    ];
    let found = discover("", &headers, &base()).expect("subscribable");
    assert_eq!(found.hub.as_str(), "https://hub.example.net/");
    assert_eq!(found.topic.as_str(), "https://example.com/canonical");
}

#[test]
fn a_relative_href_resolves_against_the_url_fetched() {
    let doc = r#"<feed>
      <link rel="hub" href="https://hub.example.net/" />
      <link rel="self" href="/blog/feed" />
    </feed>"#;
    let found = discover(doc, &[], &base()).expect("subscribable");
    assert_eq!(found.topic.as_str(), "https://example.com/blog/feed");
}

#[test]
fn a_hub_with_no_canonical_topic_is_not_subscribable() {
    let doc = r#"<feed><link rel="hub" href="https://hub.example.net/" /></feed>"#;
    assert!(
        discover(doc, &[], &base()).is_none(),
        "without a rel=self there is nothing to subscribe TO, and guessing it \
         produces a subscription that verifies and never delivers"
    );
}

#[test]
fn a_feed_with_no_hub_is_not_subscribable() {
    let doc = r#"<feed><link rel="self" href="https://example.com/blog/feed" /></feed>"#;
    assert!(discover(doc, &[], &base()).is_none());
}

#[test]
fn an_ordinary_feed_declaring_neither_is_left_alone() {
    let doc = r#"<rss><channel><title>No push here</title>
      <link>https://example.com/</link></channel></rss>"#;
    assert!(
        discover(doc, &[], &base()).is_none(),
        "a bare <link> is not a rel=hub, and most feeds have one"
    );
}

#[test]
fn an_alternate_link_is_not_mistaken_for_the_topic() {
    let doc = r#"<html><head>
      <link rel="alternate" type="application/rss+xml" href="https://example.com/other" />
      <link rel="hub" href="https://hub.example.net/" />
      <link rel="self" href="https://example.com/blog/feed" />
    </head></html>"#;
    let found = discover(doc, &[], &base()).expect("subscribable");
    assert_eq!(
        found.topic.as_str(),
        "https://example.com/blog/feed",
        "rel=alternate points at a DIFFERENT document; subscribing to it would \
         deliver someone else's updates"
    );
}
