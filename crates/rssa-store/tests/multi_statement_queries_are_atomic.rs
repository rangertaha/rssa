//! A `query()` with several dependent statements must be one transaction.
//!
//! SurrealDB runs each statement of a multi-statement query in its own
//! transaction unless an explicit `BEGIN`/`COMMIT` says otherwise, and a
//! statement that fails does **not** stop the ones after it. This crate relies
//! on that independence on purpose elsewhere — `take_errors()` in
//! `Sources::create` and `Items::insert` reads a per-statement error and
//! carries on — so the default is not wrong, it is just wrong for a cascade.
//!
//! It was silently in force in both of them:
//!
//! - `Sources::delete` sent four statements: delete the items, delete the runs,
//!   detach the children, delete the source. A write conflict on the first —
//!   which is exactly what a delete contending with the ingest pipeline gets —
//!   still committed the other three. The source was gone, its items were not,
//!   and each of them pointed at a record that no longer existed: invisible to
//!   any query filtering by feed, counted against nothing, removable only by
//!   retention.
//! - `Topics::delete` had the same shape with the worse ordering. A failed
//!   detach still deleted the topic, leaving items carrying the id of a topic
//!   that does not exist — a state `docs/data-model.md` says is impossible.
//!
//! ## Why this is a test and not a note in the contributing guide
//!
//! Because the fix for both was one call to `repo::atomic`, and the next
//! cascade someone writes will be in a third file. "Remember to wrap it" is the
//! shape of instruction this codebase has already failed to follow several
//! times — a trait method that must be called, a header list that must be kept
//! in step, a guard exception that must be extended. So the population is
//! enumerated here instead: every multi-statement query in the crate, checked.

use std::path::{Path, PathBuf};

fn repo_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/repo")
}

/// Every `.query(…)` argument in the repositories, with its file and line.
fn queries() -> Vec<(String, usize, String)> {
    let mut out = Vec::new();

    for entry in std::fs::read_dir(repo_dir()).expect("src/repo should be readable") {
        let path = entry.expect("a readable dir entry").path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let source = std::fs::read_to_string(&path).expect("a readable source file");

        // From each `.query(` to its matching `)`, tracking string literals so a
        // `)` inside SQL does not end the call early. Byte offsets throughout:
        // these files have em dashes in their comments, and mixing char counts
        // with byte indices panics on the first one.
        for (offset, _) in source.match_indices(".query(") {
            let line = source[..offset].matches('\n').count() + 1;
            let mut depth = 0usize;
            let mut in_string = false;
            let mut text = String::new();

            for c in source[offset + ".query".len()..].chars() {
                if c == '"' {
                    in_string = !in_string;
                }
                if !in_string {
                    if c == '(' {
                        depth += 1;
                        if depth == 1 {
                            continue;
                        }
                    } else if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                text.push(c);
            }

            out.push((name.clone(), line, text));
        }
    }

    out
}

#[test]
fn the_query_scanner_actually_finds_queries() {
    // Without this the real test below passes by finding nothing, which is how
    // two of this codebase's guards shipped green over a live defect.
    let queries = queries();
    assert!(
        queries.len() >= 25,
        "expected to find the repositories' queries, found {}",
        queries.len()
    );
    assert!(
        queries
            .iter()
            .any(|(f, _, q)| f == "sources.rs" && q.contains("DELETE item WHERE source")),
        "the scanner did not find the source cascade, so it is not reading what \
         it thinks it is"
    );
}

#[test]
fn a_multi_statement_query_is_atomic() {
    // Statement count by `;` inside the SQL. Good enough: these are hand-written
    // literals, and a `;` in a string literal inside SurrealQL would be unusual
    // enough to deserve a look anyway.
    let offenders: Vec<String> = queries()
        .into_iter()
        .filter(|(_, _, text)| {
            let statements = text.matches(';').count();
            statements > 1 && !text.contains("atomic(")
        })
        .map(|(file, line, text)| {
            let head: String = text.chars().take(90).collect();
            format!("{file}:{line} — {head}…")
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "these multi-statement queries are not wrapped in a transaction:\n\n{}\n\n\
         SurrealDB commits each statement separately unless BEGIN/COMMIT says \n\
         otherwise, and an error in one does not stop the rest — so a cascade \n\
         that fails halfway leaves the database in a state the model forbids. \n\
         Wrap it in `repo::atomic(…)`, which exists for exactly this and \n\
         carries the two times it was got wrong.",
        offenders.join("\n")
    );
}
