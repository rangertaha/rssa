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

/// Write a batch out and make sure it actually went.
///
/// **Both destinations go through here.** Flushing before reporting is the
/// whole contract: `tokio::fs::File` and `tokio::io::stdout()` both buffer, so
/// `write_all` copies into a buffer, returns `Ok`, and stashes any error for
/// the NEXT write. A full disk let one batch report every item written when
/// nothing had reached the file, with the `ENOSPC` arriving attached to the
/// following batch — blaming the wrong run, or if there was no following
/// batch, appearing only as a warning at shutdown.
///
/// It is one function because the two branches were two copies and only one of
/// them was fixed: the stdout branch kept `flush().await.ok()`, so
/// `rssa server | head` reported every item exported after the reader had gone
/// and logged nothing at all.
async fn write_out<W>(writer: &mut W, payload: &str, what: &str) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    writer
        .write_all(payload.as_bytes())
        .await
        .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("{what}: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("{what}: {e}")))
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
            write_out(&mut tokio::io::stdout(), &payload, "writing to stdout").await?;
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
            write_out(file, &payload, "writing items").await?;
        }

        Ok(ExportReport::exported(batch.items.len()))
    }

    async fn flush(&self) -> Result<()> {
        if let Some(file) = self.file.lock().await.as_mut() {
            // `sync_all`, not just `flush`. Flushing hands the bytes to the
            // kernel; this is the shutdown path, and a reader of this file
            // after a power loss wants them on the disk. `export` flushes after
            // every batch, so this is the only place the extra cost is paid.
            file.flush()
                .await
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("flushing items: {e}")))?;
            file.sync_all()
                .await
                .map_err(|e| Error::plugin(NAME, anyhow::anyhow!("syncing items: {e}")))?;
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

#[cfg(test)]
mod write_tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// A writer that takes the bytes and fails when asked to make them real —
    /// a closed pipe, or a full disk.
    struct FailsOnFlush;

    impl tokio::io::AsyncWrite for FailsOnFlush {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A write that never reached its destination is not an export.
    ///
    /// `write_all` on a buffered writer returns `Ok` having copied into a
    /// buffer. Reporting the batch on the strength of that told the engine
    /// items had been delivered that had not — and on the stdout path the
    /// flush error was discarded outright, so `rssa server | head` reported
    /// every item exported after the reader had gone, and logged nothing.
    #[tokio::test]
    async fn a_failed_flush_is_reported_rather_than_swallowed() {
        let err = write_out(&mut FailsOnFlush, "{}\n", "writing to stdout")
            .await
            .expect_err("a write that did not land must be an error");
        assert!(
            err.to_string().contains("writing to stdout"),
            "and it must say which destination: {err}"
        );
    }
}
