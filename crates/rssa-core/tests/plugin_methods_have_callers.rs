//! Every method on a plugin trait must be called by something.
//!
//! This is the third guard, and it exists because the class it guards recurred
//! three times before anyone wrote it down. `Downloader::health`,
//! `Stage::health` and `Exporter::health` were each documented as feeding
//! `GET /api/v1/plugins` and each called from nowhere. They were then fixed one
//! at a time — exporters and stages in one commit, and the third only after an
//! audit noticed that the commit message claiming the class was retired had
//! retired two thirds of it.
//!
//! A trait method with no caller is worse than dead code. It is an instruction
//! to plugin authors: implement this and the system will use it. When nothing
//! calls it, every author who obeys is writing code that will never run, and
//! nothing tells them.
//!
//! Rust cannot help. A default-bodied method on a `pub trait` in a library
//! crate is part of the public API and counts as used by definition.
//!
//! ## Why there is no fuzzy fallback
//!
//! This guard has been wrong three times, always the same way: it searched for
//! the bare text `.name(` and something unrelated matched.
//!
//! - `HttpClient::get` passed on `HashMap::get`.
//! - One commit after that was fixed, `Exporter::flush` was still passing on
//!   `std::io::stdout().flush()` and `*Factory::build` on `reqwest`'s builder.
//! - After *that* was fixed, `Stage::process` was still passing on
//!   `Pipeline::process` — an inherent method on the engine's own struct, with
//!   deliberately the same name, in the same file as the real call site — and
//!   `Downloader::fetch` on `Robots::fetch`.
//!
//! Each fix listed the collisions someone had thought of, and each time the
//! next one was already in the tree. So there is no exception list any more and
//! no fallback: [`CALL_SITES`] names the exact call text for **every** method
//! on every plugin trait, and a method missing from it fails this test. Adding
//! a trait method now means writing down where it is called, which is the
//! question this guard exists to ask.
//!
//! Matching on the receiver is also what makes the check mean anything inside a
//! single file. `pipeline.rs` contains both `stage.process(…)` and
//! `pipeline.process(…)`; only the first is the trait.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf()
}

/// Where each plugin trait method is called, as `(trait, method, call text)`.
///
/// The call text is matched against workspace source in a file that also names
/// the declaring trait — see [`markers`] for the one method whose callers
/// legitimately do not name theirs.
///
/// **Every method on every `pub trait` in `plugin.rs` must appear here.** That
/// is asserted below, so a new trait method fails this test until someone
/// writes down its caller. The factory methods share call text across the three
/// factory traits because their call sites are generic over which factory they
/// hold — `self.downloaders.values().map(|f| f.meta())` and its two siblings
/// are the same expression — and `registry.rs` names all three traits.
const CALL_SITES: &[(&str, &str, &str)] = &[
    ("Downloader", "accepts", "downloader.accepts("),
    ("Downloader", "fetch", "downloader.fetch("),
    ("Downloader", "health", "downloader.health("),
    ("DownloaderFactory", "build", ".build(cfg)"),
    ("DownloaderFactory", "meta", "f.meta()"),
    ("Stage", "process", "stage.process("),
    ("Stage", "health", "stage.health("),
    ("Stage", "meta", "stage.meta()"),
    ("StageFactory", "build", ".build(cfg)"),
    ("StageFactory", "meta", "f.meta()"),
    ("Exporter", "export", "exporter.export("),
    ("Exporter", "flush", "exporter.flush("),
    ("Exporter", "health", "exporter.health("),
    ("ExporterFactory", "build", ".build(cfg)"),
    ("ExporterFactory", "meta", "f.meta()"),
    ("HttpClient", "get", "http.get("),
];

/// Names a file may carry to prove it is talking about `trait_name`.
///
/// The trait's own name, normally. `HttpClient` is the exception: the
/// downloaders reach the client through `FetchCtx` and never name the trait, so
/// the context that hands it out counts as evidence too.
fn markers(trait_name: &str) -> &'static [&'static str] {
    match trait_name {
        "HttpClient" => &["HttpClient", "FetchCtx"],
        "Downloader" => &["Downloader"],
        "DownloaderFactory" => &["DownloaderFactory"],
        "Stage" => &["Stage"],
        "StageFactory" => &["StageFactory"],
        "Exporter" => &["Exporter"],
        "ExporterFactory" => &["ExporterFactory"],
        other => panic!("no marker configured for trait `{other}`"),
    }
}

/// The `(trait, method)` pairs declared by the `pub trait`s in `plugin.rs`.
///
/// The trait name is carried through because three traits declare a `health`
/// and three declare a `build`. Collapsing them to bare names meant one real
/// caller vouched for all three, which is how `health()` came to be called on
/// exporters and stages while the downloader's went on being ignored.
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

        // `pub trait Foo: Bar {`, or the same with rustfmt wrapping the bound
        // list across lines and leaving the brace by itself.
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
            if !name.is_empty() {
                methods.insert((current.clone(), name));
            }
        }
    }

    methods
}

/// Non-test source of the whole workspace, file by file.
///
/// Every crate, because a plugin trait can be consumed anywhere: the
/// downloaders in `rssa-plugins` are the only callers of `HttpClient::get`, and
/// excluding them is what made this test vacuous for that method.
fn consumer_source() -> Vec<String> {
    let mut out = Vec::new();
    collect(&workspace_root().join("crates"), &mut out);
    out
}

fn collect(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            // The declaring file is not a consumer, and neither is a test.
            let is_test = path.components().any(|c| c.as_os_str() == "tests");
            if path.ends_with("plugin.rs") || is_test {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                // Drop `mod tests` blocks: a method called only from a test is
                // still one the running system ignores.
                let text = match text.find("\n#[cfg(test)]") {
                    Some(at) => text[..at].to_string(),
                    None => text,
                };
                out.push(text);
            }
        }
    }
}

#[test]
fn the_trait_methods_are_actually_parsed() {
    // Guards against the parser silently finding nothing, which would make the
    // real tests below pass while checking nothing at all.
    let methods = plugin_trait_methods();
    assert!(
        methods.len() >= 12,
        "expected to parse every trait method, got {methods:?}"
    );
    for (t, m) in [
        ("Downloader", "fetch"),
        ("Stage", "process"),
        ("Exporter", "export"),
        ("Downloader", "health"),
        ("Stage", "health"),
        ("Exporter", "health"),
        ("HttpClient", "get"),
    ] {
        assert!(
            methods.contains(&(t.to_string(), m.to_string())),
            "the parser missed `{t}::{m}`: {methods:?}"
        );
    }
}

#[test]
fn every_plugin_trait_method_has_its_caller_written_down() {
    // The table IS the guard. A method absent from it is checked by nothing,
    // and an entry left behind for a method that no longer exists quietly
    // reduces the coverage of the test below.
    let methods = plugin_trait_methods();
    let listed: BTreeSet<(String, String)> = CALL_SITES
        .iter()
        .map(|(t, m, _)| (t.to_string(), m.to_string()))
        .collect();

    let unlisted: Vec<_> = methods.difference(&listed).collect();
    assert!(
        unlisted.is_empty(),
        "these plugin trait methods are not in CALL_SITES: {unlisted:?}\n\n\
         Write down where each is called. If you cannot name a caller, that is \n\
         the answer this guard exists to get: the method is an instruction to \n\
         plugin authors that the system ignores."
    );

    let stale: Vec<_> = listed.difference(&methods).collect();
    assert!(
        stale.is_empty(),
        "CALL_SITES names methods that no longer exist: {stale:?}"
    );
}

#[test]
fn every_plugin_trait_method_is_called_by_the_running_system() {
    let consumers = consumer_source();
    assert!(!consumers.is_empty(), "found no source files to search");

    let uncalled: Vec<String> = CALL_SITES
        .iter()
        .filter(|(trait_name, _, call)| {
            let markers = markers(trait_name);
            !consumers
                .iter()
                .any(|f| f.contains(*call) && markers.iter().any(|m| f.contains(m)))
        })
        .map(|(t, m, call)| format!("{t}::{m} (looked for `{call}`)"))
        .collect();

    assert!(
        uncalled.is_empty(),
        "these plugin trait methods are declared and never called by the \
         running system: {uncalled:#?}\n\n\
         A trait method with no caller is an instruction to plugin authors that \n\
         the system ignores: implement it and your code never runs, with nothing \n\
         to tell you. `health()` sat in exactly this state on all three traits, \n\
         and was then fixed on two of them while the commit claimed the class \n\
         was retired. Either call it from wherever the thing it describes \n\
         actually happens, or take it off the trait.\n\n\
         If the call is still there and only its text changed, update CALL_SITES \n\
         — but check the new text names the trait's receiver, and not something \n\
         that merely shares the method name."
    );
}
