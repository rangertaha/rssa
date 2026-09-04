//! The JSONL exporter: one JSON object per line, to a file or stdout.
//!
//! The cheapest way to see what the pipeline is actually producing, and easy to
//! pipe into anything else.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::{Error, Result};
use serde::Deserialize;
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

pub const NAME: &str = "jsonl";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Exporter,
    version: env!("CARGO_PKG_VERSION"),
    description: "Writes one JSON object per item, to a file or stdout",
};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JsonlOptions {
    /// Destination file. Empty writes to stdout.
    pub path: String,
    /// Include the full article body. Off by default: bodies dominate the file.
    pub include_content: bool,
}

pub struct JsonlExporter {
    options: JsonlOptions,
    /// Held across writes so concurrent batches cannot interleave mid-line.
    file: Mutex<Option<tokio::fs::File>>,
}

impl JsonlExporter {
    pub fn new(options: JsonlOptions) -> Self {
        Self {
            options,
            file: Mutex::new(None),
        }
    }

    fn line(&self, item: &rssa_core::model::Item) -> Result<String> {
        let mut value = serde_json::to_value(item)
            .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("serializing an item: {e}")))?;
        if !self.options.include_content {
            if let Some(obj) = value.as_object_mut() {
                obj.remove("content");
            }
        }
        Ok(value.to_string())
    }
}

#[async_trait]
impl Exporter for JsonlExporter {
    async fn export(&self, batch: &Batch) -> Result<ExportReport> {
        if batch.items.is_empty() {
            return Ok(ExportReport::default());
        }

        let mut payload = String::new();
        for item in &batch.items {
            payload.push_str(&self.line(item)?);
            payload.push('\n');
        }

        if self.options.path.is_empty() {
            let mut stdout = tokio::io::stdout();
            stdout
                .write_all(payload.as_bytes())
                .await
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("writing to stdout: {e}")))?;
            stdout.flush().await.ok();
        } else {
            let mut guard = self.file.lock().await;
            if guard.is_none() {
                let path = PathBuf::from(&self.options.path);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|e| {
                        Error::plugin(NAME, anyhow::anyhow!("{}: {e}", parent.display()))
                    })?;
                }
                let file = tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .await
                    .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("{}: {e}", path.display())))?;
                *guard = Some(file);
            }
            let file = guard.as_mut().expect("just opened");
            file.write_all(payload.as_bytes())
                .await
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("writing items: {e}")))?;
        }

        Ok(ExportReport::exported(batch.items.len()))
    }

    async fn flush(&self) -> Result<()> {
        if let Some(file) = self.file.lock().await.as_mut() {
            file.flush()
                .await
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("flushing items: {e}")))?;
        }
        Ok(())
    }
}

pub struct JsonlFactory;

impl ExporterFactory for JsonlFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Exporter>> {
        Ok(std::sync::Arc::new(JsonlExporter::new(cfg.get()?)))
    }
}
