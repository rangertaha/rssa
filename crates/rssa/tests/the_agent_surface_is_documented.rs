//! Every MCP tool and every HTTP route appears in its documentation page.
//!
//! # The class this retires
//!
//! An undocumented tool is worse than a missing one, and specifically so for
//! this project: MCP exists to hand rssa to an agent, and an agent chooses what
//! to call from a description. A tool that is registered but not in
//! `docs/mcp.md` is one nobody — human or model — can discover, so it is dead
//! weight that still has to be maintained, tested and kept working.
//!
//! The same holds for `docs/api.md`. It is the only complete list of the
//! endpoints, and a route added without a line there is one only the source
//! reveals.
//!
//! This is the "declared and never consumed" class from the far end: consumed
//! by nobody, because nobody was told it exists. Rust cannot see it — a
//! `#[tool]` method is used by the macro, and an axum route is used by the
//! router.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .to_path_buf()
}

/// Every `async fn` immediately under a `#[tool(...)]` attribute.
fn mcp_tools() -> Vec<String> {
    let source =
        std::fs::read_to_string(root().join("crates/rssa/src/mcp.rs")).expect("mcp.rs is readable");

    let mut out = Vec::new();
    let mut armed = false;
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#[tool(") {
            armed = true;
            continue;
        }
        if !armed {
            continue;
        }
        // The attribute may wrap over several lines; the function is the first
        // `async fn` after it.
        if let Some(rest) = trimmed.strip_prefix("async fn ") {
            if let Some((name, _)) = rest.split_once('(') {
                out.push(name.to_string());
            }
            armed = false;
        }
    }
    out
}

/// Every path passed to `.route(...)` in the API router.
fn api_routes() -> Vec<String> {
    let source = std::fs::read_to_string(root().join("crates/rssa-server/src/api/mod.rs"))
        .expect("api/mod.rs is readable");

    let mut out = Vec::new();
    for (at, _) in source.match_indices(".route(") {
        let rest = &source[at + ".route(".len()..];
        let Some(open) = rest.find('"') else { continue };
        let Some(close) = rest[open + 1..].find('"') else {
            continue;
        };
        let path = &rest[open + 1..open + 1 + close];
        if path.starts_with('/') {
            out.push(path.to_string());
        }
    }
    out
}

#[test]
fn every_mcp_tool_has_a_row_in_the_docs() {
    let tools = mcp_tools();
    let docs = std::fs::read_to_string(root().join("docs/mcp.md")).expect("mcp.md is readable");

    assert!(
        tools.len() >= 15,
        "only {} MCP tools were found — the scanner is not matching `#[tool]` \
         any more and this test would pass against anything: {tools:?}",
        tools.len()
    );

    let missing: Vec<&String> = tools.iter().filter(|t| !docs.contains(*t)).collect();

    assert!(
        missing.is_empty(),
        "these MCP tools are registered and appear nowhere in docs/mcp.md:\n\n  {}\n\n\
         An agent chooses what to call from a description. A tool that is not \
         in the list is one nobody can discover — dead weight that still has to \
         be maintained and kept working.",
        missing
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

#[test]
fn every_documented_mcp_tool_still_exists() {
    // The other direction, and the one that rots quietly: a tool renamed or
    // removed leaves its row behind, and an agent reading the docs calls
    // something that is not there.
    let tools = mcp_tools();
    let docs = std::fs::read_to_string(root().join("docs/mcp.md")).expect("mcp.md is readable");

    let mut ghosts = Vec::new();
    for line in docs.lines() {
        // The TOOL TABLES only — a row's first cell. Scanning the whole page
        // for backticked snake_case finds `read_only_hint` in a code sample and
        // `invalid_params` in a paragraph about error mapping, neither of which
        // is a tool, and a guard that cries wolf is one somebody switches off.
        let Some(first_cell) = line.strip_prefix("| ").and_then(|r| r.split('|').next()) else {
            continue;
        };
        for chunk in first_cell.split('`').skip(1).step_by(2) {
            let name = chunk.trim();
            // Only things shaped like a tool name: snake_case, no spaces or
            // punctuation. Anything else in backticks is prose or a field.
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                || !name.contains('_')
            {
                continue;
            }
            if !tools.contains(&name.to_string()) && !ghosts.contains(&name.to_string()) {
                ghosts.push(name.to_string());
            }
        }
    }

    assert!(
        ghosts.is_empty(),
        "docs/mcp.md names these as tools and they do not exist:\n\n  {}\n\n\
         An agent reading the documentation will call them. If one was renamed, \
         rename it here too; if it is not a tool name, it should not be in \
         backticks in a tool table.",
        ghosts.join("\n  ")
    );
}

#[test]
fn every_api_route_appears_in_the_api_docs() {
    let routes = api_routes();
    let docs = std::fs::read_to_string(root().join("docs/api.md")).expect("api.md is readable");

    assert!(
        routes.len() >= 15,
        "only {} routes were found — the scanner is not matching `.route(` any \
         more: {routes:?}",
        routes.len()
    );

    // Matched as a whole path, not segment by segment.
    //
    // The first version looked for a route's literal segments in order
    // anywhere on a line, which is satisfied by prose: deleting
    // `/api/v1/search` from the page changed nothing, because the word
    // "search" appears in a sentence about it. A path is a single string and
    // the docs write it as one — including the `{id}` captures — so it is
    // compared as one.
    let missing: Vec<&String> = routes
        .iter()
        .filter(|route| !docs.contains(route.as_str()))
        .collect();

    assert!(
        missing.is_empty(),
        "these routes are served and appear nowhere in docs/api.md:\n\n  {}\n\n\
         That page is the only complete list of the endpoints. A route missing \
         from it exists only in the source.",
        missing
            .iter()
            .map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}
