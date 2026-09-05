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
