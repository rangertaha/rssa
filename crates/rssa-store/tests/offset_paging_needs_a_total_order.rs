//! A query that pages with `START` must sort by something unique.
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

#[test]
fn the_scanner_finds_the_paging_query() {
    // Without this the test below passes by finding nothing to check.
    assert!(
        queries()
            .iter()
            .any(|(f, _, q)| f == "items.rs" && q.contains("START $offset")),
        "the scanner did not find `Items::list`, so it is not reading what it \
         thinks it is"
    );
}

#[test]
fn a_query_that_pages_sorts_by_something_unique() {
    // `id` is the unique column every table has. A query that pages by anything
    // else — a future `created_at DESC, id ASC` is fine — still has to end in
    // one, and this asks for the one that exists today.
    let offenders: Vec<String> = queries()
        .into_iter()
        .filter(|(_, _, text)| text.contains("START "))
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
        "these queries page with START over an ORDER BY that is not unique:\n\n{}\n\n\
         Rows that compare equal have no fixed position, so a page repeats rows \n\
         the previous page returned and drops others. Append `id` to the \n\
         ORDER BY — or, for a job that must visit every row exactly once, use \n\
         keyset paging (`Items::scan_after`) instead of an offset.",
        offenders.join("\n")
    );
}
