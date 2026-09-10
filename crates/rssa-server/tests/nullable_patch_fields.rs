//! A PATCH field that accepts `null` must be able to RECEIVE one.
//!
//! # The class this retires
//!
//! `Option<Option<T>>` is how a PATCH body distinguishes three states: absent,
//! explicitly null, and a value. It only works with
//! `#[serde(deserialize_with = "super::some_option")]`. Without it serde
//! collapses a JSON `null` into the OUTER `None` — identical to the field not
//! being sent — so `Some(None)` is unreachable and the clear path is dead code.
//!
//! Nothing complains. The request returns 200, the response shows the old
//! value, and the caller is told the field cannot be cleared only by noticing
//! that it wasn't.
//!
//! This has now been forgotten twice. `some_option` was written because one
//! resource had the deserializer and feeds did not, so a feed's title could be
//! set and never cleared; its own doc comment ends "Use this for every nullable field a
//! PATCH accepts". `domains::UpdateRequest::lang` was then added without it,
//! with a doc comment promising `null` clears the language and `docs/api.md`
//! saying the same — while the code could not do it.
//!
//! An instruction in a doc comment is a convention, and this is the third time
//! this file's family of guards has had to turn one into a test. So: every
//! `Option<Option<...>>` field in the API layer is found by reading the source,
//! and each must carry the attribute.

use std::path::{Path, PathBuf};

fn api_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/api")
}

/// Every `Option<Option<…>>` field, as `file:line: name`, with whether the
/// attributes attached to it name `some_option`.
///
/// Attributes are accumulated FORWARD rather than walked backward from the
/// field. Backward looks simpler and is wrong: it has to decide what counts as
/// "still an attribute", and a rustfmt-wrapped one —
///
/// ```ignore
/// #[serde(
///     default,
///     deserialize_with = "super::some_option"
/// )]
/// pub display_name: Option<Option<String>>,
/// ```
///
/// — leaves `)]` on the line above the field, which matches nothing and ends
/// the walk. The guard then failed the build for a field that was correct,
/// which is the same defect as passing for one that is not: either way it is
/// not reporting on the code.
///
/// Forward, tracking bracket depth, there is nothing to decide.
fn nullable_fields() -> Vec<(String, bool)> {
    let mut out = Vec::new();

    for entry in std::fs::read_dir(api_dir()).expect("the api directory is readable") {
        let path = entry.expect("a directory entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("a readable module");
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();

        // The attributes seen since the last field, and how deep into an
        // unclosed `#[…]` we currently are.
        let mut pending = String::new();
        let mut depth = 0usize;

        for (i, line) in source.lines().enumerate() {
            let trimmed = line.trim();

            if depth > 0 || trimmed.starts_with("#[") {
                pending.push_str(trimmed);
                depth += trimmed.matches('[').count() + trimmed.matches('(').count();
                depth -= (trimmed.matches(']').count() + trimmed.matches(')').count()).min(depth);
                continue;
            }
            if trimmed.starts_with("///") || trimmed.starts_with("//") || trimmed.is_empty() {
                continue;
            }

            if trimmed.starts_with("pub ") && trimmed.contains(": Option<Option<") {
                out.push((
                    format!("{name}:{}: {trimmed}", i + 1),
                    pending.contains("some_option"),
                ));
            }
            // Any other real line ends the run of attributes.
            pending.clear();
        }
    }
    out
}

#[test]
fn every_nullable_patch_field_can_receive_a_null() {
    let fields = nullable_fields();

    assert!(
        fields.len() >= 2,
        "only {} `Option<Option<…>>` fields were found in src/api — the scan is \
         no longer reading the modules and would pass vacuously: {fields:?}",
        fields.len()
    );

    let unguarded: Vec<&String> = fields
        .iter()
        .filter(|(_, guarded)| !guarded)
        .map(|(where_, _)| where_)
        .collect();

    assert!(
        unguarded.is_empty(),
        "these PATCH fields are `Option<Option<…>>` without \
         `deserialize_with = \"super::some_option\"`:\n\n  {}\n\n\
         Without it serde folds an explicit JSON `null` into the same `None` as \
         an absent field, so the clear path is unreachable and a caller sending \
         `null` gets 200 and no change — the exact silent no-op the three-state \
         type was chosen to prevent.",
        unguarded
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}
