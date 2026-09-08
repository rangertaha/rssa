//! Every method the plugin contract declares is actually called.
//!
//! # The class this retires
//!
//! A default-bodied trait method in a library crate is **used by definition**.
//! Rust cannot warn about it: the trait is `pub`, the default body compiles,
//! every implementor overrides it in good faith, and nothing anywhere invokes
//! it. The feature reports success and does not exist.
//!
//! That has happened here in three shapes, which is why there are three guards
//! rather than one:
//!
//! - **An event with no publisher** — `events_have_publishers.rs`.
//! - **A struct field with no reader** — `handoff_fields_have_consumers`, and
//!   `schemafull_fields_are_defined.rs` for the storage half of it.
//! - **A trait method with no caller** — this file.
//!
//! `Exporter::flush` is the reason it is worth having. It was declared, it was
//! documented as "called at shutdown", it was implemented by the exporter that
//! buffers — and the engine never called it, so a clean SIGTERM discarded
//! whatever was in the buffer. Nothing failed. The shutdown log said the export
//! lane had finished.
//!
//! # What it checks
//!
//! For each method below: that the trait still declares it (so a rename shows
//! up as a failure here rather than as a silently unguarded method), and that
//! something outside `plugin.rs` calls it.
//!
//! It is deliberately a text scan. The alternative is a runtime harness that
//! drives a whole engine to observe a call, and the failure being guarded is
//! "nobody wrote the call at all" — which the source can answer.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .to_path_buf()
}

fn contract() -> String {
    std::fs::read_to_string(workspace().join("crates/rssa-core/src/plugin.rs"))
        .expect("plugin.rs is readable")
}

/// Every `.rs` file in the workspace except the contract itself, as text.
///
/// Includes tests: a method whose only caller is a test is still called, and
/// pretending otherwise would push people to write a fake caller in `src` to
/// satisfy this file.
fn callers() -> Vec<(String, String)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            // `target/` is build output, and the desktop crate is a separate
            // workspace with its own gate.
            if path.is_dir() && name != "target" {
                walk(&path, root, out);
            } else if path.extension().is_some_and(|e| e == "rs")
                && !path.ends_with("rssa-core/src/plugin.rs")
                // AND NOT THIS FILE. `METHODS` below spells out every call it
                // is looking for, so a scanner that reads its own source finds
                // all of them and passes for ever. Caught by reintroducing the
                // defect: deleting the engine's `exporter.flush()` changed
                // nothing, because the guard was matching its own table.
                && !path.ends_with("plugin_methods_have_callers.rs")
            {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .to_string();
                    out.push((rel, text));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(&workspace().join("crates"), &workspace(), &mut out);
    out
}

/// Strip comments, so prose about a method does not count as calling it.
///
/// This is not hypothetical tidiness. Every one of these methods is *explained*
/// somewhere, usually with the call written out, and a scanner that reads
/// comments passes on the documentation of the very feature that is missing.
fn code(source: &str) -> String {
    source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The methods, with the trait each belongs to and **the text that proves the
/// call reaches a plugin**.
///
/// The third column is load-bearing and was learned the hard way: searching for
/// `.flush(` passes on `stdout().flush()` and on the NATS client's own flush,
/// neither of which is an `Exporter`. A bare method name is a common enough
/// word that the guard answers "yes" for a method nothing calls — which is the
/// exact failure it exists to catch, wearing the guard's own uniform.
///
/// So each entry names the receiver as it is actually written at the call site.
/// A refactor that renames the variable fails this test, which is the right
/// amount of friction: somebody then has to look and confirm the call is still
/// there.
///
/// Adding a method to the contract means adding a line here. The list is short,
/// and a method nobody thought about when adding it is exactly the one that
/// ends up with no caller.
const METHODS: &[(&str, &str, &str)] = &[
    ("Downloader", "fetch", "downloader.fetch("),
    ("Downloader", "health", "downloader.health()"),
    ("Downloader", "accepts", ".accepts("),
    ("Stage", "process", "stage.process("),
    ("Stage", "health", "stage.health()"),
    ("Exporter", "export", "exporter.export("),
    ("Exporter", "flush", "exporter.flush()"),
    ("Exporter", "health", "exporter.health()"),
    ("HttpClient", "get", "http.get("),
];

#[test]
fn every_plugin_method_is_declared_and_called() {
    let contract = contract();
    let sources = callers();

    assert!(
        sources.len() > 20,
        "only {} source files were scanned — the walk is not finding the \
         workspace and this test would pass against anything",
        sources.len()
    );

    let mut undeclared = Vec::new();
    let mut uncalled = Vec::new();

    for (trait_name, method, call) in METHODS {
        // Declared? A rename must fail here rather than quietly leaving the
        // renamed method unguarded.
        let declared = contract.contains(&format!("fn {method}("))
            && contract.contains(&format!("trait {trait_name}"));
        if !declared {
            undeclared.push(format!("{trait_name}::{method}"));
            continue;
        }

        // Called on a PLUGIN, not merely somewhere. See `METHODS`.
        let found: BTreeSet<&str> = sources
            .iter()
            .filter(|(_, text)| code(text).contains(call))
            .map(|(name, _)| name.as_str())
            .collect();
        if found.is_empty() {
            uncalled.push(format!("{trait_name}::{method}"));
        }
    }

    assert!(
        undeclared.is_empty(),
        "these methods are guarded here and no longer declared in the plugin \
         contract:\n\n  {}\n\n\
         Either they were renamed — in which case update this list, and check \
         the new name has a caller — or they were removed, in which case remove \
         them from the list.",
        undeclared.join("\n  ")
    );

    assert!(
        uncalled.is_empty(),
        "these plugin methods are declared and NOTHING CALLS THEM:\n\n  {}\n\n\
         A default-bodied trait method in a library crate counts as used by \
         definition, so the compiler cannot see this. Every implementor writes \
         one in good faith and it never runs: `Exporter::flush` was declared, \
         documented as running at shutdown, implemented by the exporter that \
         buffers, and never invoked — so a clean SIGTERM silently discarded the \
         buffer while the log said the lane had finished.\n\n\
         If the call moved or the receiver was renamed, update the third column \
         in `METHODS` — after checking the call is still there.",
        uncalled.join("\n  ")
    );
}

#[test]
fn health_is_collected_from_all_three_plugin_kinds() {
    // The narrower version of the same class, and the one most likely to rot.
    //
    // `health` is declared on three traits and the call is spelled `.health()`
    // on all of them, so the check above is satisfied by ONE caller for ONE
    // kind. A downloader whose health nothing asks for reports itself degraded
    // to an empty room, and `GET /api/v1/plugins` shows it green.
    //
    // Each kind is collected by a differently-named function, and those names
    // are what can be told apart.
    let sources = callers();
    let joined: String = sources
        .iter()
        .map(|(_, t)| code(t))
        .collect::<Vec<_>>()
        .join("\n");

    for collector in ["exporter_health", "stage_health", "downloader_health"] {
        assert!(
            joined.matches(collector).count() >= 2,
            "`{collector}` is defined and never called, or gone entirely — so \
             that kind of plugin computes a health it reports to nobody. It \
             needs a definition and at least one call."
        );
    }
}
