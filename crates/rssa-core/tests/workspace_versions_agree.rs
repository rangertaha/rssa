//! The internal `version` requirements must match the workspace version.
//!
//! Cargo has no `version.workspace = true` for entries in
//! `[workspace.dependencies]`, so the version each rssa crate requires of its
//! siblings is typed out by hand, five times, next to the one place the real
//! version lives. Nothing keeps them in step.
//!
//! They had already drifted: `workspace.package.version` read `0.1.1` while
//! every internal requirement still said `0.1.0`. Nothing broke, because
//! `"0.1.0"` means `^0.1.0` and `0.1.1` satisfies it — which is exactly why it
//! went unnoticed and would have kept going unnoticed until the first `0.2.0`,
//! where `^0.1.0` stops matching and `cargo publish` fails on a release tag,
//! with the binaries already built.
//!
//! This is the "correctness by remembering" shape: five lines someone must
//! remember to edit, in a file they are editing for another reason, with no
//! feedback if they forget. A test is the cheapest thing that removes the
//! remembering.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf()
}

#[test]
fn every_internal_dependency_requires_the_current_workspace_version() {
    let manifest = std::fs::read_to_string(workspace_root().join("Cargo.toml"))
        .expect("the workspace manifest should be readable");

    let version = manifest
        .lines()
        .skip_while(|l| l.trim() != "[workspace.package]")
        .find_map(|l| l.trim().strip_prefix("version = "))
        .map(|v| v.trim().trim_matches('"').to_string())
        .expect("[workspace.package] must declare a version");

    let mut wrong = Vec::new();
    let mut checked = 0;

    for line in manifest.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("rssa-") else {
            continue;
        };
        // `[workspace.dependencies]` entries only: `rssa-x = { path = ... }`.
        if !rest.contains("path = \"crates/") {
            continue;
        }
        checked += 1;

        let declared = rest
            .split("version = \"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .unwrap_or("<none>");
        if declared != version {
            wrong.push(format!("{trimmed}  (declares {declared})"));
        }
    }

    assert_eq!(
        checked, 5,
        "expected to check all five internal crates; the parser found {checked}, \
         so it is looking at the wrong lines and would pass whatever they said"
    );
    assert!(
        wrong.is_empty(),
        "these internal dependencies do not require the workspace version \
         ({version}):\n  {}\n\nCargo cannot inherit a version here, so bump \
         them alongside `[workspace.package] version`. A caret requirement \
         hides the drift until the first minor bump, where `cargo publish` \
         fails on the release tag with the binaries already built.",
        wrong.join("\n  ")
    );
}
