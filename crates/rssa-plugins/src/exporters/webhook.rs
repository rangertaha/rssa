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
            // One request for the whole batch, so it genuinely is
            // all-or-nothing and `?` says exactly the right thing.
            let body = serde_json::to_value(&batch.objects)
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("serializing items: {e}")))?;
            self.post(&body).await?;
            return Ok(ExportReport::exported(batch.objects.len()));
        }

        // ONE ITEM'S FAILURE DOES NOT THROW THE BATCH AWAY.
        //
        // This loop used to `?` on the first error — the same defect
        // `exporters/store.rs` documents having fixed, still standing here. A
        // 413 on one oversized article body meant the forty-seven items after
        // it were never POSTed at all, and the report carrying the count of
        // those already delivered was dropped on the floor. Nothing retries a
        // batch, so on a fast-rotating feed those stories were simply gone.
        //
        // The two kinds of failure are not the same and are not treated the
        // same:
        //
        // - A **permanent** refusal (a 4xx, a redirect, an item that will not
        //   serialise) is about THAT ITEM. Count it, keep going: the rest of
        //   the batch has done nothing wrong.
        // - A **transient** failure (5xx, 429, the connection itself) is about
        //   the DESTINATION. Stop — continuing means N more requests, each
        //   waiting out the full timeout, hammering an endpoint that has
        //   already said it cannot cope, and blocking the export lane for
        //   minutes to learn what the first failure said.
        //
        // Either way the report is returned rather than thrown, because
        // `export_batch` turns `failed` into a note on the run and an unhealthy
        // URI, and that is the only way the operator learns a slice of every
        // batch is being dropped.
        let mut report = ExportReport::default();
        let mut first_error: Option<String> = None;
        let mut failed = 0u64;

        for (sent, item) in batch.objects.iter().enumerate() {
            let outcome = match serde_json::to_value(item) {
                Ok(body) => self.post(&body).await,
                Err(e) => Err(Error::plugin(
                    NAME,
                    anyhow::anyhow!("serializing an item: {e}"),
                )),
            };

            match outcome {
                Ok(()) => report.exported += 1,
                Err(e) => {
                    let transient = e.is_transient();
                    if first_error.is_none() {
                        first_error = Some(e.to_string());
                    }
                    if transient {
                        // Everything not yet attempted is undelivered, and
                        // saying so is the difference between a run that looks
                        // healthy and one that reports what it lost.
                        failed += (batch.objects.len() - sent) as u64;
                        break;
                    }
                    failed += 1;
                }
            }
        }

        if let Some(first) = first_error {
            report.failed = Some(Failures {
                count: failed,
                first,
            });
        }

        Ok(report)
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
