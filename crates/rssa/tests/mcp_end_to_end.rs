//! `rssa mcp` against a real daemon, over the real protocol.
//!
//! The MCP server is 25 tools, each an argument struct, an HTTP call and a
//! rendering — and until this file nothing ran it. Its unit tests check the
//! tool *table* (every tool annotated, documented, and filtered correctly by
//! `--read-only`) but never send a JSON-RPC frame, so the handshake, the
//! schemas, the error mapping and every tool body were covered by nothing. Two
//! defects came out of that: `set_feed_rules` wiped a rule set on an empty
//! array, and `update_feed` would have taken an empty `schedules` list as a
//! replacement, leaving a feed with nothing to run on.

mod daemon;

use daemon::Daemon;

#[test]
fn an_agent_tracks_a_feed_and_reads_it_back() {
    let rssa = Daemon::start();
    let mut mcp = rssa.mcp(&[]);

    let tools = mcp.tool_names();
    assert!(
        tools.len() >= 20,
        "the agent must be offered the whole surface: {tools:?}"
    );

    let created = mcp.call_json(
        "create_feed",
        serde_json::json!({
            "url": "https://example.com/feed.xml",
            "schedules": ["@hourly"],
            "downloaders": ["feed"]
        }),
    );
    assert_eq!(created["url"], "https://example.com/feed.xml");

    let feeds = mcp.call_json("list_feeds", serde_json::json!({}));
    assert_eq!(feeds.as_array().map(|a| a.len()), Some(1), "{feeds}");
    assert_eq!(feeds[0]["schedules"][0], "@hourly");

    // And the CLI sees the same thing: one daemon, two clients.
    let listed = rssa.ok(&["feed", "list"]);
    assert!(
        listed.contains("example.com/feed.xml"),
        "what an agent did must be visible to the operator: {listed:?}"
    );
}

#[test]
fn a_tool_error_tells_the_agent_what_to_fix() {
    let rssa = Daemon::start();
    let mut mcp = rssa.mcp(&[]);

    // A 4xx from the API is the agent's mistake to correct, and must come back
    // as such rather than as "the server broke".
    let response = mcp.request(
        "tools/call",
        serde_json::json!({
            "name": "create_feed",
            "arguments": { "url": "ftp://example.com/pub" }
        }),
    );
    let message = response.to_string();
    assert!(
        message.contains("http"),
        "the refusal must say what is wrong with the URL: {message}"
    );

    // A feed that does not exist is a 404, not a 500.
    let response = mcp.request(
        "tools/call",
        serde_json::json!({ "name": "get_feed", "arguments": { "feed": "nope" } }),
    );
    assert!(
        response.get("error").is_some() || response["result"]["isError"] == true,
        "asking for a feed that is not there must be an error: {response}"
    );
}

#[test]
fn an_empty_rule_list_does_not_wipe_the_rules_by_accident() {
    let rssa = Daemon::start();
    let mut mcp = rssa.mcp(&[]);

    mcp.call_json(
        "create_feed",
        serde_json::json!({ "url": "https://example.com/feed.xml" }),
    );

    mcp.call_json(
        "set_feed_rules",
        serde_json::json!({
            "feed": "https://example.com/feed.xml",
            "rules": [{ "field": "title", "type": "css", "value": "h1" }]
        }),
    );

    // An agent that built the array and lost it must not silently delete the
    // rules — that is what `clear` is for.
    let refused = mcp.request(
        "tools/call",
        serde_json::json!({
            "name": "set_feed_rules",
            "arguments": { "feed": "https://example.com/feed.xml", "rules": [] }
        }),
    );
    assert!(
        refused.to_string().contains("clear"),
        "an empty list must be refused, and say how to mean it: {refused}"
    );

    let feed = mcp.call_json(
        "get_feed",
        serde_json::json!({ "feed": "https://example.com/feed.xml" }),
    );
    assert_eq!(
        feed["extract_rules"].as_array().map(|a| a.len()),
        Some(1),
        "and the rules must still be there: {feed}"
    );

    // Said on purpose, it works.
    mcp.call_json(
        "set_feed_rules",
        serde_json::json!({
            "feed": "https://example.com/feed.xml",
            "rules": [],
            "clear": true
        }),
    );
    let cleared = mcp.call_json(
        "get_feed",
        serde_json::json!({ "feed": "https://example.com/feed.xml" }),
    );
    assert!(
        cleared["extract_rules"]
            .as_array()
            .is_none_or(|a| a.is_empty()),
        "{cleared}"
    );
}

#[test]
fn read_only_mode_offers_no_tool_that_writes() {
    let rssa = Daemon::start();

    // Set up through the writing server, then attach a read-only one.
    {
        let mut writer = rssa.mcp(&[]);
        writer.call_json(
            "create_feed",
            serde_json::json!({ "url": "https://example.com/feed.xml" }),
        );
    }

    let mut reader = rssa.mcp(&["--read-only"]);
    let tools = reader.tool_names();
    assert!(!tools.is_empty(), "read-only must still offer something");
    for writer in [
        "create_feed",
        "remove_feed",
        "tag_item",
        "remove_domain",
        "set_feed_rules",
    ] {
        assert!(
            !tools.contains(&writer.to_string()),
            "`{writer}` writes and must not be served: {tools:?}"
        );
    }

    // Reading works.
    let feeds = reader.call_json("list_feeds", serde_json::json!({}));
    assert_eq!(feeds.as_array().map(|a| a.len()), Some(1));

    // And a write is not merely absent from the list — calling it fails.
    let refused = reader.request(
        "tools/call",
        serde_json::json!({
            "name": "remove_feed",
            "arguments": { "feed": "https://example.com/feed.xml" }
        }),
    );
    assert!(
        refused.get("error").is_some() || refused["result"]["isError"] == true,
        "a tool that is not served must not run: {refused}"
    );

    // The feed is still there.
    let after = rssa.ok(&["feed", "list"]);
    assert!(after.contains("example.com/feed.xml"), "{after:?}");
}
