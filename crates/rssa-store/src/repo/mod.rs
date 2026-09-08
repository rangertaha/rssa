//! Repositories — the only place SurrealQL is written.

mod catalog;
mod domains;
mod objects;
mod runs;
mod subscriptions;
mod topics;
mod uris;

pub use catalog::CatalogRepo;
pub use domains::{DomainKey, Domains};
pub use objects::{ObjectFilter, Objects, SearchHit};
pub use runs::Runs;
pub use subscriptions::Subscriptions;
pub use topics::Topics;
pub use uris::{UriUpdate, Uris};

use rssa_core::Error;

/// Wrap dependent statements so they commit together or not at all.
///
/// SurrealDB runs each statement of a multi-statement query in **its own
/// transaction** unless an explicit `BEGIN`/`COMMIT` says otherwise, and a
/// statement that errors does not stop the ones after it — the crate relies on
/// exactly that independence elsewhere, via `take_errors()`. For a cascade that
/// is the wrong default and it was silently in force:
///
/// `Uris::delete` sent four statements — delete the items, delete the runs,
/// detach the children, delete the URI. If the first hit a write conflict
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
/// `a_multi_statement_query_is_atomic` in the store's tests walks the URI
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
/// The message a `THROW` inside a transaction actually carries.
///
/// `Response::check()` reports whichever error it happens to find first, and a
/// failed transaction produces one per statement:
///
/// ```text
/// 1  The query was not executed due to a failed transaction
/// 2  The query was not executed due to a failed transaction
/// 3  An error occurred: no such topic          <- the THROW
/// 4  The query was not executed due to a cancelled transaction
/// 5  Cannot COMMIT: the transaction was aborted due to a prior error
/// ```
///
/// Only line 3 is a sentence somebody wrote on purpose, and `An error
/// occurred: ` is the prefix SurrealDB puts on a `THROW`. That prefix is the
/// marker; the surrounding wording is not, and two earlier attempts to find the
/// throw by *excluding* the wrapper's text both failed intermittently — the
/// wording differs between "failed" and "cancelled" depending on which
/// statement lost the race, and the statement index is no help either, because
/// the statements *before* the throw are reported too.
///
/// This matters because "no such topic" reaching the caller as "failed
/// transaction" makes a 400 look like a 500: the user typed a name that is not
/// there, and the message told them the database was broken.
pub(crate) fn thrown(errors: std::collections::HashMap<usize, surrealdb::Error>) -> Option<String> {
    /// What SurrealDB prefixes a `THROW`'s message with.
    const THROWN: &str = "An error occurred: ";

    let mut fallback = None;
    for (_, error) in errors {
        let message = error.to_string();
        match message.strip_prefix(THROWN) {
            Some(thrown) => return Some(thrown.to_string()),
            // Something failed that was not a THROW — a constraint, a conflict.
            // Worth reporting if no THROW turns up, but a THROW outranks it.
            None => fallback.get_or_insert(message),
        };
    }
    fallback
}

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

/// True when the store lost a race and says so.
///
/// SurrealDB's message ends "This transaction can be retried", which is exactly
/// what it means: two writers touched one row and one of them has to go again.
fn is_write_conflict(message: &str) -> bool {
    message.contains("Transaction conflict") || message.contains("write conflict")
}

/// Run a write that races the engine, retrying a lost race.
///
/// **For writes a person asked for that touch a row a lane also writes.** The
/// engine is always writing: the scheduler persists `next_run` on every tick,
/// the bookkeeper writes health after every fetch, the ingest lane inserts
/// items. A `PATCH /feeds/{id}` landing at the same moment lost the race and
/// the caller got a 500 saying "There was a problem with the key-value store" —
/// for a request that was correct and would have succeeded a millisecond
/// earlier. The end-to-end suite caught this as a flaky test, which is the same
/// thing a user sees as an occasional inexplicable failure.
///
/// Not for the lanes themselves: they have their own retry semantics — a run
/// that loses a race is reported and comes round again on the schedule.
pub(crate) async fn retrying<T, F, Fut>(what: &str, mut op: F) -> rssa_core::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = rssa_core::Result<T>>,
{
    /// Enough for the contention that actually happens — the competing writer
    /// is a single tick or a single fetch, not a sustained load.
    const ATTEMPTS: u32 = 4;

    let mut attempt = 0;
    loop {
        match op().await {
            Err(e) if attempt < ATTEMPTS && is_write_conflict(&e.to_string()) => {
                attempt += 1;
                tracing::debug!(what, attempt, "retrying after a write conflict: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(10 * attempt as u64)).await;
            }
            other => return other,
        }
    }
}
