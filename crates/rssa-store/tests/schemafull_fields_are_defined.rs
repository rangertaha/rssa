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
//! - The columns the store derives from an object's properties, guarded separately by
//!   `derived_columns_are_real.rs` in `rssa-core`.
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

/// The schema the migrations add up to, as table -> fields.
///
/// **Applied in order, and `REMOVE` counts.** The migrations are a sequence, not
/// a set: `0001` defines the `item` table and `0010` removes it, so a scanner
/// that merely unions every `DEFINE FIELD` it can find believes in a table that
/// has not existed since the tenth migration ran — and then demands that a
/// repository still write to it. Reading them in `read_dir` order made the same
/// mistake more quietly, because the answer depended on the filesystem.
fn schema() -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let dir = root().join("migrations");

    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("migrations/ is readable")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "surql"))
        .collect();
    // The numeric prefix is the application order, and it is what `migrate.rs`
    // uses. Sorting by name reproduces it.
    paths.sort();

    for path in paths {
        let sql = std::fs::read_to_string(&path).expect("a readable migration");
        for line in sql.lines() {
            let line = line.trim();

            // `REMOVE TABLE [IF EXISTS] <table>`
            if let Some(rest) = line.strip_prefix("REMOVE TABLE") {
                if let Some(table) = strip_if(rest, "IF EXISTS").split_whitespace().next() {
                    out.remove(table.trim_end_matches(';'));
                }
                continue;
            }

            // `REMOVE FIELD [IF EXISTS] <name> ON <table>`
            if let Some(rest) = line.strip_prefix("REMOVE FIELD") {
                let mut words = strip_if(rest, "IF EXISTS").split_whitespace();
                if let (Some(name), Some("ON"), Some(table)) =
                    (words.next(), words.next(), words.next())
                {
                    if let Some(fields) = out.get_mut(table.trim_end_matches(';')) {
                        fields.remove(name);
                    }
                }
                continue;
            }

            let Some(rest) = line.strip_prefix("DEFINE FIELD") else {
                continue;
            };
            let mut words = strip_if(rest, "IF NOT EXISTS").split_whitespace();
            let (Some(name), Some("ON")) = (words.next(), words.next()) else {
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

/// Drop an optional leading clause, so the caller can parse one shape.
fn strip_if<'a>(rest: &'a str, clause: &str) -> &'a str {
    rest.trim_start()
        .strip_prefix(clause)
        .unwrap_or(rest)
        .trim_start()
}

/// Which repository file owns each table.
///
/// Used twice: to find the projections a table's reads add, and to check that
/// every column it defines is actually written.
const OWNERS: &[(&str, &str)] = &[
    ("domain", "domains.rs"),
    ("uri", "uris.rs"),
    ("object", "objects.rs"),
    ("run", "runs.rs"),
    ("topic", "topics.rs"),
    ("subscription", "subscriptions.rs"),
    ("mapping", "mappings.rs"),
    ("classifier", "classifiers.rs"),
    ("event", "events.rs"),
];

fn repo_dir() -> PathBuf {
    root().join("crates/rssa-store/src/repo")
}

/// `pub struct XRow { … }`, as table -> field names.
///
/// Scanned across `dto.rs` **and every repository file**, because they do not
/// all live in one place: `ObjectRow` sits next to the queries that build it in
/// `repo/objects.rs`. Reading only `dto.rs` was not a smaller check, it was a
/// check with a hole — the newest and least-settled row was the one it could
/// not see.
///
/// The table a row belongs to is its name lowercased with `row` removed, which
/// is the convention every one of them follows. A row that ever stops following
/// it will show up here as a table with no schema, which is a louder failure
/// than being skipped.
fn row_structs() -> BTreeMap<String, Vec<String>> {
    let mut sources = vec![
        std::fs::read_to_string(root().join("crates/rssa-store/src/dto.rs"))
            .expect("dto.rs is readable"),
    ];
    for (_, file) in OWNERS {
        sources.push(
            std::fs::read_to_string(repo_dir().join(file))
                .unwrap_or_else(|e| panic!("reading {file}: {e}")),
        );
    }

    let mut out = BTreeMap::new();
    for source in &sources {
        let mut lines = source.lines().peekable();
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
    }
    out
}

/// Names a table's reads project rather than store, as `… AS <name>`.
///
/// Not every field of a row is a column. `object.topics` is an edge traversal
/// and `topic.usage` counts one — both are computed per read, deliberately, so
/// that they cannot go stale and so that nothing has to remember to maintain
/// them. Demanding a `DEFINE FIELD` for those would be demanding the opposite
/// of what they are for.
///
/// Read out of the repository's own SQL rather than listed here, so the
/// exemption follows the code: adding a projection exempts its field
/// automatically, and **deleting the projection un-exempts it** — which is the
/// case that matters, because a row field whose projection has gone is a field
/// that now decodes to nothing.
///
/// Scoped to the owning file, never searched globally. The first version of the
/// second test below searched every file at once and missed the exact defect it
/// was written for.
fn projected(file: &str) -> BTreeSet<String> {
    let source = std::fs::read_to_string(repo_dir().join(file))
        .unwrap_or_else(|e| panic!("reading {file}: {e}"));

    // Comments are stripped first. They are where the projections get
    // *explained*, so leaving them in means the prose keeps the exemption alive
    // after the query that earned it has gone — which is precisely the case
    // this is meant to catch.
    let sql: String = source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut out = BTreeSet::new();
    for (at, _) in sql.match_indices(" AS ") {
        if let Some(name) = sql[at + 4..]
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(|w| !w.is_empty())
        {
            out.insert(name.to_string());
        }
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
        let computed = OWNERS
            .iter()
            .find(|(t, _)| t == table)
            .map(|(_, file)| projected(file))
            .unwrap_or_default();
        for field in fields {
            // `id` is the record key: SurrealDB owns it and it is never
            // declared.
            if field == "id" {
                continue;
            }
            // Computed per read rather than stored — see `projected`.
            if computed.contains(field) {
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
    let repo = repo_dir();

    // Each table's columns are checked against ITS OWN repository file, not
    // against the whole store.
    //
    // The first version of this test searched every file at once, and it missed
    // the exact defect it was written for: `domain.lang` was named nowhere in
    // `domains.rs`, but `lang` appeared in the item repository — so a global
    // substring search found it and passed. A guard that cannot catch its own
    // motivating case is a comment with a runner.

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
        !schema.contains_key("item"),
        "the `item` table was removed in migration 0010 and the scanner still \
         believes in it — it is unioning DEFINE FIELD across migrations without \
         applying REMOVE, so every column of every dropped table is still being \
         demanded of a repository that no longer exists"
    );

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
