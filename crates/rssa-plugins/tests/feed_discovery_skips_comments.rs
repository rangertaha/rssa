//! Discovery finds the article feed and leaves the comment feed alone.
//!
//! # Why this is worth its own file
//!
//! Every WordPress site advertises a comments feed beside its article feed, and
//! a great many advertise one **per post**. They are valid feeds, they parse,
//! and they are never news — so a scan that takes them tracks them, polls them
//! for ever, and fills the object table with readers arguing.
//!
//! It matters at scale rather than on one site: the shipped seed carries 15,428
//! sites with no feed, and `rssa domain scan` exists to be run across them. A
//! scan of twenty found one comments feed, which is a fair rate to project.
//!
//! The risk in the other direction is real too, and is what the last two tests
//! are for: news sites run opinion sections, and a feed of a column called
//! "Comment" is exactly the thing somebody wanted.

use rssa_plugins::downloaders::feed::discover_feed_links;
use url::Url;

fn found(html: &str) -> Vec<String> {
    let base = Url::parse("https://example.com/").expect("a url");
    discover_feed_links(html, &base)
        .into_iter()
        .map(|u| u.to_string())
        .collect()
}

#[test]
fn a_wordpress_page_yields_its_articles_and_not_its_comments() {
    // The exact pair WordPress emits, in the order it emits them.
    let page = r#"<html><head>
      <link rel="alternate" type="application/rss+xml"
            title="Example Herald &raquo; Feed" href="https://example.com/feed/">
      <link rel="alternate" type="application/rss+xml"
            title="Example Herald &raquo; Comments Feed" href="https://example.com/comments/feed/">
    </head></html>"#;

    assert_eq!(
        found(page),
        vec!["https://example.com/feed/".to_string()],
        "the comments feed parses and is never news; tracking it polls a \
         conversation for ever"
    );
}

#[test]
fn a_per_post_comments_feed_is_skipped_too() {
    // An article page advertises comments for that post. A crawl reaching a
    // hundred articles would otherwise register a hundred of these.
    let page = r#"<html><head>
      <link rel="alternate" type="application/rss+xml"
            href="https://example.com/2026/09/a-story/feed/">
      <link rel="alternate" type="application/rss+xml"
            href="https://example.com/?feed=comments-rss2&amp;p=4471">
    </head></html>"#;
    let links = found(page);
    assert!(
        !links.iter().any(|u| u.contains("comments-rss2")),
        "got {links:?}"
    );
}

#[test]
fn a_query_style_post_feed_is_skipped() {
    // `?feed=rss2&p=123` is one post's comments; the bare `?feed=rss2` is the
    // site's articles and must survive. The two differ only by `&p=`.
    let page = r#"<html><head>
      <link rel="alternate" type="application/rss+xml" href="https://example.com/?feed=rss2">
      <link rel="alternate" type="application/rss+xml" href="https://example.com/?feed=rss2&amp;p=99">
    </head></html>"#;
    assert_eq!(
        found(page),
        vec!["https://example.com/?feed=rss2".to_string()],
        "the site's own feed must survive a filter aimed at a post's"
    );
}

#[test]
fn a_section_called_comment_is_not_a_comments_feed() {
    // News sites run opinion sections. `/comment/` is The Guardian's, among
    // others, and a filter that swallowed it would silently drop the feed
    // somebody actually wanted.
    let page = r#"<html><head>
      <link rel="alternate" type="application/rss+xml"
            title="Comment" href="https://example.com/comment/rss">
    </head></html>"#;
    assert_eq!(
        found(page),
        vec!["https://example.com/comment/rss".to_string()],
        "a column called Comment is not a comments feed — the filter must match \
         what a platform emits, not the word"
    );
}

#[test]
fn an_ordinary_feed_is_untouched() {
    // Anti-vacuity: a filter that dropped everything would pass every test
    // above.
    let page = r#"<html><head>
      <link rel="alternate" type="application/atom+xml" href="/index.atom">
      <link rel="alternate" type="application/rss+xml" href="/news/rss.xml">
    </head></html>"#;
    let mut links = found(page);
    links.sort();
    assert_eq!(
        links,
        vec![
            "https://example.com/index.atom".to_string(),
            "https://example.com/news/rss.xml".to_string()
        ]
    );
}
