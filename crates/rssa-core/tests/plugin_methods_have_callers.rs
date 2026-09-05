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
//! It asserts each method name appears as a call in the crates that CONSUME the
//! plugin traits — `rssa-server` (the engine and API) and `rssa-core` itself
//! (the registry). Test code is deliberately excluded: a method called only
//! from a test is still a method the running system ignores, which is exactly
//! the state `health()` was in while its tests passed.
//!
//! It is a name-based check, so it can be fooled by an unrelated method with
//! the same name. That is an acceptable trade here — the failure mode is a
//! missed omission, never a false alarm — and the alternative, a mock driven
//! through every engine path, costs far more than it would catch.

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

    for line in source.lines() {
        let trimmed = line.trim();

        if !in_trait && trimmed.starts_with("pub trait ") && trimmed.ends_with('{') {
            in_trait = true;
            depth = 1;
            continue;
        }
        if !in_trait {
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

/// Non-test source of the crates that consume the plugin traits.
fn consumer_source() -> String {
    let root = workspace_root();
    let mut out = String::new();

    for crate_dir in ["crates/rssa-server/src", "crates/rssa-core/src"] {
        collect(&root.join(crate_dir), &mut out);
    }
    out
}

fn collect(dir: &Path, out: &mut String) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            // The declaring file is not a consumer.
            if path.ends_with("plugin.rs") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                // Drop `mod tests` blocks: a method called only from a test is
                // still one the running system ignores.
                let text = match text.find("\n#[cfg(test)]") {
                    Some(at) => text[..at].to_string(),
                    None => text,
                };
                out.push_str(&text);
                out.push('\n');
            }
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
    for expected in ["fetch", "process", "export", "health"] {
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
        .filter(|m| !consumers.contains(&format!(".{m}(")))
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
