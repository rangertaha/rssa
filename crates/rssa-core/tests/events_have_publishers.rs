//! Every `Event` variant must be published by something.
//!
//! # The class
//!
//! An `Event` variant is a `pub` enum member of a library crate, so Rust counts
//! it as used the moment it exists. A handler can match on it, a front end can
//! render it, documentation can describe it — and if nothing ever *constructs*
//! it, the feature silently does not happen. Nothing fails: the meter just
//! never moves, and the reason is invisible from either end.
//!
//! It has happened twice. `Event::PluginHealth` was consumed by the TUI and
//! published from nowhere, so the plugin health panel could never show anything.
//! `Event::SourceUpdated` was the same, masked by a 30-second poll that made it
//! look like a lag rather than an absence.
//!
//! # Why this test and not the compiler
//!
//! Dead-code analysis cannot see it. The enum is `pub`, the variant is
//! reachable from outside the crate by definition, and the crate that would
//! publish it is a different one.
//!
//! # Why it matches on `publish`
//!
//! An earlier version of this guard searched for `Event::X` and passed while
//! both orphans existed — because a `match` arm contains `Event::X` too. Only a
//! construction *inside a publish call* counts, which is what the search below
//! looks for.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .to_path_buf()
}

/// The variant names declared on `Event`.
fn event_variants() -> Vec<String> {
    let bus = std::fs::read_to_string(root().join("crates/rssa-core/src/bus.rs"))
        .expect("bus.rs is readable");

    let start = bus.find("pub enum Event {").expect("the Event enum");
    let body = &bus[start..];
    let end = body.find("\n}").expect("the end of the enum");

    let mut out = Vec::new();
    for line in body[..end].lines() {
        // A variant is at exactly one level of indentation and starts with a
        // capital. Anything deeper is a field, and anything with `//` is prose.
        let Some(rest) = line.strip_prefix("    ") else {
            continue;
        };
        if rest.starts_with(' ') || rest.starts_with("//") || rest.starts_with('#') {
            continue;
        }
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            out.push(name);
        }
    }
    out
}

/// Every `.rs` file in the workspace, concatenated.
fn workspace_source() -> String {
    let mut all = String::new();
    let mut stack = vec![root().join("crates")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                // `target` is build output, and the desktop crate keeps its own.
                if path.file_name().is_some_and(|n| n == "target") {
                    continue;
                }
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    all.push_str(&text);
                    all.push('\n');
                }
            }
        }
    }
    all
}

#[test]
fn every_event_variant_is_published_somewhere() {
    let variants = event_variants();
    let source = workspace_source();

    assert!(
        variants.len() >= 8,
        "found only {} Event variants — the parser is not reading the enum any \
         more and this test would pass against anything: {variants:?}",
        variants.len()
    );
    assert!(
        source.len() > 200_000,
        "the workspace source did not load; this test is checking nothing"
    );

    // A variant counts as PRODUCED when it is constructed in an expression, as
    // opposed to merely matched in a pattern. Two shapes count:
    //
    //   publish(Event::X { .. })      — the ordinary case
    //   let event = Event::X { .. }   — built into a local, then sent
    //
    // A match arm counts as neither: it reads `Event::X { .. } =>`, with the
    // arrow AFTER the variant and nothing but whitespace or a `|` before it.
    // That distinction is the whole point, because matching is consumption and
    // this test is about production.
    //
    // Two earlier versions of this rule were wrong, and both were wrong by being
    // too narrow:
    //
    // - Searching for `publish(Event::X` missed `Metrics`, a TUPLE variant
    //   published under a fully qualified path.
    // - Requiring `publish(` at all missed `Lagged`, which is built in the SSE
    //   handler when the broadcast channel reports a lag and is deliberately NOT
    //   published — the bus is the thing that dropped the messages, so
    //   announcing the loss on it would be absurd.
    //
    // `Lagged` is why this checks for construction rather than for publication.
    // An exemption list would have been the easy fix and the wrong one: a guard
    // with exemptions stops guarding the moment the list is longer than the
    // rule.
    let produced = |variant: &str| -> bool {
        let needle = format!("Event::{variant}");
        let mut from = 0;
        while let Some(at) = source[from..].find(&needle) {
            let at = from + at;
            from = at + needle.len();

            let before = &source[at.saturating_sub(80)..at];
            if before.contains("publish(") {
                return true;
            }
            // An assignment: the nearest non-space character back is `=`, and it
            // is not the `=` of `=>`, `==`, `<=`, `>=` or `!=`.
            //
            // Walk back over any module path first. `Event::Lagged` is written
            // as `rssa_core::bus::Event::Lagged`, so the character immediately
            // before the needle is a colon, not the `=` we are looking for.
            let trimmed =
                before.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == ':');
            let trimmed = trimmed.trim_end();
            if let Some(prev) = trimmed.chars().next_back() {
                let before_prev = trimmed.chars().rev().nth(1);
                if prev == '=' && !matches!(before_prev, Some('=' | '<' | '>' | '!')) {
                    return true;
                }
            }
        }
        false
    };

    let published: BTreeSet<&String> = variants.iter().filter(|v| produced(v)).collect();

    let orphans: Vec<&String> = variants.iter().filter(|v| !published.contains(v)).collect();

    assert!(
        orphans.is_empty(),
        "these Event variants are never published:\n\n  {}\n\n\
         A consumer can match one, a front end can render it and a document can \
         describe it, and if nothing constructs it the feature simply does not \
         happen — the meter never moves and nothing fails. This cost \
         PluginHealth and SourceUpdated. Publish it, or delete the variant.",
        orphans
            .iter()
            .map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}
