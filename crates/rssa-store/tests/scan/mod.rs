// Shared by the two guards that read this crate's SQL, because two copies of a
// scanner is two things to keep in step — and they did not stay in step: when
// `Items::list` was made indexable its query moved into a `format!`, the
// atomicity scanner was taught to find SQL wherever it is written, and the
// paging scanner was left reading `.query(` arguments and went silently blind
// to the one query it exists for.
#![allow(dead_code)]

use std::path::Path;

/// The whole crate, not only `src/repo`.
///
/// `migrate.rs` is not in `src/repo`, and it applies a migration in one query
/// and records that it was applied in another — a failure between the two
/// re-applies it on the next boot. Every migration shipped so far is idempotent
/// DDL, so that is a near-miss rather than a live defect; the first one that
/// carries a backfill makes it a real one.
pub fn source_files() -> Vec<(String, String)> {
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

/// SQL wherever it is written, not only inside a `.query(` call.
///
/// A query built with `format!` and passed as a variable — which is what a
/// WHERE clause naming only the filters the caller gave has to be — is
/// invisible to a scanner that reads `.query(` arguments. The paging guard went
/// blind the moment `Items::list` was made indexable, which is the failure this
/// project keeps having to design out: the guard covers the shape the code had
/// when the guard was written.
///
/// So SQL is found by looking for it. Each hit carries a window of the source
/// before it, so `repo::atomic(` is still visible to the caller that needs it.
pub fn statements() -> Vec<(String, usize, String)> {
    const VERBS: &[&str] = &["SELECT ", "UPDATE ", "DELETE ", "CREATE ", "DEFINE "];
    let mut out = Vec::new();

    for (name, source) in source_files() {
        // One entry per string LITERAL that contains SQL, not per verb: a
        // cascade is several statements in one literal, and reporting each of
        // them separately would blame an `atomic` block five times over.
        let mut seen: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();

        for verb in VERBS {
            for (offset, _) in source.match_indices(verb) {
                let line_start = source[..offset].rfind('\n').map(|n| n + 1).unwrap_or(0);
                let line_head = source[line_start..offset].trim_start();
                // Prose about SQL is not SQL.
                if line_head.starts_with("//") || line_head.starts_with('*') {
                    continue;
                }

                // The literal this verb sits in. No opening quote before it
                // means it is not in one.
                let Some(lit_start) = source[..offset].rfind('"') else {
                    continue;
                };
                if !seen.insert(lit_start) {
                    continue;
                }
                let lit_end = source[offset..]
                    .find('"')
                    .map(|i| offset + i)
                    .unwrap_or(source.len());

                // A window before the literal, so `repo::atomic(` is visible.
                // Backed up to a char boundary: these files have em dashes in
                // their comments, and slicing into one panics.
                let mut window = lit_start.saturating_sub(120);
                while window > 0 && !source.is_char_boundary(window) {
                    window -= 1;
                }

                let line = source[..lit_start].matches('\n').count() + 1;
                out.push((name.clone(), line, source[window..lit_end].to_string()));
            }
        }
    }

    out
}

/// Every `.query(…)` argument in the repositories, with its file and line.
pub fn queries() -> Vec<(String, usize, String)> {
    let mut out = statements();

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
