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
//! ## Two shapes, because the first check could not see the second
//!
//! The original test counted `;` inside a single `.query(...)` literal. That
//! finds a cascade written as one multi-statement string — and it is blind to
//! the shape the very next defect took: `prune_before` deleted rows in one
//! `.query()` and decremented `item_count` in ANOTHER, a few lines below,
//! logging the second's failure. Two calls, one semicolon each; the guard saw
//! nothing. It was detecting the absence of the *fixed* form rather than the
//! presence of the broken one, which is this project's recurring guard bug.
//!
//! So there are two checks now: one per query literal, and one per function —
//! a function that issues more than one *mutating* query is a cascade whether
//! or not it is spelled as a single string.
//!
//! ## Why this is a test and not a note in the contributing guide
//!
//! Because the fix for both was one call to `repo::atomic`, and the next
//! cascade someone writes will be in a third file. "Remember to wrap it" is the
//! shape of instruction this codebase has already failed to follow several
//! times — a trait method that must be called, a header list that must be kept
//! in step, a guard exception that must be extended. So the population is
//! enumerated here instead: every multi-statement query in the crate, checked.

use std::path::Path;

/// The whole crate, not only `src/repo`.
///
/// `migrate.rs` is not in `src/repo`, and it applies a migration in one query
/// and records that it was applied in another — a failure between the two
/// re-applies it on the next boot. Every migration shipped so far is idempotent
/// DDL, so that is a near-miss rather than a live defect; the first one that
/// carries a backfill makes it a real one.
fn source_files() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                if let (Some(name), Ok(text)) = (path.file_name(), std::fs::read_to_string(&path)) {
                    out.push((name.to_string_lossy().into_owned(), text));
                }
            }
        }
    }

    let mut out = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    out
}

/// Every `.query(…)` argument in the repositories, with its file and line.
fn queries() -> Vec<(String, usize, String)> {
    let mut out = Vec::new();

    for (name, source) in source_files() {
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

/// Whether a query's SQL changes anything.
///
/// A call whose SQL is not a literal — `.query(m.sql)` in the migration runner
/// — counts as mutating. It is unknown, and unknown is the answer that keeps
/// this honest: assuming a variable holds a harmless SELECT is how the
/// migration runner's apply-then-record pair stayed invisible to a guard whose
/// entire subject is cascades.
fn mutates(sql: &str) -> bool {
    if !sql.contains('"') {
        return true;
    }
    let upper = sql.to_uppercase();
    [
        "CREATE ", "UPDATE ", "DELETE ", "INSERT ", "UPSERT ", "RELATE ",
    ]
    .iter()
    .any(|kw| upper.contains(kw))
}

/// `(file, function, why more than one mutating query is safe there)`.
///
/// An exemption is a claim. Say what makes the cascade safe to interrupt.
const EXEMPT_FUNCTIONS: &[(&str, &str, &str)] = &[];

/// Every `fn` in the crate, as `(file, name, body)`.
fn functions() -> Vec<(String, String, String)> {
    let mut out = Vec::new();

    for (file, source) in source_files() {
        let bytes = source.as_bytes();
        for (offset, _) in source.match_indices("fn ") {
            // `fn` as a word, not the tail of an identifier.
            if offset > 0
                && (bytes[offset - 1].is_ascii_alphanumeric() || bytes[offset - 1] == b'_')
            {
                continue;
            }
            let name: String = source[offset + 3..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if name.is_empty() {
                continue;
            }

            // From the first `{` after the signature to its matching `}`.
            let Some(open) = source[offset..].find('{').map(|i| offset + i) else {
                continue;
            };
            let mut depth = 0usize;
            let mut end = open;
            for (i, c) in source[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push((file.clone(), name, source[open..=end].to_string()));
        }
    }

    out
}

#[test]
fn the_function_scanner_finds_the_repositories() {
    let functions = functions();
    assert!(
        functions.len() >= 40,
        "found only {} functions, so the scanner is not reading the crate",
        functions.len()
    );
    assert!(
        functions
            .iter()
            .any(|(f, n, body)| f == "items.rs" && n == "prune_before" && body.contains("DELETE")),
        "the scanner did not find `prune_before`, whose two-query shape is the \
         reason this check exists"
    );
}

#[test]
fn a_cascade_split_across_two_queries_is_still_one_transaction() {
    let mut offenders = Vec::new();

    for (file, name, body) in functions() {
        if EXEMPT_FUNCTIONS
            .iter()
            .any(|(f, n, _)| *f == file && *n == name)
        {
            continue;
        }

        // Count the mutating `.query(` calls in this body that are NOT already
        // wrapped. `atomic(` immediately follows `.query(` when they are.
        let mut unwrapped = 0usize;
        for (offset, _) in body.match_indices(".query(") {
            let rest = &body[offset..];
            let end = rest.find(".await").unwrap_or(rest.len());
            let call = &rest[..end];
            if call.contains("atomic(") || !mutates(call) {
                continue;
            }
            unwrapped += 1;
        }

        if unwrapped > 1 {
            offenders.push(format!(
                "{file} — {name} issues {unwrapped} mutating queries"
            ));
        }
    }

    assert!(
        offenders.is_empty(),
        "these functions change the database in more than one transaction:\n\n  {}\n\n\
         A cascade that fails halfway leaves a state the model forbids, and \n\
         each of these commits independently. Wrap them in one `repo::atomic` \n\
         — or, if interrupting it really is safe, add the function to \n\
         EXEMPT_FUNCTIONS and say why.\n\n\
         The first version of this file counted semicolons inside ONE query \n\
         literal, so it could not see `prune_before`, which deleted rows in \n\
         one call and decremented the counter in another.",
        offenders.join("\n  ")
    );
}
