//! Every file compiled into the binary is a file a fresh clone actually has.
//!
//! # The class this retires
//!
//! `include_str!` turns a data file into source code, and Rust checks it the
//! way it checks source: the build fails loudly if the file is missing. That
//! makes the mechanism feel safe, and it hides the one way it goes wrong.
//!
//! The file has to be *in the repository*, and nothing checks that. It is
//! present on the machine that wrote it, so every local build passes; it is
//! present on every machine that has ever run the generator. It is absent from
//! a fresh clone, and there the failure is not a missing feature — the crate
//! does not compile at all.
//!
//! Worse, the usual way it goes missing is silent by design. `git add -A` skips
//! an ignored file **without a word**: no warning, no non-zero exit, nothing in
//! `git status`. That is exactly what happened to
//! `crates/rssa-data/data/news-sites.jsonl`, which a `*.jsonl` line in
//! `.gitignore` — written for the run artifacts in `/data/` — quietly swallowed.
//! Two commits claimed to ship the shipped seed and shipped none of it. It was
//! found by accident, months of use later, because `git mv` refused.
//!
//! # What it checks
//!
//! Every `include_str!`/`include_bytes!` argument in the tree, resolved against
//! the file that writes it, is a path `git ls-files` knows. That covers both
//! ways it goes wrong — ignored, and simply never added — because both end in
//! the same place: a path the next clone will not have.
//!
//! It is a text scan for the usual reason: the failure is "nobody committed the
//! file", which the source and the index can answer between them, and the
//! alternative is a clean-clone build in CI that costs minutes and reports the
//! same fact later.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .to_path_buf()
}

/// Every `.rs` file in the tree, ignoring build output.
fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == "target" || name == ".git" {
            continue;
        }
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The literal argument of every `include_str!`/`include_bytes!` in `text`.
///
/// Only the literal form. A macro invoked with `concat!` or a `const` is not
/// resolvable by reading, and there are none — if one arrives, it will not be
/// checked here, which is worth knowing rather than pretending otherwise.
fn included(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for macro_name in ["include_str!", "include_bytes!"] {
        let mut rest = text;
        while let Some(at) = rest.find(macro_name) {
            rest = &rest[at + macro_name.len()..];
            let Some(open) = rest.find('"') else { continue };
            // Anything but a quote between the macro and the literal means this
            // is not the simple form.
            if rest[..open].chars().any(|c| !"( \n\r\t".contains(c)) {
                continue;
            }
            let after = &rest[open + 1..];
            let Some(close) = after.find('"') else {
                continue;
            };
            found.push(after[..close].to_string());
            rest = &after[close..];
        }
    }
    found
}

/// Everything git has, as workspace-relative paths.
fn tracked(root: &Path) -> BTreeSet<PathBuf> {
    let output = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()
        .expect(
            "`git ls-files` must run: this guard asks the index a question, and \
             a checkout that cannot answer it is one where the guard is blind",
        );
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    output
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(String::from_utf8_lossy(s).into_owned()))
        .collect()
}

/// Resolve `..` and `.` textually — the file need not exist for this to work,
/// which is the point, since the failure being caught is about a file that will
/// not exist somewhere else.
fn normalize(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[test]
fn every_embedded_file_is_in_the_repository() {
    let root = workspace();
    let tracked = tracked(&root);
    assert!(
        !tracked.is_empty(),
        "git listed no files at all — the guard would pass vacuously"
    );

    let mut files = Vec::new();
    sources(&root, &mut files);
    assert!(!files.is_empty(), "found no sources to scan");

    let mut checked = 0usize;
    let mut missing: Vec<String> = Vec::new();

    for file in &files {
        // This file names both macros in its own prose and in its own scanner,
        // so scanning it finds matches that are not includes at all.
        if file.ends_with("embedded_files_are_committed.rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        let dir = file.parent().expect("a file has a directory");
        for arg in included(&text) {
            let absolute = normalize(dir.join(&arg));
            let Ok(relative) = absolute.strip_prefix(&root) else {
                continue;
            };
            checked += 1;
            if !tracked.contains(relative) {
                missing.push(format!(
                    "  {} includes `{arg}`\n    -> {} is not tracked by git",
                    file.strip_prefix(&root).unwrap_or(file).display(),
                    relative.display()
                ));
            }
        }
    }

    assert!(
        checked > 0,
        "found no include_str!/include_bytes! at all — the scan is not matching \
         what it thinks it is matching, so it would pass no matter what"
    );

    assert!(
        missing.is_empty(),
        "these files are compiled into the binary and are NOT in the repository, \
         so a fresh clone does not build:\n\n{}\n\nA `git add` may have been \
         silently skipped by .gitignore — `git check-ignore -v <path>` names the \
         rule. Add a negation for it; the file is source, not an artifact.",
        missing.join("\n")
    );
}
