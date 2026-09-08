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
        // Redirects are NOT followed, and that is deliberate.
        //
        // reqwest's default policy follows up to ten, and on a 301, 302 or 303
        // it turns a POST into a bodyless GET — dropping the payload, the
        // `Content-Type` and the `Content-Length`. The redirect target then
        // answers 200 to that empty GET, `post()` sees success, and `export`
        // reports every item delivered. A webhook configured with a `http://`
        // URL that the endpoint upgrades to `https://` — which is close to
        // universal — therefore delivered nothing, run after run, silently, and
        // the run was recorded `ok`.
        //
        // A moved webhook is a configuration change the operator has to make,
        // not something to paper over with a request that no longer carries the
        // data. The 3xx now arrives as itself and fails the export loudly.
        let client = reqwest::Client::builder()
            // The same identity every other outbound request carries. This was
            // the one request in the process that did not say who it was.
            .user_agent(rssa_core::config::HttpConfig::default().user_agent)
            .timeout(options.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("building the client: {e}")))?;
        Ok(Self { options, client })
    }

    async fn post(&self, body: &serde_json::Value) -> Result<()> {
        let mut request = self.client.post(&self.options.url).json(body);
        // Through the shared builder, so a configured header REPLACES rather
        // than joins — `.json()` has already set `Content-Type`, and appending
        // an override sent both. Fixed for the downloaders first and left
        // standing here, which is why there is now one producer for it.
        let overrides = crate::http::header_overrides(&self.options.headers)?;
        if !overrides.is_empty() {
            request = request.headers(overrides);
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
        if response.status().is_redirection() {
            let target = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("(no Location header)");
            return Err(Error::plugin(
                NAME,
                anyhow::anyhow!(
                    "{} redirects to {target}; point `exporters.webhook.url` at it directly. \
                     Following the redirect would turn this POST into an empty GET and every \
                     item would be dropped while the export reported success.",
                    self.options.url
                ),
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
        if batch.objects.is_empty() {
            return Ok(ExportReport::default());
        }

        if self.options.batch {
            let body = serde_json::to_value(&batch.objects)
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("serializing items: {e}")))?;
            self.post(&body).await?;
        } else {
            for item in &batch.objects {
                let body = serde_json::to_value(item).map_err(|e| {
                    Error::plugin(NAME, anyhow::anyhow!("serializing an item: {e}"))
                })?;
                self.post(&body).await?;
            }
        }

        Ok(ExportReport::exported(batch.objects.len()))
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
