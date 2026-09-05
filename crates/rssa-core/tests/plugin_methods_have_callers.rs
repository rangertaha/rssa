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
//! ## What this checks, and what it does not
//!
//! It asserts each method name appears as a call somewhere in the workspace's
//! non-test source, outside the file that declares it. Test code is excluded: a
//! method called only from a test is still one the running system ignores,
//! which is exactly the state `health()` was in while its tests passed.
//!
//! **A bare name is not enough for every method.** The first version of this
//! test searched only `rssa-server` and `rssa-core`, which excluded the
//! downloaders — the sole callers of `HttpClient::get`. It passed anyway,
//! because `.get(` also matches `HashMap::get` and `Store::sources().get()`.
//! That is the same false-pass its two sibling guards each shipped with, so
//! methods whose names are common enough to collide are matched against their
//! actual receiver instead, listed in `AMBIGUOUS` below, and the match is
//! scoped to files that name the trait or the context that carries it — so
//! `self.http.get(url)` in `rssa-client`, which is `reqwest`, does not count as
//! evidence for `HttpClient::get`. When you add a trait method with a name
//! common enough to collide, add it there too: the sentinel test will not tell
//! you, because a colliding name looks like a pass.
//!
//! Three of the eight methods needed that treatment, and the first attempt at
//! this file listed only one of them — `flush` was passing on
//! `std::io::stdout().flush()`, and `build` on reqwest's builder. Assume a
//! short method name collides until you have checked that it does not.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf()
}

/// The methods declared on the `pub trait`s in `plugin.rs`.
fn plugin_trait_methods() -> BTreeSet<String> {
    let source = std::fs::read_to_string(workspace_root().join("crates/rssa-core/src/plugin.rs"))
        .expect("plugin.rs should be readable");

    let mut methods = BTreeSet::new();
    let mut depth = 0usize;
    let mut in_trait = false;
    let mut pending_trait = false;

    for line in source.lines() {
        let trimmed = line.trim();

        // `pub trait Foo: Bar {`, or the same with rustfmt wrapping the bound
        // list across lines and leaving the brace by itself. Opening on the
        // header only, and requiring `{`, is what a one-line check got wrong.
        if !in_trait {
            if trimmed.starts_with("pub trait ") {
                pending_trait = true;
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

        // `fn name(` or `async fn name(`, at the trait's own level.
        if let Some(rest) = trimmed
            .strip_prefix("async fn ")
            .or_else(|| trimmed.strip_prefix("fn "))
        {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                methods.insert(name);
            }
        }
    }

    methods
}

/// Methods whose bare name collides with something common: the call text that
/// proves the trait method is used, and the names a file must also mention for
/// that text to count as evidence.
///
/// The markers are what make this precise rather than merely narrower. `.get(`
/// alone matches `HashMap::get`; `http.get(` also matches `reqwest`'s in
/// `rssa-client`, which knows nothing about plugins. Requiring the file to name
/// the trait itself, or the context that hands it out, leaves only the real
/// callers: `robots.rs` holds an `Arc<dyn HttpClient>`, and the downloaders
/// reach it through `FetchCtx`.
const AMBIGUOUS: &[(&str, &str, &[&str])] = &[
    // `.get(` is HashMap, BTreeMap, the store's repositories, and half of std.
    ("get", "http.get(", &["HttpClient", "FetchCtx"]),
    // `.flush(` is every `std::io::Write` in the CLI and in the JSONL exporter,
    // including one inside the exporter that implements this very trait.
    ("flush", "exporter.flush(", &["Exporter"]),
    // `.build(` is reqwest's, tokio's, and every other builder in the tree.
    ("build", ".build(cfg)", &["Registry", "PluginConfig"]),
];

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

/// Is `method` called anywhere in `files`, by the standard of `AMBIGUOUS`?
fn is_called(method: &str, files: &[String]) -> bool {
    match AMBIGUOUS.iter().find(|(name, _, _)| *name == method) {
        Some((_, call, markers)) => files
            .iter()
            .any(|f| f.contains(call) && markers.iter().any(|m| f.contains(m))),
        None => {
            let call = format!(".{method}(");
            files.iter().any(|f| f.contains(&call))
        }
    }
}

#[test]
fn the_trait_methods_are_actually_parsed() {
    // Guards against the parser silently finding nothing, which would make the
    // real test below pass while checking nothing at all.
    let methods = plugin_trait_methods();
    assert!(
        methods.len() >= 5,
        "expected to parse several trait methods, got {methods:?}"
    );
    for expected in ["fetch", "process", "export", "health", "get"] {
        assert!(
            methods.contains(expected),
            "the parser missed `{expected}`: {methods:?}"
        );
    }
}

#[test]
fn every_plugin_trait_method_is_called_by_the_running_system() {
    let methods = plugin_trait_methods();
    let consumers = consumer_source();

    let uncalled: Vec<&String> = methods
        .iter()
        .filter(|m| !is_called(m, &consumers))
        .collect();

    assert!(
        uncalled.is_empty(),
        "these plugin trait methods are declared and never called by the engine \
         or the API: {uncalled:?}\n\n\
         A trait method with no caller is an instruction to plugin authors that \n\
         the system ignores: implement it and your code never runs, with nothing \n\
         to tell you. `health()` sat in exactly this state on all three traits, \n\
         and was then fixed on two of them while the commit claimed the class \n\
         was retired. Either call it from wherever the thing it describes \n\
         actually happens, or take it off the trait."
    );
}
