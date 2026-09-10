//! Core of the `rssa` global news service.
//!
//! This crate holds everything a plugin author needs and nothing else: the
//! domain types that flow between lanes, the three plugin traits, the registry
//! those plugins are installed into, the tokio message bus that connects the
//! lanes, and configuration loading.
//!
//! The lanes, as drawn in `rssa.png`:
//!
//! ```text
//! Scheduler -> Downloaders -> Merge -> Pipeline -> Exporters
//! ```

pub mod bus;
pub mod classify;
pub mod config;
pub mod derive;
pub mod entity;
pub mod error;
pub mod merge;
pub mod model;
pub mod plugin;
pub mod portable;
pub mod registry;
pub mod schedule;
pub mod vector;

pub use error::{Error, Result};
