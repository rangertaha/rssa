//! Repositories — the only place SurrealQL is written.

mod domains;
mod items;
mod runs;
mod sources;
mod topics;

pub use domains::{DomainKey, Domains};
pub use items::{ItemFilter, Items, SearchHit};
pub use runs::Runs;
pub use sources::{SourceUpdate, Sources};
pub use topics::Topics;

use rssa_core::Error;

/// Wrap dependent statements so they commit together or not at all.
///
/// SurrealDB runs each statement of a multi-statement query in **its own
/// transaction** unless an explicit `BEGIN`/`COMMIT` says otherwise, and a
/// statement that errors does not stop the ones after it — the crate relies on
/// exactly that independence elsewhere, via `take_errors()`. For a cascade that
/// is the wrong default and it was silently in force:
///
/// `Sources::delete` sent four statements — delete the items, delete the runs,
/// detach the children, delete the source. If the first hit a write conflict
/// with the ingest pipeline (which is precisely when a delete is contended),
/// the other three still committed. The source was gone and its items were
/// still there, each pointing at a record that no longer existed: invisible to
/// every query that filters by feed, counted against nothing, and removable
/// only by retention. `Topics::delete` had the same shape with the worse
/// ordering — a failed detach still deleted the topic, leaving items carrying
/// the id of a topic that does not exist, which the data model says cannot
/// happen.
///
/// Any `query()` with more than one statement in this crate goes through here.
/// `a_multi_statement_query_is_atomic` in the store's tests walks the source
/// and fails if one does not, because "remember to wrap it" is exactly the kind
/// of instruction that gets forgotten by the third cascade.
pub(crate) fn atomic(statements: &str) -> String {
    debug_assert!(
        statements.matches(';').count() > 1,
        "atomic() is for dependent statements; a single statement is already \
         atomic and wrapping it only adds round trips"
    );
    format!("BEGIN;\n{statements}\nCOMMIT;")
}

/// Map a SurrealDB error into the framework's error type.
pub(crate) fn db_err(context: &str, e: impl std::fmt::Display) -> Error {
    Error::store(format!("{context}: {e}"))
}

/// True when the error is a unique-index violation.
///
/// The item exporter relies on this: inserting an item whose fingerprint is
/// already stored is the *expected* outcome on every poll of an unchanged feed,
/// and must be counted as a duplicate rather than reported as a failure.
pub(crate) fn is_unique_violation(message: &str) -> bool {
    message.contains("already contains")
}
