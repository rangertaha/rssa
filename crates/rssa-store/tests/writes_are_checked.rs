//! Every write asks the response whether it worked.
//!
//! # The class this retires
//!
//! `db.query(...).await` returns `Ok(Response)` for a statement that FAILED.
//! The errors live inside the response, keyed by statement index, and are
//! surfaced only by `.check()` or `.take_errors()`. A read gets this for free —
//! `.take(0)` fails to decode and the error escapes — but a write that ignores
//! its response cannot tell success from refusal, and neither can its caller.
//!
//! It has bitten this crate four times, each fixed as an instance:
//!
//! - `Links::relate` reported a duplicate edge as newly created.
//! - `Rules::set` accepted a rule the schema refused.
//! - the migration runner reported a failed migration as applied.
//! - `CatalogRepo::write` and `write_properties` — the worst of the four,
//!   because `write_properties` DELETES before it creates. A property refused
//!   by an `ASSERT` was silently gone, the import printed success, and every
//!   object carrying that property was then rejected by a catalog that no
//!   longer declared it.
//!
//! Four instances is a class, and "remember to call `.check()`" is a
//! convention. The convention is now a test: this reads the repositories and
//! fails the build for a write whose response nobody asks about.
//!
//! It is deliberately a TEXT scan. The alternative — a wrapper every write must
//! be routed through — is the same convention wearing a different hat, because
//! nothing would stop the next write calling `db().query()` directly.

use std::path::{Path, PathBuf};

fn repo_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/repo")
}

/// Statements that change something. A response nobody reads is fine for a
/// read: its `take` is the error surface.
const WRITE_VERBS: &[&str] = &[
    "CREATE ", "UPDATE ", "UPSERT ", "DELETE ", "RELATE ", "INSERT ", "DEFINE ",
];

/// How a chain can satisfy the check.
const SURFACES: &[&str] = &[".check()", "take_errors()"];

/// Every `.query(` chain in a file, as (line number, whole chain text).
///
/// A chain ends at the first `;` that is NOT inside a string literal. That
/// qualification is the whole difficulty: the SQL is a multi-line literal full
/// of statement separators, so `DELETE tagged WHERE …;` inside a query looks
/// exactly like the end of a Rust statement. Reading it as one truncated every
/// multi-statement chain in the crate before its `.check()`, and the first
/// version of this test reported a dozen writes that were already correct.
fn query_chains(source: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();

    for (i, line) in lines.iter().enumerate() {
        if !line.contains(".query(") {
            continue;
        }
        let mut chain = String::new();
        let mut in_string = false;
        for line in &lines[i..] {
            chain.push_str(line);
            chain.push('\n');

            let mut escaped = false;
            let mut ends_statement = false;
            for c in line.chars() {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_string = !in_string,
                    _ => {}
                }
            }
            if !in_string {
                ends_statement = line.trim_end().ends_with(';');
            }
            if ends_statement {
                break;
            }
        }
        out.push((i + 1, chain));
    }
    out
}

/// Whether this `.query(` is the tail of a `let … = self.store.db()` chain.
///
/// The chain starts at `.query(`, several lines below the binding, so the
/// binding has to be looked for rather than read off the front. Every line
/// between must be a method-chain continuation — that is what makes it THIS
/// chain's binding.
///
/// The first version accepted any `let` within five lines, which is a blind
/// spot big enough to hide the exact defect this file exists to catch:
/// `Runs::prune` has `let found = doomed.len();` two lines above an unbound
/// `DELETE run`, and `Objects::prune_before` has `let ids = …` one line above
/// its cascade. Delete the `.check()` from either and the guard stayed green.
fn bound_above(source: &str, line: usize) -> bool {
    let lines: Vec<&str> = source.lines().collect();
    // `line` is 1-indexed and names the `.query(` line itself.
    let mut i = line - 1;
    while i > 0 {
        i -= 1;
        let trimmed = lines[i].trim();
        if trimmed.starts_with('.') {
            continue;
        }
        // The head of the chain. A binding here owns this response.
        return trimmed.starts_with("let ") && trimmed.contains('=');
    }
    false
}

#[test]
fn every_write_checks_its_response() {
    let mut unchecked = Vec::new();
    let mut writes_seen = 0usize;

    for entry in std::fs::read_dir(repo_dir()).expect("the repo directory is readable") {
        let path = entry.expect("a directory entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();
        let source = std::fs::read_to_string(&path).expect("a readable module");
        // Production code only. A `#[cfg(test)]` module's setup queries are
        // asserted on by the test around them.
        let source = source
            .split_once("#[cfg(test)]")
            .map(|(before, _)| before.to_string())
            .unwrap_or(source);

        for (line, chain) in query_chains(&source) {
            let uppercase = chain.to_uppercase();
            if !WRITE_VERBS.iter().any(|v| uppercase.contains(v)) {
                continue;
            }
            writes_seen += 1;
            if SURFACES.iter().any(|s| chain.contains(s)) {
                continue;
            }
            // ONLY the fire-and-forget writes.
            //
            // A chain bound to a variable — `let mut res = …query(…)` — always
            // has an error surface available on that response, and the code
            // around it visibly uses one: `res.take(0)` for a `RETURN`ing
            // write, `q.take_errors()` where the caller wants to tell a
            // duplicate from a real failure. Deciding from text whether it
            // does, several statements later, needs guesses about how far to
            // look, and the first versions of this test guessed wrong in both
            // directions.
            //
            // An UNBOUND chain needs no guessing. The response is dropped on
            // the spot, so unless `.check()` is in the chain there is no
            // surface at all and the statement's failure is unreachable. That
            // is precisely the shape all five catalog writes had, and the one
            // that silently deleted a type's properties and did not put them
            // back.
            if !chain.trim_start().starts_with(".query(")
                && !chain.trim_start().starts_with("self")
                && !chain.trim_start().starts_with("db")
            {
                continue;
            }
            if bound_above(&source, line) {
                continue;
            }
            unchecked.push(format!("{name}:{line}"));
        }
    }

    assert!(
        writes_seen >= 10,
        "the scan found only {writes_seen} writes, so it is no longer matching \
         `.query(` chains and would pass vacuously"
    );

    assert!(
        unchecked.is_empty(),
        "these writes never ask their response whether the statement \
         succeeded:\n\n  {}\n\n\
         `db.query(…).await` is `Ok` for a statement that FAILED — the error is \
         inside the response until `.check()` or `.take_errors()` asks for it. \
         Without that the caller is told a write happened that did not, which \
         is how a deleted-then-not-recreated property left an import reporting \
         success while the type it wrote was permanently incomplete.",
        unchecked.join("\n  ")
    );
}
