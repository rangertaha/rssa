//! Repositories: one per table, and the helpers every statement shares.
//!
//! Two tables refer to a URI by record link, and SurrealDB cascades nothing:
//! delete a URI and its rules, runs, observations, subscriptions and events
//! are still there, pointing at a record that is gone. `URI_DEPENDENTS` is
//! the one list of those tables, every cascade renders its deletes from it,
//! and a guard checks the list against the schema so a new table cannot be
//! left out in silence.

mod domains;
mod events;
mod job_runs;
mod observations;
mod rules;
mod runs;
mod subscriptions;
mod uris;

pub use domains::{DomainFilter, DomainKey, Domains};
pub use events::{EventFilter, Events, SearchHit, Stored};
pub use job_runs::{JobRun, JobRuns, JobStatus};
pub use observations::{hour_of_week, Delta, Folded, Observation, Observations, HOURS_PER_WEEK};
pub use rules::Rules;
pub use runs::Runs;
pub use subscriptions::Subscriptions;
pub use uris::{UriUpdate, Uris};

use rssa_core::Error;

/// Every table carrying a `record<uri>` that a URI's deletion must take with it.
///
/// A record link is not an edge and is not cascaded by anything: delete a URI
/// and its `subscription` row is still there, and the WebSub sweep keeps
/// re-subscribing to the hub for ever. Every cascade renders its deletes from
/// this list; the guard below checks it against the schema.
pub(crate) const URI_DEPENDENTS: &[&str] = &["rule", "run", "observation", "subscription", "event"];

/// `DELETE` for every table that hangs off the URIs `predicate` selects.
pub(crate) fn uri_dependents(predicate: &str) -> String {
    URI_DEPENDENTS
        .iter()
        .map(|table| {
            format!(
                "DELETE {table} WHERE uri {predicate};
"
            )
        })
        .collect()
}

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
/// only by retention. A tag vocabulary this store once had suffered the same
/// shape with the worse ordering — a failed detach still deleted the tag,
/// leaving rows carrying an id that no longer existed, which the data model
/// says cannot happen.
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
/// Every error a failed transaction reported, in statement order.
///
/// A transaction that fails produces one entry per statement, not one error:
///
/// ```text
/// 1  The query was not executed due to a failed transaction
/// 2  The query was not executed due to a failed transaction
/// 3  An error occurred: no such uri            <- the THROW
/// 4  The query was not executed due to a cancelled transaction
/// 5  Cannot COMMIT: the transaction was aborted due to a prior error
/// ```
///
/// `Response::check()` surfaces whichever it finds first, which is usually one
/// of the wrappers — so "no such uri", a 400, reached the caller as "failed
/// transaction", which reads like the database being broken.
///
/// **This returns all of them and lets the caller ask its own question**, and
/// that is the point rather than a convenience. Two earlier versions picked a
/// single message and both were wrong intermittently: choosing by lowest
/// statement index picks a wrapper, because the statements *before* the failure
/// are reported too; choosing by excluding the wrapper's wording depends on
/// wording that varies with which statement lost the race. The error map is a
/// `HashMap`, so any "pick one" rule that is not total is a coin flip — and a
/// coin flip is how a duplicate edge came to be reported as newly created about
/// half the time.
pub(crate) fn failures(errors: std::collections::HashMap<usize, surrealdb::Error>) -> Vec<String> {
    let mut out: Vec<(usize, String)> = errors
        .into_iter()
        .map(|(at, e)| (at, e.to_string()))
        .collect();
    out.sort_by_key(|(at, _)| *at);
    out.into_iter().map(|(_, m)| m).collect()
}

/// The message a `THROW` carries, out of [`failures`].
///
/// `An error occurred: ` is the prefix SurrealDB puts on a thrown value, and it
/// is the only marker in the list that is not wording chosen for a wrapper.
pub(crate) fn thrown(messages: &[String]) -> Option<&str> {
    /// What SurrealDB prefixes a `THROW`'s message with.
    const THROWN: &str = "An error occurred: ";
    messages.iter().find_map(|m| m.strip_prefix(THROWN))
}

/// The best sentence to hand an operator out of [`failures`].
///
/// A `THROW` if there was one — those are written for a person to read —
/// otherwise everything, joined. Joining rather than picking is deliberate: the
/// wrappers are noise, but a rule for telling them apart is exactly what kept
/// being wrong, and a slightly noisy error beats a randomly chosen one.
pub(crate) fn failure_message(messages: &[String]) -> String {
    match thrown(messages) {
        Some(message) => message.to_string(),
        None => messages.join("; "),
    }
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

#[cfg(test)]
mod cascade_lists {
    use super::URI_DEPENDENTS;

    const SCHEMA: &str = include_str!("../../../../migrations/0001_init.surql");

    fn uri_referencing_tables() -> Vec<String> {
        SCHEMA
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("DEFINE FIELD uri ON ")?;
                let (name, rest) = rest.split_once(' ')?;
                rest.starts_with("TYPE record<uri>")
                    .then(|| name.to_string())
            })
            .collect()
    }

    #[test]
    fn a_uri_delete_covers_everything_that_points_at_it() {
        let found = uri_referencing_tables();
        assert!(
            found.len() >= 4,
            "the schema scan found {found:?}, so it is no longer matching \
             `DEFINE FIELD uri ON … TYPE record<uri>` and would pass vacuously"
        );
        for table in &found {
            assert!(
                URI_DEPENDENTS.contains(&table.as_str()),
                "`{table}.uri` is a link to a URI and `{table}` is not in \
                 URI_DEPENDENTS, so deleting a URI leaves those rows pointing at a \
                 record that is gone"
            );
        }
        for listed in URI_DEPENDENTS {
            assert!(
                found.contains(&listed.to_string()),
                "URI_DEPENDENTS names `{listed}`, which has no `record<uri>` field in \
                 the schema — and a `DELETE` naming a table that does not exist aborts \
                 the transaction it is in"
            );
        }
    }
}
