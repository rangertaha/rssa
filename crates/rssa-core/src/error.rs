//! Error types shared across the framework.

use std::fmt;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The framework's error type.
///
/// Plugin authors return [`Error::plugin`] for their own failures; the engine
/// distinguishes *transient* failures (worth retrying with backoff) from
/// *permanent* ones (worth disabling the source over) via [`Error::is_transient`].
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("storage error: {0}")]
    Store(String),

    #[error("plugin `{plugin}`: {source}")]
    Plugin {
        plugin: String,
        #[source]
        source: anyhow::Error,
        transient: bool,
    },

    #[error("no {kind} plugin named `{name}` is registered")]
    UnknownPlugin { kind: &'static str, name: String },

    #[error("invalid schedule `{expr}`: {reason}")]
    Schedule { expr: String, reason: String },

    /// Abandoned because the engine is shutting down.
    ///
    /// Kept apart from every other failure so the bookkeeper does not charge a
    /// source for our own shutdown.
    #[error("{0} was cancelled: the engine is stopping")]
    Cancelled(String),

    #[error("http error: {0}")]
    Http(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid request: {0}")]
    Invalid(String),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Error {
    /// A permanent plugin failure. The engine will not retry this run.
    pub fn plugin(plugin: impl Into<String>, source: impl Into<anyhow::Error>) -> Self {
        Error::Plugin {
            plugin: plugin.into(),
            source: source.into(),
            transient: false,
        }
    }

    /// A transient plugin failure — a timeout, a 5xx, a DNS blip. The engine
    /// applies exponential backoff and tries the source again later.
    pub fn transient(plugin: impl Into<String>, source: impl Into<anyhow::Error>) -> Self {
        Error::Plugin {
            plugin: plugin.into(),
            source: source.into(),
            transient: true,
        }
    }

    pub fn config(msg: impl fmt::Display) -> Self {
        Error::Config(msg.to_string())
    }

    pub fn store(msg: impl fmt::Display) -> Self {
        Error::Store(msg.to_string())
    }

    /// Abandoned because the engine is stopping, not because anything failed.
    pub fn cancelled(what: impl Into<String>) -> Self {
        Error::Cancelled(what.into())
    }

    /// Whether the engine should retry rather than give up.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Plugin { transient, .. } => *transient,
            Error::Http(_) | Error::Cancelled(_) => true,
            _ => false,
        }
    }

    /// Whether this is our own shutdown rather than a fault of the source.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Cancelled(_))
    }
}
