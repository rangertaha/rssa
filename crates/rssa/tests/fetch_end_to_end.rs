//! The whole product, through the binaries: publish, fetch, read, search, tag.
//!
//! `cli_end_to_end.rs` covers the verbs that only talk to the API. This file
//! covers the thing rssa is for — a daemon that goes to a publisher, stores
//! what it finds, and lets you read it back — with a real HTTP server on the
//! other end and the real `rssa` binary on this one. Nothing is stubbed: the
//! scheduler, the downloader, the pipeline, the store and the CLI's rendering
//! are all the shipped code.

mod daemon;

use daemon::{eventually, Daemon, Origin};

/// Parse `rssa … --json` output, failing loudly when it is not JSON.
fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("expected JSON, got {text:?}: {e}"))
}

#[test]
fn a_feed_is_fetched_and_its_items_are_readable() {
    let origin = Origin::start();
    let rssa = Daemon::start();

    rssa.ok(&[
        "feed",
        "create",
        &origin.url("/feed.xml"),
        "-s",
        "@hourly",
        "-d",
        "feed",
        "--now",
    ]);

    eventually("the items to be stored", || {
        json(&rssa.ok(&["item", "list", "--json"]))
            .as_array()
            .is_some_and(|items| items.len() == 2)
    });

    assert!(origin.hits() > 0, "the daemon must actually have fetched");

    let items = json(&rssa.ok(&["item", "list", "--json"]));
    let titles: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap_or_default())
        .collect();
    assert!(
        titles.contains(&"Grace debugs a moth"),
        "the publisher's titles must come through: {titles:?}"
    );

    // The human rendering shows them too.
    let listed = rssa.ok(&["item", "list"]);
    assert!(listed.contains("Grace debugs a moth"), "{listed:?}");

    // And the feed's own counters moved.
    let feeds = json(&rssa.ok(&["feed", "list", "--json"]));
    assert_eq!(feeds[0]["item_count"], 2, "{feeds}");
    assert_eq!(feeds[0]["status"], "ok", "{feeds}");
}

#[test]
fn a_stored_item_can_be_searched_read_starred_and_tagged() {
    let origin = Origin::start();
    let rssa = Daemon::start();

    rssa.ok(&["feed", "create", &origin.url("/feed.xml"), "--now"]);
    eventually("the items to be stored", || {
        json(&rssa.ok(&["item", "list", "--json"]))
            .as_array()
            .is_some_and(|items| items.len() == 2)
    });

    // Full-text search over what was actually stored.
    let hits = json(&rssa.ok(&["search", "moth", "--json"]));
    let hits = hits.as_array().expect("an array of hits");
    assert_eq!(hits.len(), 1, "one story mentions a moth: {hits:?}");
    // A hit is the item itself with a `score` alongside — `SearchHit` flattens,
    // so there is no `item` wrapper on the wire.
    assert!(hits[0]["score"].is_number(), "ranked: {hits:?}");
    let id = hits[0]["id"]
        .as_str()
        .expect("a hit carries the item's id")
        .to_string();

    // Reading it back by id, and the flags round-tripping.
    let shown = rssa.ok(&["item", "show", &id]);
    assert!(shown.contains("moth"), "{shown:?}");

    rssa.ok(&["item", "read", &id]);
    rssa.ok(&["item", "star", &id]);
    let starred = json(&rssa.ok(&["item", "list", "--starred", "--json"]));
    assert_eq!(starred.as_array().map(|a| a.len()), Some(1), "{starred}");
    assert_eq!(
        starred[0]["read"], true,
        "and read is independent: {starred}"
    );

    let unread = json(&rssa.ok(&["item", "list", "--unread", "--json"]));
    assert_eq!(
        unread.as_array().map(|a| a.len()),
        Some(1),
        "the other one is still unread: {unread}"
    );

    // Tagging, which is the only way an item gets a topic.
    rssa.ok(&["topic", "create", "history"]);
    rssa.ok(&["item", "tag", &id, "history"]);
    let tagged = json(&rssa.ok(&["item", "list", "--topic", "history", "--json"]));
    assert_eq!(tagged.as_array().map(|a| a.len()), Some(1), "{tagged}");

    rssa.ok(&["item", "untag", &id, "history"]);
    let untagged = json(&rssa.ok(&["item", "list", "--topic", "history", "--json"]));
    assert_eq!(untagged.as_array().map(|a| a.len()), Some(0), "{untagged}");
}

#[test]
fn extraction_rules_change_what_is_stored() {
    let origin = Origin::start();
    let rssa = Daemon::start();

    // Tracked but not fetched, so the rules are in place before the first run.
    rssa.ok(&["feed", "create", &origin.url("/feed.xml"), "-d", "feed"]);

    let rules = std::env::temp_dir().join(format!("rssa-e2e-rules-{}.toml", std::process::id()));
    std::fs::write(
        &rules,
        r#"
# Narrow to the article, then take the headline and the byline from inside it.
# A bare `h1` would find the promo box.
[[rules]]
type  = "css"
value = "div.article"

  [[rules.rules]]
  field = "title"
  type  = "css"
  value = "h1"

  [[rules.rules]]
  field = "author"
  type  = "css"
  value = "p.byline"
"#,
    )
    .expect("writing the rules");

    rssa.ok(&[
        "feed",
        "rules",
        &origin.url("/feed.xml"),
        "--from",
        rules.to_str().unwrap(),
    ]);
    rssa.ok(&["feed", "fetch", &origin.url("/feed.xml")]);

    eventually("the items to be stored", || {
        json(&rssa.ok(&["item", "list", "--json"]))
            .as_array()
            .is_some_and(|items| items.len() == 2)
    });

    let items = json(&rssa.ok(&["item", "list", "--json"]));
    let article = items
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["url"].as_str().is_some_and(|u| u.contains("compiler")))
        .expect("the article the rules are about");

    assert_eq!(
        article["title"], "Ada writes a compiler",
        "the title must come from inside the article, not from the feed's own \
         `Example News | World | …`: {article}"
    );
    assert_eq!(
        article["author"], "Ada Lovelace",
        "a field the feed never sent at all: {article}"
    );

    std::fs::remove_file(&rules).ok();
}

#[test]
fn scanning_a_site_finds_the_feed_it_advertises() {
    let origin = Origin::start();
    let rssa = Daemon::start();

    rssa.ok(&["feed", "scan", &origin.url("/")]);

    eventually("the advertised feed to be discovered", || {
        json(&rssa.ok(&["feed", "list", "--json"]))
            .as_array()
            .is_some_and(|feeds| {
                feeds
                    .iter()
                    .any(|f| f["url"].as_str().is_some_and(|u| u.ends_with("/feed.xml")))
            })
    });

    // The discovered feed is a child of the page it was found on, which is what
    // makes the tree in `rssa feed list --tree` mean anything.
    let feeds = json(&rssa.ok(&["feed", "list", "--json"]));
    let discovered = feeds
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url"].as_str().is_some_and(|u| u.ends_with("/feed.xml")))
        .expect("the discovered feed");
    assert!(
        discovered["parent"].is_string(),
        "it must be filed under the page that advertised it: {discovered}"
    );
}
