//! A query that returns a *page* must sort by something unique.
//!
//! `LIMIT n START m` means "sort the matches, then skip m". If the sort is not
//! a *total* order, rows that compare equal have no fixed position: SurrealDB
//! sorts with an unstable sort and applies `START`/`LIMIT` afterwards, so the
//! tied block is permuted on each execution. Page two then repeats rows page
//! one already returned, and other rows are never returned at all — silently,
//! with a 200 and a plausible-looking list.
//!
//! Ties are not an edge case here. `merge` stamps every item of a batch with a
//! single `Utc::now()`, and a feed that publishes no dates leaves
//! `published_at` NONE on all of them, so one poll of a 200-item feed produces
//! 200 rows identical in both of `ORDER BY published_at DESC, fetched_at DESC`.
//! That was the shipped ordering for `GET /api/v1/items`.
//!
//! ## The population is every paging query, not the one that was fixed
//!
//! The first version of this file filtered on `START `, which occurs in exactly
//! one query in the crate — the one the fix had just corrected — and its
//! anti-vacuity check anchored on that same query, so it could never report
//! that it was checking nothing. That is this project's recurring guard bug:
//! the test is written from the shape of the instance rather than the class.
//!
//! The class is "a query that returns a page of rows", which is any query with
//! a variable `LIMIT`. An offset makes the damage worse — page two moves under
//! you — but even a bare `LIMIT $limit` over a non-total order returns a
//! different subset on each call, so `rssa feed runs` could omit a run that
//! exists and `search` could rank two equal hits differently every time. A
//! `LIMIT 1` lookup on a unique column is not a page and is not checked.
//!
//! ## Why this is a source scan and not a behavioural test
//!
//! Because the behavioural test cannot fail on demand. The permutation is the
//! sort implementation's business: a run over sixty tied rows in the in-memory
//! engine happens to come back in insertion order, so a test that pages and
//! compares sets passes against the broken query — the exact shape of guard
//! this project has twice shipped green over a live defect. The property that
//! can be checked deterministically is the one that matters: the `ORDER BY`
//! ends in a unique column.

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

/// The queries that return a page: a `LIMIT` bound to a variable.
///
/// `LIMIT 1` on a unique column is a lookup, not a page, and its order does not
/// matter.
fn paging_queries() -> Vec<(String, usize, String)> {
    queries()
        .into_iter()
        .filter(|(_, _, text)| text.contains("LIMIT $"))
        .collect()
}

#[test]
fn the_scanner_finds_every_paging_query() {
    // Without this the test below passes by finding nothing to check — and its
    // first version anchored on the one query that had just been fixed, so it
    // could not have reported that it was checking only that one.
    let paging = paging_queries();
    assert!(
        paging.len() >= 4,
        "found only {} paging queries, so the scanner is not reading what it \
         thinks it is",
        paging.len()
    );
    for (file, needle) in [
        ("items.rs", "START $offset"),
        ("runs.rs", "FROM run"),
        ("items.rs", "search::score"),
    ] {
        assert!(
            paging
                .iter()
                .any(|(f, _, q)| f == file && q.contains(needle)),
            "the scanner missed the paging query in {file} containing {needle:?}"
        );
    }
}

/// `(file, a distinctive fragment, why it is not a page)`.
///
/// A `LIMIT $limit` that is not paging. An exemption is a claim; say what makes
/// the order irrelevant.
const EXEMPT: &[(&str, &str, &str)] = &[(
    "items.rs",
    "WHERE fetched_at < $cutoff",
    "retention's delete loop: the rows it reads are the rows it deletes, so the \
     next iteration cannot see them again and a tie can never hide one. It also \
     must NOT be ordered — SurrealDB cancels on LIMIT only when it has no \
     ordering to satisfy, so an ORDER BY makes each batch scan and sort every \
     remaining matching row and the sweep becomes quadratic.",
)];

#[test]
fn a_query_that_pages_sorts_by_something_unique() {
    // `id` is the unique column every table has. A query that pages by anything
    // else — a future `created_at DESC, id ASC` is fine — still has to end in
    // one, and this asks for the one that exists today.
    let offenders: Vec<String> = paging_queries()
        .into_iter()
        .filter(|(file, _, text)| {
            !EXEMPT
                .iter()
                .any(|(f, fragment, _)| f == file && text.contains(fragment))
        })
        .filter(|(_, _, text)| {
            let Some(at) = text.find("ORDER BY") else {
                // No ORDER BY at all is worse: the order is then whatever the
                // storage layer feels like.
                return true;
            };
            let order_by = &text[at..];
            let end = order_by.find("LIMIT").unwrap_or(order_by.len());
            !order_by[..end].contains("id")
        })
        .map(|(file, line, text)| {
            let head: String = text.chars().take(120).collect();
            format!("{file}:{line} — {head}…")
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "these queries return a page over an ORDER BY that is not unique:\n\n{}\n\n\
         Rows that compare equal have no fixed position, so a page repeats rows \n\
         the previous page returned and drops others. Append `id` to the \n\
         ORDER BY — or, for a job that must visit every row exactly once, use \n\
         keyset paging (`Items::scan_after`) instead of an offset.",
        offenders.join("\n")
    );
}
