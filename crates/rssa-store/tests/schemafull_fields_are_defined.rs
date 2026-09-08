//! Every field a stored row carries must exist in the schema, and be written.
//!
//! # The class this retires
//!
//! Every table here is `SCHEMAFULL`, and a SCHEMAFULL table **silently
//! discards** a field it was never told about. So a Rust struct can gain a
//! field, round-trip through serde, compile, lint and pass every test — while
//! the database drops it on every write and hands back the default on every
//! read. Nothing fails. The feature simply does not exist and looks like it
//! does.
//!
//! It has now happened three times:
//!
//! - `Uri::weight` and `Domain::weight` — added to the model, no `DEFINE
//!   FIELD`, discarded on write.
//! - A bindable `Column` for the entity catalog, guarded separately by
//!   `catalog_bindings_are_real.rs` in `rssa-core`.
//! - `Domain::lang` — added with a migration this time, but `CREATE domain SET
//!   …` did not mention it, so it could only ever be `NONE`.
//!
//! Those are two *different* failures with one shape, and this file checks
//! both:
//!
//! 1. **Declared?** Every field of every `*Row` has a `DEFINE FIELD` on its
//!    table.
//! 2. **Written?** Every column the schema defines is named somewhere in the
//!    repository layer's SQL — because a column nothing writes is a column that
//!    reads back as its default for ever, which is exactly as useless as one
//!    the database drops.
//!
//! Neither check needs runtime reflection: the DTOs and the migrations are both
//! text, and text is enough to catch a name that exists on one side only.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .to_path_buf()
}

/// `DEFINE FIELD <name> ON <table>` from every migration, as table -> fields.
fn schema() -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let dir = root().join("migrations");
    for entry in std::fs::read_dir(&dir)
        .expect("migrations/ is readable")
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "surql") {
            continue;
        }
        let sql = std::fs::read_to_string(&path).expect("a readable migration");
        for line in sql.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("DEFINE FIELD") else {
                continue;
            };
            let mut words = rest.split_whitespace();
            let mut name = words.next();
            if name == Some("IF") {
                words.next();
                words.next();
                name = words.next();
            }
            let (Some(name), Some("ON")) = (name, words.next()) else {
                continue;
            };
            let Some(table) = words.next() else { continue };
            out.entry(table.to_string())
                .or_default()
                .insert(name.to_string());
        }
    }
    out
}

/// `pub struct XRow { … }` from dto.rs, as table -> field names.
///
/// The table a row belongs to is its name lowercased with `row` removed, which
/// is the convention every one of them follows. A row that ever stops following
/// it will show up here as a table with no schema, which is a louder failure
/// than being skipped.
fn row_structs() -> BTreeMap<String, Vec<String>> {
    let dto = std::fs::read_to_string(root().join("crates/rssa-store/src/dto.rs"))
        .expect("dto.rs is readable");

    let mut out = BTreeMap::new();
    let mut lines = dto.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        let Some(name) = trimmed
            .strip_prefix("pub struct ")
            .and_then(|r| r.strip_suffix(" {"))
        else {
            continue;
        };
        if !name.ends_with("Row") {
            continue;
        }
        let table = name.trim_end_matches("Row").to_lowercase();

        let mut fields = Vec::new();
        for body in lines.by_ref() {
            let body = body.trim();
            if body == "}" {
                break;
            }
            if let Some(decl) = body.strip_prefix("pub ") {
                if let Some((field, _)) = decl.split_once(':') {
                    fields.push(field.trim().to_string());
                }
            }
        }
        out.insert(table, fields);
    }
    out
}

#[test]
fn every_row_field_is_defined_in_the_schema() {
    let schema = schema();
    let rows = row_structs();

    // Anti-vacuity, both sides. A scanner that silently matches nothing passes
    // for ever and guards nothing.
    assert!(
        rows.len() >= 4,
        "found only {} *Row structs in dto.rs — the scanner is not matching \
         them any more and would pass against anything: {:?}",
        rows.len(),
        rows.keys().collect::<Vec<_>>()
    );
    assert!(
        schema.get("domain").is_some_and(|f| f.contains("host")),
        "no DEFINE FIELD statements were parsed from migrations/ — this test \
         is checking nothing"
    );

    let mut missing = Vec::new();
    for (table, fields) in &rows {
        let Some(defined) = schema.get(table) else {
            missing.push(format!("{table}: no DEFINE FIELD statements at all"));
            continue;
        };
        for field in fields {
            // `id` is the record key: SurrealDB owns it and it is never
            // declared.
            if field == "id" {
                continue;
            }
            if !defined.contains(field) {
                missing.push(format!("{table}.{field}"));
            }
        }
    }

    assert!(
        missing.is_empty(),
        "these row fields have no DEFINE FIELD on a SCHEMAFULL table:\n\n  {}\n\n\
         SCHEMAFULL discards a field it was never told about, so each of these \
         is written, dropped, and read back as its default — with nothing \
         failing anywhere. This is the defect that cost Uri::weight and \
         Domain::weight. Add the DEFINE FIELD in a migration, or remove the \
         field from the row.",
        missing.join("\n  ")
    );
}

#[test]
fn every_defined_column_is_named_by_the_repositories() {
    let schema = schema();
    let repo = root().join("crates/rssa-store/src/repo");

    // Each table's columns are checked against ITS OWN repository file, not
    // against the whole store.
    //
    // The first version of this test searched every file at once, and it missed
    // the exact defect it was written for: `domain.lang` was named nowhere in
    // `domains.rs`, but `lang` appears in `items.rs` — so a global substring
    // search found it and passed. A guard that cannot catch its own motivating
    // case is a comment with a runner.
    const OWNERS: &[(&str, &str)] = &[
        ("domain", "domains.rs"),
        ("uri", "uris.rs"),
        ("item", "items.rs"),
        ("run", "runs.rs"),
        ("topic", "topics.rs"),
    ];

    let mut unwritten = Vec::new();
    let mut checked = 0;

    for (table, file) in OWNERS {
        let Some(columns) = schema.get(*table) else {
            panic!("no DEFINE FIELD statements for `{table}` — this test is checking nothing");
        };
        let sql = std::fs::read_to_string(repo.join(file))
            .unwrap_or_else(|e| panic!("reading {file}: {e}"));

        for column in columns {
            checked += 1;
            if !sql.contains(column.as_str()) {
                unwritten.push(format!("{table}.{column} (not named in repo/{file})"));
            }
        }
    }

    assert!(
        checked >= 30,
        "only {checked} columns were checked, which is too few to be the real \
         schema — the scanner is matching the wrong thing"
    );

    assert!(
        unwritten.is_empty(),
        "these columns exist in the schema but their repository never names them:\n\n  {}\n\n\
         A column nothing writes reads back as its default for ever, which is \
         exactly as useless as one the database drops. `Domain::lang` shipped \
         this way: it had a migration, and `CREATE domain SET …` never \
         mentioned it.",
        unwritten.join("\n  ")
    );
}
