//! The Pipelines lane.
//!
//! Stages run in the order named by `[pipeline].stages`, each handed the batch
//! the previous one returned. A stage that fails aborts the batch rather than
//! passing half-processed items downstream — a partial batch is worse than none,
//! since a missing fingerprint would defeat deduplication.

use rssa_core::bus::EventBus;
use rssa_core::plugin::{Batch, HttpClientRef, PipeCtx, Stage};
use std::ops::ControlFlow;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The ordered stage chain, plus the context stages are given.
pub struct Pipeline {
    stages: Vec<Arc<dyn Stage>>,
    http: HttpClientRef,
}

impl Pipeline {
    pub fn new(stages: Vec<Arc<dyn Stage>>, http: HttpClientRef) -> Self {
        Self { stages, http }
    }

    /// Health of each live stage, by name.
    pub async fn health(&self) -> Vec<(String, rssa_core::plugin::Health)> {
        let mut out = Vec::new();
        for stage in &self.stages {
            let name = stage.meta().name;
            let health = super::lane::guarded(name, async { Ok(stage.health().await) })
                .await
                .unwrap_or_else(|e| rssa_core::plugin::Health::Degraded {
                    reason: e.to_string(),
                });
            out.push((name.to_string(), health));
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
        let ctx = PipeCtx {
            http: self.http.clone(),
            cancel: cancel.clone(),
        };

        for stage in &self.stages {
            // Out of time. Returning the batch here would return it
            // *half-processed* — no fingerprint, so the unique index rejects it
            // and the source is penalised for a shutdown that was ours. The
            // caller maps this to `Skipped`, which costs the run nothing.
            if cancel.is_cancelled() {
                return Err(rssa_core::Error::cancelled("pipeline"));
            }
            // An empty batch cannot become non-empty, so stop early rather than
            // paying for every remaining stage.
            if batch.objects.is_empty() {
                break;
            }

            let name = stage.meta().name;
            let run_id = batch.run_id;

            // A stage sees only the object TYPES it declared, and the rest are
            // held back rather than handed to it.
            //
            // This is the whole point of `Stage::types`. Handing a `person` to
            // a stage written for articles is what let a declared type be
            // stored, queried and never processed, silently: the stage looked
            // for a property called `content`, found none, and did nothing.
            // Splitting here means a stage's property names are true of
            // everything it is given, and the objects it will not touch are
            // known rather than lost among the ones it will.
            // Split, keeping each held object's POSITION so rejoining does not
            // reorder the batch. Appending them at the end would work today —
            // a batch is single-type — and would silently shuffle the first
            // mixed batch anybody produces, which is the shape this whole
            // change exists to make impossible.
            let mut mine = Vec::new();
            let mut held: Vec<(usize, rssa_core::model::Object)> = Vec::new();
            for (position, object) in std::mem::take(&mut batch.objects).into_iter().enumerate() {
                if stage.handles(&object.kind) {
                    mine.push(object);
                } else {
                    held.push((position, object));
                }
            }

            if mine.is_empty() {
                // Nothing of this stage's type in the batch. Not a failure —
                // a `person`-only batch legitimately has no article stages to
                // run — but worth saying, because "the stage did nothing" and
                // "the stage was not given anything" look identical afterwards.
                tracing::debug!(
                    stage = name,
                    run = %run_id,
                    kinds = ?kinds_of(&held.iter().map(|(_, o)| o.clone()).collect::<Vec<_>>()),
                    "no objects of this stage's type; skipped"
                );
                batch.objects = held.into_iter().map(|(_, object)| object).collect();
                continue;
            }

            batch.objects = mine;
            // Through `lane::guarded`: a stage that panics used to take this
            // lane's task with it, and the export lane, and merge, silently.
            batch = super::lane::guarded(name, stage.process(&ctx, batch))
                .await
                .map_err(|e| {
                    tracing::warn!(stage = name, run = %run_id, "stage failed: {e}");
                    e
                })?;
            // Back in, at the positions they held. A stage may have dropped or
            // reordered its OWN objects — `dedupe` and `language` both do — and
            // the ones it never saw are unaffected by that, so each is put back
            // where it was, as far as the shortened list allows.
            for (position, object) in held {
                let at = position.min(batch.objects.len());
                batch.objects.insert(at, object);
            }
        }

        // Which types nothing handled. An object that reaches the exporters
        // untouched is a legitimate outcome — it is storage for a type no stage
        // was written for — but it is one worth being able to see, because the
        // alternative reading is that somebody's stage is misconfigured.
        let unhandled = kinds_of(&batch.objects)
            .into_iter()
            .filter(|kind| !self.stages.iter().any(|s| s.handles(kind)))
            .collect::<Vec<_>>();
        if !unhandled.is_empty() {
            tracing::debug!(
                run = %batch.run_id,
                kinds = ?unhandled,
                "objects of these types passed through unprocessed: no stage handles them"
            );
        }

        Ok(batch)
    }
}

/// Run the pipeline lane until its input closes.
///
/// **This lane never sees the engine's cancellation token.** `stages` is a
/// [drain budget](super::lane::drain_budget), built by the caller: live until
/// shutdown and for a few seconds after it, and passed straight through to the
/// stages. The loop watches nothing.
///
/// Taking the budget rather than building it from the engine token is the same
/// move that made `export::run` safe. Three lanes have exited on that token and
/// every one of them lost the last batch of a shutdown (see [`super::lane`]);
/// the rule was written down after the third, and this was the last lane where
/// breaking it was still typeable.
pub async fn run(
    pipeline: Arc<Pipeline>,
    mut input: mpsc::Receiver<Batch>,
    exported: mpsc::Sender<Batch>,
    events: EventBus,
    stages: CancellationToken,
) {
    while let Some(batch) = input.recv().await {
        if process_one(&pipeline, batch, &exported, &events, &stages)
            .await
            .is_break()
        {
            break;
        }
    }
}

/// Run one batch through the stages and forward it.
///
/// There is no longer a separate shutdown drain to keep in step with this: the
/// lane's only loop is the one above, and a batch that arrives during shutdown
/// takes the same path as any other, with less time to take it.
async fn process_one(
    pipeline: &Arc<Pipeline>,
    batch: Batch,
    exported: &mpsc::Sender<Batch>,
    events: &EventBus,
    cancel: &CancellationToken,
) -> ControlFlow<()> {
    {
        let run_id = batch.run_id;
        let source = batch.uri.clone();
        let stats = batch.stats.clone();
        let partial_error = batch.partial_error.clone();

        match pipeline.process(batch, cancel.clone()).await {
            Ok(processed) => {
                if processed.objects.is_empty() {
                    // Everything was a duplicate or was filtered out. Report the
                    // run here, since the exporter lane will never see it.
                    events.publish(rssa_core::bus::Event::RunFinished {
                        run_id,
                        uri: source,
                        status: rssa_core::model::RunStatus::Ok,
                        stats: processed.stats,
                        elapsed_ms: 0,
                        // Carried through, or a half-broken source reads clean
                        // on the path a polled feed takes almost every time.
                        // Every item was a duplicate, so this is the empty
                        // batch — and the exporter lane, which is where the
                        // note used to be read, never sees it. The bookkeeper
                        // then blanked `last_error` on every poll and a feed
                        // whose RSS endpoint had gone 404 read `ok` for ever.
                        error: partial_error,
                        fault: rssa_core::bus::Fault::Publisher,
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
                        uri: source,
                        status: rssa_core::model::RunStatus::Failed,
                        stats: returned.0.stats,
                        elapsed_ms: 0,
                        error: Some("the exporter lane stopped before this batch".into()),
                        // Our lane went away mid-shutdown. Nothing to do with
                        // the publisher.
                        fault: rssa_core::bus::Fault::Ours,
                        transient: true,
                        at: chrono::Utc::now(),
                    });
                    return ControlFlow::Break(());
                }
            }
            Err(e) => {
                // Out of drain budget is not the publisher's fault, and not
                // ours either: nothing was fetched wrongly, we simply stopped.
                // `Skipped` records the run without touching the backoff curve.
                let status = if e.is_cancelled() {
                    rssa_core::model::RunStatus::Skipped
                } else {
                    rssa_core::model::RunStatus::Failed
                };
                events.publish(rssa_core::bus::Event::RunFinished {
                    run_id,
                    uri: source,
                    status,
                    stats,
                    elapsed_ms: 0,
                    error: Some(e.to_string()),
                    // A stage failing is a bug or a blip on our side, not a
                    // reason to stop asking the publisher — and saying so in a
                    // comment was not enough: the bookkeeper charged the source
                    // for it anyway, because `Failed` was `Failed` whoever was
                    // at fault. `Fault::Ours` is what makes the comment true.
                    fault: rssa_core::bus::Fault::Ours,
                    transient: true,
                    at: chrono::Utc::now(),
                });
            }
        }
    }

    ControlFlow::Continue(())
}

/// The distinct object types in a set, for a log line.
fn kinds_of(objects: &[rssa_core::model::Object]) -> Vec<String> {
    let mut kinds: Vec<String> = objects.iter().map(|o| o.kind.clone()).collect();
    kinds.sort();
    kinds.dedup();
    kinds
}
