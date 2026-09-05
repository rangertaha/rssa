//! Every `Event` variant must have somewhere that publishes it.
//!
//! This exists because of a class of bug this codebase produced repeatedly: a
//! value is computed, or a variant declared, and nothing ever consumes or emits
//! it — so a feature reports success while silently not existing.
//! `Event::PluginHealth` and `Event::SourceUpdated` were each consumed by the
//! TUI and published from nowhere; `Fetched::discovered` was populated by every
//! downloader and read by no one, so `rssa feed scan` did nothing at all.
//!
//! Rust cannot catch this. Dead-code analysis sees a `pub` enum variant in a
//! library crate as used by definition, and an uncalled trait method as part of
//! the public API. So the guard has to be a test, and it has to be one that
//! grows by itself: the variant list is parsed from the source rather than
//! written down here, so adding a variant without a publisher fails the build
//! rather than waiting for someone to remember to extend a list.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is crates/rssa-core.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf()
}

fn bus_source() -> String {
    std::fs::read_to_string(workspace_root().join("crates/rssa-core/src/bus.rs"))
        .expect("bus.rs should be readable")
}

/// The variant names of `pub enum Event`, parsed from the source.
fn event_variants() -> BTreeSet<String> {
    let source = bus_source();
    let start = source
        .find("pub enum Event {")
        .expect("bus.rs should declare `pub enum Event`");
    let body = &source[start..];
    let end = body.find("\n}").expect("the Event enum should be closed");

    body[..end]
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            // Variant lines look like `RunStarted {` or `Metrics(Metrics),`.
            // Attributes, comments and field lines are not variants.
            if line.starts_with("//") || line.starts_with('#') {
                return None;
            }
            let name: String = line
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let rest = line[name.len()..].trim_start();
            let is_variant = name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && (rest.starts_with('{') || rest.starts_with('(') || rest.starts_with(','));
            is_variant.then_some(name)
        })
        .collect()
}

/// Every `.rs` file in the workspace except the one declaring the enum.
fn source_files_outside_bus() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                // Skip build output and agent worktrees.
                if name == "target" || name == ".git" || name == ".claude" {
                    continue;
                }
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("bus.rs") {
                out.push(path);
            }
        }
    }

    let mut out = Vec::new();
    walk(&workspace_root().join("crates"), &mut out);
    out
}

#[test]
fn the_variant_list_is_actually_parsed() {
    // If the parser silently found nothing, the real test below would pass
    // vacuously and guard nothing at all.
    let variants = event_variants();
    assert!(
        variants.len() >= 5,
        "expected to parse several Event variants, got {variants:?}"
    );
    for expected in ["RunStarted", "RunFinished", "Metrics"] {
        assert!(
            variants.contains(expected),
            "parser missed {expected}: {variants:?}"
        );
    }
}

#[test]
fn every_event_variant_is_published_somewhere() {
    let variants = event_variants();
    let files = source_files_outside_bus();
    assert!(!files.is_empty(), "found no source files to search");

    // Whitespace is stripped so a `publish(` call that rustfmt wrapped across
    // lines still matches. Searching for the bare name `Event::X` would NOT
    // work: a match arm in the TUI contains exactly that string, so every
    // variant with a consumer would look published even with no publisher —
    // which is the bug this test exists to catch.
    let corpus: String = files
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();

    let orphans: Vec<&String> = variants
        .iter()
        .filter(|v| {
            !corpus.contains(&format!("publish(Event::{v}"))
                && !corpus.contains(&format!("publish(rssa_core::bus::Event::{v}"))
        })
        .collect();

    assert!(
        orphans.is_empty(),
        "these Event variants are declared but never constructed outside bus.rs: {orphans:?}\n\n\
         An event nothing publishes is a feature that silently does not exist — the TUI \n\
         has a handler for it that can never run. Either publish it from wherever the \n\
         thing it describes actually happens, or delete the variant."
    );
}
