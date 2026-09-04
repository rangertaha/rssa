//! The Pipelines lane.
//!
//! Stages run in the order named by `[pipeline].stages`, each handed the batch
//! the previous one returned. A stage that fails aborts the batch rather than
//! passing half-processed items downstream — a partial batch is worse than none,
//! since a missing fingerprint would defeat deduplication.

use rssa_core::bus::EventBus;
use rssa_core::model::Topic;
use rssa_core::plugin::{Batch, HttpClientRef, PipeCtx, Stage};
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};
use tokio_util::sync::CancellationToken;

/// The ordered stage chain, plus the context stages are given.
pub struct Pipeline {
    stages: Vec<Arc<dyn Stage>>,
    http: HttpClientRef,
    /// Refreshed by the API when topics change, so the `topics` stage never
    /// queries the database.
    topics: Arc<RwLock<Arc<Vec<Topic>>>>,
}

impl Pipeline {
    pub fn new(
        stages: Vec<Arc<dyn Stage>>,
        http: HttpClientRef,
        topics: Arc<RwLock<Arc<Vec<Topic>>>>,
    ) -> Self {
        Self {
            stages,
            http,
            topics,
        }
    }

    pub fn stage_names(&self) -> Vec<&'static str> {
        self.stages.iter().map(|s| s.meta().name).collect()
    }

    /// Run one batch through every stage.
    pub async fn process(
        &self,
        mut batch: Batch,
        cancel: CancellationToken,
    ) -> rssa_core::Result<Batch> {
        let topics = self.topics.read().await.clone();
        let ctx = PipeCtx {
            http: self.http.clone(),
            topics,
            cancel: cancel.clone(),
        };

        for stage in &self.stages {
            if cancel.is_cancelled() {
                break;
            }
            // An empty batch cannot become non-empty, so stop early rather than
            // paying for every remaining stage.
            if batch.items.is_empty() {
                break;
            }

            let name = stage.meta().name;
            let run_id = batch.run_id;
            batch = stage.process(&ctx, batch).await.map_err(|e| {
                tracing::warn!(stage = name, run = %run_id, "stage failed: {e}");
                e
            })?;
        }

        Ok(batch)
    }
}

/// Run the pipeline lane until its input closes or it is cancelled.
pub async fn run(
    pipeline: Arc<Pipeline>,
    mut input: mpsc::Receiver<Batch>,
    exported: mpsc::Sender<Batch>,
    events: EventBus,
    cancel: CancellationToken,
) {
    loop {
        let batch = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            b = input.recv() => match b {
                Some(b) => b,
                None => break,
            },
        };

        let run_id = batch.run_id;
        let source = batch.source.clone();
        let stats = batch.stats.clone();

        match pipeline.process(batch, cancel.clone()).await {
            Ok(processed) => {
                if processed.items.is_empty() {
                    // Everything was a duplicate or was filtered out. Report the
                    // run here, since the exporter lane will never see it.
                    events.publish(rssa_core::bus::Event::RunFinished {
                        run_id,
                        source,
                        status: rssa_core::model::RunStatus::Ok,
                        stats: processed.stats,
                        elapsed_ms: 0,
                        error: None,
                        transient: true,
                        at: chrono::Utc::now(),
                    });
                    continue;
                }
                if exported.send(processed).await.is_err() {
                    break;
                }
            }
            Err(e) => {
                events.publish(rssa_core::bus::Event::RunFinished {
                    run_id,
                    source,
                    status: rssa_core::model::RunStatus::Failed,
                    stats,
                    elapsed_ms: 0,
                    error: Some(e.to_string()),
                    // A stage failing is a bug or a blip on our side, not a
                    // reason to stop asking the publisher.
                    transient: true,
                    at: chrono::Utc::now(),
                });
            }
        }
    }
}
