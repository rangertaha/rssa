//! The Pipelines lane.
//!
//! Stages run in the order named by `[pipeline].stages`, each handed the batch
//! the previous one returned. A stage that fails aborts the batch rather than
//! passing half-processed items downstream — a partial batch is worse than none,
//! since a missing fingerprint would defeat deduplication.

use rssa_core::bus::EventBus;
use rssa_core::model::Topic;
use rssa_core::plugin::{Batch, HttpClientRef, PipeCtx, Stage};
use std::ops::ControlFlow;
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

    /// Health of each live stage, by name.
    pub async fn health(&self) -> Vec<(String, rssa_core::plugin::Health)> {
        let mut out = Vec::new();
        for stage in &self.stages {
            out.push((stage.meta().name.to_string(), stage.health().await));
        }
        out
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
        // recv is polled FIRST, so work already queued wins over the shutdown
        // signal — and on cancel we drain what is buffered rather than
        // discarding it. `lib.rs` promises the lanes drain in channel order;
        // breaking cancel-first made that promise false, silently dropping a
        // batch that had already been fetched and merged.
        let batch = tokio::select! {
            biased;
            b = input.recv() => match b {
                Some(b) => b,
                None => break,
            },
            _ = cancel.cancelled() => {
                // A FRESH token for the drain, not the cancelled one.
                //
                // `Pipeline::process` stops running stages once its token is
                // cancelled, so passing the cancelled token here skipped every
                // stage and forwarded raw items — with an empty `fingerprint`,
                // which the unique index rejects. The batch was destroyed AND
                // the source was penalised with backoff for a failure that was
                // ours. Draining is a bounded amount of work we have decided to
                // finish, so it runs to completion.
                // Bounded: a fresh token lets the stages run (see above), but
                // `extract` makes network calls and stops only on its token, so
                // an unbounded one would let a shutdown issue hundreds of
                // article fetches and then be killed by the 10s cap anyway.
                let drain = CancellationToken::new();
                let deadline = drain.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    deadline.cancel();
                });
                while let Ok(pending) = input.try_recv() {
                    if process_one(&pipeline, pending, &exported, &events, &drain)
                        .await
                        .is_break()
                    {
                        break;
                    }
                }
                break;
            }
        };

        if process_one(&pipeline, batch, &exported, &events, &cancel)
            .await
            .is_break()
        {
            break;
        }
    }
}

/// Run one batch through the stages and forward it.
///
/// Shared by the steady path and the shutdown drain, so the two cannot drift —
/// a drained batch gets exactly the treatment a normal one would.
async fn process_one(
    pipeline: &Arc<Pipeline>,
    batch: Batch,
    exported: &mpsc::Sender<Batch>,
    events: &EventBus,
    cancel: &CancellationToken,
) -> ControlFlow<()> {
    {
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
                    return ControlFlow::Continue(());
                }
                if let Err(returned) = exported.send(processed).await {
                    // The export lane is gone. Say so for THIS batch before
                    // stopping — every other exit from this function publishes
                    // a RunFinished, and a silent one leaves the run row open
                    // forever, which is the defect the drain exists to avoid.
                    events.publish(rssa_core::bus::Event::RunFinished {
                        run_id,
                        source,
                        status: rssa_core::model::RunStatus::Failed,
                        stats: returned.0.stats,
                        elapsed_ms: 0,
                        error: Some("the exporter lane stopped before this batch".into()),
                        transient: true,
                        at: chrono::Utc::now(),
                    });
                    return ControlFlow::Break(());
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

    ControlFlow::Continue(())
}
