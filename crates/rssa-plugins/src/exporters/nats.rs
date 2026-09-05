//! The NATS exporter: publish each item to a subject.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::{Error, Result};
use serde::Deserialize;
use tokio::sync::OnceCell;

pub const NAME: &str = "nats";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Exporter,
    version: env!("CARGO_PKG_VERSION"),
    description: "Publishes items to a NATS subject",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NatsOptions {
    pub url: String,
    /// Subject to publish on. `{domain}` and `{source}` are substituted, so
    /// subscribers can filter by publisher.
    pub subject: String,
}

impl Default for NatsOptions {
    fn default() -> Self {
        Self {
            url: "nats://127.0.0.1:4222".into(),
            subject: "rssa.items".into(),
        }
    }
}

pub struct NatsExporter {
    options: NatsOptions,
    /// Connected on first use, not at startup, so an unreachable broker does
    /// not stop the daemon from booting.
    client: OnceCell<async_nats::Client>,
}

impl NatsExporter {
    pub fn new(options: NatsOptions) -> Self {
        Self {
            options,
            client: OnceCell::new(),
        }
    }

    async fn client(&self) -> Result<&async_nats::Client> {
        self.client
            .get_or_try_init(|| async {
                async_nats::connect(&self.options.url).await.map_err(|e| {
                    Error::transient(
                        NAME,
                        anyhow::anyhow!("connecting to {}: {e}", self.options.url),
                    )
                })
            })
            .await
    }

    fn subject_for(&self, item: &rssa_core::model::Item) -> String {
        self.options
            .subject
            .replace("{domain}", item.domain.as_str())
            .replace("{source}", item.source.as_str())
    }
}

#[async_trait]
impl Exporter for NatsExporter {
    async fn export(&self, batch: &Batch) -> Result<ExportReport> {
        if batch.items.is_empty() {
            return Ok(ExportReport::default());
        }

        let client = self.client().await?;
        for item in &batch.items {
            let payload = serde_json::to_vec(item)
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("serializing an item: {e}")))?;
            client
                .publish(self.subject_for(item), payload.into())
                .await
                .map_err(|e| Error::transient(NAME, anyhow::anyhow!("publishing: {e}")))?;
        }

        // Flushed before the batch is reported as exported.
        //
        // `publish` only pushes a command onto an in-process channel; it
        // returns `Ok` whether or not the broker is reachable, and on a
        // reconnect the client replaces its connection and discards whatever
        // was still in the old write buffer. So a broker restart silently ate
        // every queued item while `export` returned "all delivered" and the run
        // was recorded `ok`. `flush` waits for the server to acknowledge what
        // has been written, which is what makes the report true.
        //
        // One round trip per batch, not per item.
        client
            .flush()
            .await
            .map_err(|e| Error::transient(NAME, anyhow::anyhow!("flushing: {e}")))?;

        Ok(ExportReport::exported(batch.items.len()))
    }

    async fn flush(&self) -> Result<()> {
        if let Some(client) = self.client.get() {
            client
                .flush()
                .await
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("flushing: {e}")))?;
        }
        Ok(())
    }

    async fn health(&self) -> Health {
        // The connection's actual state, not merely whether we ever had one.
        // Reporting `Ok` for the lifetime of a `OnceCell` meant a broker that
        // had been down for hours still showed green in `rssa plugin list` and
        // in the TUI, which is the one screen an operator looks at to find out.
        let Some(client) = self.client.get() else {
            return Health::Degraded {
                reason: "not connected yet".into(),
            };
        };
        match client.connection_state() {
            async_nats::connection::State::Connected => Health::Ok,
            async_nats::connection::State::Pending => Health::Degraded {
                reason: "reconnecting".into(),
            },
            async_nats::connection::State::Disconnected => Health::Down {
                reason: "disconnected from the broker".into(),
            },
        }
    }
}

pub struct NatsFactory;

impl ExporterFactory for NatsFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Exporter>> {
        Ok(std::sync::Arc::new(NatsExporter::new(cfg.get()?)))
    }
}
