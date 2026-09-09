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
//! This has now been forgotten twice. `some_option` was written because topics
//! had the deserializer and feeds did not, so a feed's title could be set and
//! never cleared; its own doc comment ends "Use this for every nullable field a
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
/// declaration immediately above it names `some_option`.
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

        let lines: Vec<&str> = source.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            // A struct FIELD, not a doc comment describing one and not
            // `some_option`'s own signature — both of which name the type and
            // neither of which is a field anybody can PATCH.
            if !(trimmed.starts_with("pub ") && trimmed.contains(": Option<Option<")) {
                continue;
            }
            // The attributes attached to this field: everything directly above
            // it that is an attribute or a doc comment.
            let mut guarded = false;
            for above in lines[..i].iter().rev() {
                let above = above.trim();
                if above.starts_with("#[") {
                    guarded |= above.contains("some_option");
                    continue;
                }
                if above.starts_with("///") || above.starts_with("//") {
                    continue;
                }
                break;
            }
            out.push((format!("{name}:{}: {trimmed}", i + 1), guarded));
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
