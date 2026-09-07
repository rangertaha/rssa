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
    /// Whose failure this is.
    ///
    /// **The one place that decides.** The question was answered at five
    /// independent sites, and the only catch-all — `match e { Config |
    /// UnknownPlugin => Ours, _ => Publisher }` — charged the publisher for
    /// everything else. That is not a safe default: a typo in
    /// `[downloaders.jsonapi.headers]` deserialises fine, passes preflight, and
    /// then fails every fetch with `Error::Plugin` — which the catch-all read
    /// as the publisher refusing us, so the feed took a failure and walked to
    /// the six-hour backoff cap for a mistake in `config.toml`. The same
    /// applied to `Store`, `Invalid` and `Other` on that path.
    ///
    /// The match is exhaustive on purpose: a new variant is a compile error
    /// here, which is the only way this stays right. When you add one, ask what
    /// it means for the publisher whose feed happened to be in flight.
    pub fn fault(&self) -> crate::bus::Fault {
        use crate::bus::Fault;
        match self {
            // Ours: the operator's configuration, our own plugins, our own
            // database, our own shutdown, our own bug.
            Error::Config(_)
            | Error::UnknownPlugin { .. }
            | Error::Schedule { .. }
            | Error::Store(_)
            | Error::Cancelled(_)
            | Error::Invalid(_)
            | Error::Other(_) => Fault::Ours,

            // The publisher's: what happened when we went to their server, and
            // what we found when we got there.
            //
            // `Plugin` belongs here because that is what a downloader returns
            // for a document that is not what it claims to be — "not a
            // parseable feed" is the publisher's business, and a feed that has
            // stopped being a feed is exactly what the backoff curve is for.
            // A plugin reporting on OUR configuration must not use it: see the
            // header validation in `rssa_plugins::http`, which returns
            // `Error::Config` for a name or value out of `config.toml`.
            Error::Http(_) | Error::NotFound(_) | Error::Plugin { .. } => Fault::Publisher,
        }
    }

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
