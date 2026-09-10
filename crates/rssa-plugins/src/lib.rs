//! The plugins shipped with rssa.
//!
//! Every one of these is an ordinary plugin: nothing here is privileged, and a
//! third-party crate registers its own the same way.
//!
//! ```no_run
//! use rssa_core::registry::Registry;
//! # fn build(store: rssa_store::Store) -> rssa_core::Result<Registry> {
//! let registry = Registry::builder()
//!     .downloaders(rssa_plugins::downloaders::builtin())
//!     .stages(rssa_plugins::stages::builtin(store.clone()))
//!     .exporters(rssa_plugins::exporters::builtin(store))
//!     .build()?;
//! # Ok(registry)
//! # }
//! ```

pub mod agents;
pub mod cache;
pub mod downloaders;
pub mod embed;
pub mod exporters;
pub mod http;
pub mod item;
pub mod jobs;
pub mod normalizers;
pub mod politeness;
pub mod robots;
pub mod stages;
pub mod websub;

use rssa_core::registry::{Registry, RegistryBuilder};
use rssa_core::Result;
use rssa_store::Store;

/// A registry containing every built-in plugin.
pub use embed::embedder;

pub fn registry(store: Store) -> Result<Registry> {
    builder(store).build()
}

/// A builder pre-loaded with the built-ins, for adding third-party plugins.
pub fn builder(store: Store) -> RegistryBuilder {
    Registry::builder()
        .downloaders(downloaders::builtin())
        .stages(stages::builtin(store.clone()))
        .exporters(exporters::builtin(store.clone()))
        .jobs(jobs::builtin(store))
}
