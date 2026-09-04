//! The webhook exporter: POST items to an HTTP endpoint.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::{Error, Result};
use serde::Deserialize;
use std::time::Duration;

pub const NAME: &str = "webhook";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Exporter,
    version: env!("CARGO_PKG_VERSION"),
    description: "POSTs items to an HTTP endpoint",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookOptions {
    pub url: String,
    /// Post the whole batch as one array, rather than one request per item.
    pub batch: bool,
    pub headers: std::collections::BTreeMap<String, String>,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
}

impl Default for WebhookOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            batch: true,
            headers: Default::default(),
            timeout: Duration::from_secs(15),
        }
    }
}

pub struct WebhookExporter {
    options: WebhookOptions,
    client: reqwest::Client,
}

impl WebhookExporter {
    pub fn new(options: WebhookOptions) -> Result<Self> {
        if options.url.is_empty() {
            return Err(Error::config(
                "exporters.webhook is enabled but has no `url`",
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(options.timeout)
            .build()
            .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("building the client: {e}")))?;
        Ok(Self { options, client })
    }

    async fn post(&self, body: &serde_json::Value) -> Result<()> {
        let mut request = self.client.post(&self.options.url).json(body);
        for (k, v) in &self.options.headers {
            request = request.header(k, v);
        }

        let response = request.send().await.map_err(|e| {
            Error::transient(
                NAME,
                anyhow::anyhow!("posting to {}: {e}", self.options.url),
            )
        })?;

        if response.status().is_server_error() || response.status().as_u16() == 429 {
            return Err(Error::transient(
                NAME,
                anyhow::anyhow!("{} returned {}", self.options.url, response.status()),
            ));
        }
        if !response.status().is_success() {
            return Err(Error::plugin(
                NAME,
                anyhow::anyhow!("{} returned {}", self.options.url, response.status()),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl Exporter for WebhookExporter {
    async fn export(&self, batch: &Batch) -> Result<ExportReport> {
        if batch.items.is_empty() {
            return Ok(ExportReport::default());
        }

        if self.options.batch {
            let body = serde_json::to_value(&batch.items)
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("serializing items: {e}")))?;
            self.post(&body).await?;
        } else {
            for item in &batch.items {
                let body = serde_json::to_value(item).map_err(|e| {
                    Error::plugin(NAME, anyhow::anyhow!("serializing an item: {e}"))
                })?;
                self.post(&body).await?;
            }
        }

        Ok(ExportReport::exported(batch.items.len()))
    }
}

pub struct WebhookFactory;

impl ExporterFactory for WebhookFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Exporter>> {
        Ok(std::sync::Arc::new(WebhookExporter::new(cfg.get()?)?))
    }
}
