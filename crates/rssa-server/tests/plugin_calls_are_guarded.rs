//! A lane never awaits a plugin's future unprotected.
//!
//! A panic inside a plugin propagates out of whatever task awaits it. On a lane
//! that is fatal and silent: the export lane dying drops the pipeline's output
//! channel, so the pipeline returns, which drops merge's, so merge returns —
//! and the downloader lane does not check its send at all, so from that moment
//! every fetch report is discarded. The scheduler keeps firing, `RunStarted`
//! keeps being published, the bookkeeper's open-run map grows by an entry per
//! fetch that nothing will ever remove, and every `run` row stays `running`.
//! The API stays up and every source goes on reporting `ok`. One malformed
//! item and the daemon stores nothing again until it is restarted.
//!
//! The engine already had this right in exactly one place — `run_job` spawns
//! each downloader into a `JoinSet` and turns a `JoinError` into a
//! `DownloadError`, with a test — and the protection stopped at that lane. This
//! is the enumeration that keeps it from stopping anywhere: every call to a
//! plugin trait method from `src/engine/` must be inside `lane::guarded(…)`, or
//! be one of the exemptions below, which name their own protection.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .to_path_buf()
}

/// The plugin trait methods, spelled as a call site writes them.
///
/// **Derived from the traits, not written down.** The first version of this
/// file hard-coded six call strings and scanned only `src/engine`, which is the
/// shape of guard this project keeps having to fix: it covered the calls that
/// had just been found and was blind to `downloader.health(` and
/// `downloader.accepts(`, both live and unguarded in `src/api`. A guard whose
/// population is a hand-written list checks the instance, not the class.
fn plugin_calls() -> BTreeSet<String> {
    plugin_trait_methods()
        .into_iter()
        .map(|(trait_name, method)| format!("{}.{method}(", snake(&trait_name)))
        .collect()
}

fn snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Every method declared on a plugin trait, as `(trait, method)`.
///
/// Parsed out of `rssa-core/src/plugin.rs`, the way
/// `plugin_methods_have_callers.rs` does it — deliberately, because that guard
/// is the one in the tree whose coverage cannot silently shrink.
fn plugin_trait_methods() -> BTreeSet<(String, String)> {
    let source = std::fs::read_to_string(workspace_root().join("crates/rssa-core/src/plugin.rs"))
        .expect("plugin.rs should be readable");

    let mut methods = BTreeSet::new();
    let mut depth = 0usize;
    let mut in_trait = false;
    let mut pending_trait = false;
    let mut current = String::new();

    for line in source.lines() {
        let trimmed = line.trim();

        if !in_trait {
            if let Some(rest) = trimmed.strip_prefix("pub trait ") {
                pending_trait = true;
                current = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
            }
            if pending_trait && trimmed.ends_with('{') {
                pending_trait = false;
                in_trait = true;
                depth = 1;
            }
            continue;
        }

        depth += trimmed.matches('{').count();
        depth = depth.saturating_sub(trimmed.matches('}').count());
        if depth == 0 {
            in_trait = false;
            continue;
        }

        if let Some(rest) = trimmed
            .strip_prefix("async fn ")
            .or_else(|| trimmed.strip_prefix("fn "))
        {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            // `meta` returns a `&'static PluginMeta` from a `static`: it does no
            // work and cannot panic in any way this guard is about.
            if !name.is_empty() && name != "meta" {
                methods.insert((current.clone(), name));
            }
        }
    }

    methods
}

/// `(file, call, why it needs no `guarded`)`.
///
/// An exemption is a claim that something else catches the panic. Say what.
const EXEMPT: &[(&str, &str, &str)] = &[
    (
        "download.rs",
        "downloader.fetch(",
        "spawned into a JoinSet by `run_job`, whose join loop turns a JoinError \
         into a DownloadError and reports the run either way",
    ),
    (
        "plugins.rs",
        "downloader.health(",
        "an axum handler: `api/mod.rs` wraps the router in `CatchPanicLayer`, \
         so a panic here answers 500 and the process carries on",
    ),
    (
        "feeds.rs",
        "downloader.accepts(",
        "an axum handler, covered by the same `CatchPanicLayer`",
    ),
];

/// Every `.rs` file under `src`, as `(file name, contents)`.
///
/// The whole crate, not just `src/engine`. Scoping it to the lanes was the
/// second half of the same mistake as the hand-written call list: the API
/// handlers call plugins too, and axum installed no panic layer, so a panicking
/// downloader took `GET /api/v1/plugins` and the downloader-inference path of
/// `POST /api/v1/feeds` out of service — no response at all — while every other
/// endpoint answered normally. The router carries a `CatchPanicLayer` now, and
/// those two calls are exempt on that ground rather than by being overlooked.
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                if let (Some(name), Ok(text)) = (path.file_name(), std::fs::read_to_string(&path)) {
                    out.push((name.to_string_lossy().into_owned(), text));
                }
            }
        }
    }

    let mut out = Vec::new();
    walk(&src_dir(), &mut out);
    out
}

#[test]
fn the_scanner_finds_the_plugin_calls() {
    // Without this the test below passes by finding nothing to check — which is
    // how two of this project's guards shipped green over a live defect.
    let calls = plugin_calls();
    assert!(
        calls.len() >= 8,
        "only {} trait methods were parsed, so the population is wrong: {calls:?}",
        calls.len()
    );
    for expected in [
        "exporter.export(",
        "stage.process(",
        "downloader.fetch(",
        "downloader.health(",
        "downloader.accepts(",
    ] {
        assert!(
            calls.contains(expected),
            "the derived call list is missing `{expected}`: {calls:?}"
        );
    }

    let found: usize = sources()
        .iter()
        .map(|(_, text)| {
            calls
                .iter()
                .map(|call| text.matches(call.as_str()).count())
                .sum::<usize>()
        })
        .sum();
    assert!(
        found >= 6,
        "the scanner found only {found} plugin calls in src, so it is not \
         reading what it thinks it is"
    );
}

#[test]
fn every_plugin_call_in_a_lane_is_guarded() {
    let mut offenders = Vec::new();

    let calls = plugin_calls();
    for (file, text) in sources() {
        for call in &calls {
            for (offset, _) in text.match_indices(call.as_str()) {
                if EXEMPT.iter().any(|(f, c, _)| *f == file && c == call) {
                    continue;
                }

                // Prose is not a call. Without this the guard reported the
                // comment in `api/mod.rs` that explains why those handlers are
                // exempt — a guard tripped by its own documentation teaches
                // people to weaken it.
                let line_start = text[..offset].rfind('\n').map(|n| n + 1).unwrap_or(0);
                let line_head = text[line_start..offset].trim_start();
                if line_head.starts_with("//") || line_head.starts_with("*") {
                    continue;
                }

                // `guarded` wraps the call, so it appears shortly before it —
                // on the same line, or on one of the two above when rustfmt has
                // broken the expression up.
                let window = &text[offset.saturating_sub(200)..offset];
                if !window.contains("guarded(") {
                    let line = text[..offset].matches('\n').count() + 1;
                    offenders.push(format!("{file}:{line} — {call}…"));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these plugin calls are awaited without a panic guard:\n\n  {}\n\n\
         A panicking plugin kills the lane's task, and a dead lane downstream \n\
         stops the whole engine storing anything, silently, until a restart. \n\
         Wrap the call in `lane::guarded(name, …)` — or, if something else \n\
         already catches the panic, add it to EXEMPT in this file and say what \n\
         that something is.",
        offenders.join("\n  ")
    );
}
