//! Built-in exporters — the Exporters lane.
//!
//! SurrealDB is the default but has no special status in the code: it is a
//! plugin like the others, and the engine fans every merged batch out to all of
//! them.

pub mod jsonl;
pub mod store;
pub mod webhook;

#[cfg(feature = "nats")]
pub mod nats;

use rssa_core::plugin::ExporterFactory;
use rssa_store::Store;
use std::sync::Arc;

/// Every exporter shipped with rssa.
pub fn builtin(store: Store) -> Vec<Arc<dyn ExporterFactory>> {
    let mut out: Vec<Arc<dyn ExporterFactory>> = vec![
        Arc::new(store::StoreExporterFactory::new(store)),
        Arc::new(jsonl::JsonlFactory),
        Arc::new(webhook::WebhookFactory),
    ];
    #[cfg(feature = "nats")]
    out.push(Arc::new(nats::NatsFactory));
    out
}
