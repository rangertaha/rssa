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
    /// Subject to publish on. `{domain}`, `{source}` and `{kind}` are
    /// substituted, so subscribers can filter by publisher or by type. The
    /// domain and source are the RUN's — the site and URI that were fetched —
    /// since an object carries no site of its own and may be found by several.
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

    fn subject_for(&self, batch: &Batch, object: &rssa_core::model::Object) -> String {
        // `{source}` keeps its name: it is a documented placeholder in an
        // operator's config, and renaming it to `{uri}` would break every
        // subject template silently. `{kind}` is new, because a subscriber
        // routing on article-versus-person is the first thing anyone will want.
        self.options
            .subject
            .replace("{domain}", batch.domain.as_str())
            .replace("{source}", batch.uri.as_str())
            .replace("{kind}", &object.kind)
    }
}

/// How long a batch may wait for the broker to take it.
///
/// Comfortably inside the engine's ten-second shutdown budget, and short
/// enough that a dead broker costs one batch rather than the lane.
const FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[async_trait]
impl Exporter for NatsExporter {
    async fn export(&self, batch: &Batch) -> Result<ExportReport> {
        if batch.objects.is_empty() {
            return Ok(ExportReport::default());
        }

        let client = self.client().await?;

        // Under the same timeout as the flush below, because `publish` can
        // block for ever.
        //
        // It looks like a fire-and-forget: it pushes a command onto an
        // in-process channel. But that channel is bounded (2048 by default),
        // and while the client is reconnecting nothing drains it — a broker
        // that dies after a successful connection therefore lets about twenty
        // batches queue and then blocks the twenty-first `publish` with no
        // deadline at all. `export_batch` awaits this, so the EXPORT LANE
        // stops: no batch reaches the primary store after that, no
        // `RunFinished` is ever published, every `run` row stays `running`, and
        // the pipeline backpressures behind it. The flush below was given a
        // timeout for exactly this reason and the publish above it was left
        // without one.
        let publish_all = async {
            for item in &batch.objects {
                let payload = serde_json::to_vec(item).map_err(|e| {
                    Error::plugin(NAME, anyhow::anyhow!("serializing an item: {e}"))
                })?;
                client
                    .publish(self.subject_for(batch, item), payload.into())
                    .await
                    .map_err(|e| Error::transient(NAME, anyhow::anyhow!("publishing: {e}")))?;
            }
            Ok::<(), Error>(())
        };

        match tokio::time::timeout(FLUSH_TIMEOUT, publish_all).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(Error::transient(
                    NAME,
                    anyhow::anyhow!(
                        "the broker did not accept this batch within {FLUSH_TIMEOUT:?} \
                         (its queue is full and it is not draining)"
                    ),
                ))
            }
        }

        // Flushed before the batch is reported as exported, and **under a
        // timeout**.
        //
        // `publish` only pushes a command onto an in-process channel: it
        // returns `Ok` whether or not the broker is reachable, so on its own it
        // reports every item delivered while a dead broker eats them. Flushing
        // pushes the bytes out and surfaces a connection that has gone.
        //
        // The timeout is not optional. `Client::flush` awaits an observer that
        // only the connection handler fires, and when the broker is down that
        // handler sits in a reconnect loop with no bound — `max_reconnects`
        // defaults to none — so the await never resolves. Without the timeout
        // this blocked the whole exporter lane: no `RunFinished` for this run
        // or any run after it, the store exporter's items never written, the
        // pipeline backpressured, and every `run` row stuck at `running`. The
        // lane's contract is that a broker being down must not stop items
        // reaching the database, and an unbounded await breaks it completely.
        //
        // Be clear about what this does and does not buy: NATS core is
        // fire-and-forget. A successful flush means the bytes left this process
        // and the connection was alive; it is not an end-to-end acknowledgement,
        // and a server that accepts TCP and stops reading can still lose them.
        // Guaranteed delivery needs JetStream, which this exporter does not use.
        match tokio::time::timeout(FLUSH_TIMEOUT, client.flush()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(Error::transient(
                    NAME,
                    anyhow::anyhow!("flushing to the broker: {e}"),
                ))
            }
            Err(_) => {
                return Err(Error::transient(
                    NAME,
                    anyhow::anyhow!(
                        "the broker did not accept this batch within {FLUSH_TIMEOUT:?}"
                    ),
                ))
            }
        }

        Ok(ExportReport::exported(batch.objects.len()))
    }

    async fn flush(&self) -> Result<()> {
        if let Some(client) = self.client.get() {
            // Bounded, for the same reason as above — and this one runs during
            // shutdown, where the engine is already counting to ten.
            match tokio::time::timeout(FLUSH_TIMEOUT, client.flush()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(Error::plugin(NAME, anyhow::anyhow!("flushing: {e}"))),
                Err(_) => {
                    return Err(Error::plugin(
                        NAME,
                        anyhow::anyhow!("the broker did not answer within {FLUSH_TIMEOUT:?}"),
                    ))
                }
            }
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
