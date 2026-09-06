//! The lanes after the scheduler must not stop on the cancellation token.
//!
//! Shutdown is a cascade of channel closures, not a broadcast: the downloader
//! lane aborts its in-flight fetches when the token fires and *then* reports
//! them, so merge emits its last batches microseconds after cancellation. A
//! lane that leaves on the token has already dropped its receiver by then.
//!
//! Both `pipeline::run` and `export::run` used to do exactly that, behind a
//! `try_recv` drain that looks like it prevents this and does not — `try_recv`
//! sees only what is already buffered. The cost was the whole last batch of
//! every shutdown: items discarded, and no `RunFinished` published, so the run
//! row stayed `running` forever.
//!
//! These tests drive each lane directly, because at the engine level the window
//! is a genuine race and a test that only sometimes reproduces a bug is not a
//! regression test. Here the ordering is exact: cancel first, send afterwards.

use rssa_core::bus::{Event, EventBus};
use rssa_core::model::{DomainId, Item, SourceId};
use rssa_core::plugin::{Batch, HttpClientRef};
use rssa_server::engine::{export, pipeline};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn an_item(source: &SourceId) -> Item {
    Item {
        id: None,
        source: source.clone(),
        domain: DomainId::new("example.com"),
        url: "https://example.com/a".into(),
        guid: None,
        fingerprint: "fingerprint-a".into(),
        title: "A".into(),
        summary: None,
        content: None,
        author: None,
        lang: None,
        published_at: None,
        fetched_at: chrono::Utc::now(),
        categories: Vec::new(),
        topics: Vec::new(),
        media: Vec::new(),
        provenance: vec!["feed".into()],
        read: false,
        starred: false,
        extra: Default::default(),
    }
}

fn a_batch() -> (uuid::Uuid, Batch) {
    let run_id = uuid::Uuid::new_v4();
    let source = SourceId::new("source-under-test");
    let batch = Batch::new(run_id, source.clone(), vec![an_item(&source)]);
    (run_id, batch)
}

fn a_pipeline() -> Arc<pipeline::Pipeline> {
    let http: HttpClientRef = Arc::new(
        rssa_plugins::http::ReqwestClient::new(&rssa_core::config::HttpConfig::default()).unwrap(),
    );
    // No stages: this is about the lane's loop, not about what runs inside it.
    Arc::new(pipeline::Pipeline::new(Vec::new(), http))
}

#[tokio::test]
async fn the_pipeline_lane_still_takes_a_batch_that_arrives_after_cancellation() {
    let (input_tx, input_rx) = mpsc::channel(8);
    let (exported_tx, mut exported_rx) = mpsc::channel(8);
    let events = EventBus::new(64);
    let cancel = CancellationToken::new();

    let lane = tokio::spawn(pipeline::run(
        a_pipeline(),
        input_rx,
        exported_tx,
        events.clone(),
        cancel.clone(),
    ));

    // Shutdown begins...
    cancel.cancel();
    tokio::task::yield_now().await;

    // ...and only then does merge finish an in-flight fetch and emit.
    let (run_id, batch) = a_batch();
    input_tx.send(batch).await.expect(
        "the lane must still be listening after cancellation: its input \
                 is what tells it to stop, and merge has not dropped it yet",
    );

    let forwarded = tokio::time::timeout(Duration::from_secs(5), exported_rx.recv())
        .await
        .expect("the batch must be forwarded, not discarded")
        .expect("the export lane's input must still be open");
    assert_eq!(forwarded.run_id, run_id);
    assert_eq!(forwarded.items.len(), 1);

    // Closing the input is the only thing that stops the lane.
    drop(input_tx);
    tokio::time::timeout(Duration::from_secs(5), lane)
        .await
        .expect("the lane must return once its input closes")
        .unwrap();
}

/// A cancelled stage chain must not return a half-processed batch.
///
/// `Pipeline::process` used to `break` out of the chain when its token fired
/// and return the batch as if it were finished. The items had no fingerprint,
/// the unique index rejected them, and the run was recorded as `Failed` — so a
/// shutdown walked a perfectly healthy source up its backoff curve for a fault
/// that was entirely ours.
#[tokio::test]
async fn a_cancelled_stage_chain_is_an_error_rather_than_a_half_processed_batch() {
    struct NeverReached;

    #[async_trait::async_trait]
    impl rssa_core::plugin::Stage for NeverReached {
        fn meta(&self) -> &'static rssa_core::plugin::PluginMeta {
            static META: rssa_core::plugin::PluginMeta = rssa_core::plugin::PluginMeta {
                name: "never-reached",
                kind: rssa_core::plugin::PluginKind::Stage,
                version: "0",
                description: "a stage the cancelled chain must not run",
            };
            &META
        }

        async fn process(
            &self,
            _ctx: &rssa_core::plugin::PipeCtx,
            _batch: Batch,
        ) -> rssa_core::Result<Batch> {
            panic!("a cancelled chain must not run its stages");
        }
    }

    let http: HttpClientRef = Arc::new(
        rssa_plugins::http::ReqwestClient::new(&rssa_core::config::HttpConfig::default()).unwrap(),
    );
    let pipeline = pipeline::Pipeline::new(vec![Arc::new(NeverReached)], http);

    let spent = CancellationToken::new();
    spent.cancel();

    let err = pipeline
        .process(a_batch().1, spent)
        .await
        .expect_err("an unfinished chain is an error, not a batch");
    assert!(
        err.is_cancelled(),
        "it must be reported as cancelled, so the run is Skipped rather than \
         Failed and the source keeps its clean record: {err}"
    );
}

/// A half-broken source must stay half-broken on the poll that stores nothing.
///
/// Merge notes a partial failure on the batch, and the exporter lane folds it
/// into `RunFinished`. But the pipeline lane is the *other* terminal publisher:
/// when every item is a duplicate — which is what happens on almost every poll
/// of a live feed — the batch never reaches the exporters and the pipeline
/// reports the run itself. It used to report `error: None`, so the bookkeeper's
/// `record_success` blanked `last_error` and a feed whose RSS endpoint had gone
/// 404, while its HTML page kept working, read `ok` for ever.
#[tokio::test]
async fn a_partial_failure_survives_a_poll_that_stores_nothing() {
    use rssa_core::bus::Event;

    let (input_tx, input_rx) = mpsc::channel(8);
    let (exported_tx, _exported_rx) = mpsc::channel(8);
    let events = EventBus::new(64);
    let mut seen = events.subscribe();

    let lane = tokio::spawn(pipeline::run(
        a_pipeline(),
        input_rx,
        exported_tx,
        events.clone(),
        CancellationToken::new(),
    ));

    // An empty batch — every item was a duplicate — that still carries a note.
    let source = SourceId::new("source-under-test");
    let mut batch = Batch::new(uuid::Uuid::new_v4(), source, Vec::new());
    batch.partial_error = Some("some downloaders failed: feed: 404".into());
    input_tx.send(batch).await.unwrap();

    let reported = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::RunFinished { error, .. }) = seen.recv().await {
                return error;
            }
        }
    })
    .await
    .expect("the pipeline lane reports a batch the exporters never see");

    assert_eq!(
        reported.as_deref(),
        Some("some downloaders failed: feed: 404"),
        "the note must survive the path a polled feed takes almost every time"
    );

    drop(input_tx);
    let _ = tokio::time::timeout(Duration::from_secs(5), lane).await;
}

#[tokio::test]
async fn the_export_lane_still_takes_a_batch_that_arrives_after_cancellation() {
    let store = rssa_store::Store::connect("memory", &rssa_core::config::DatabaseConfig::default())
        .await
        .unwrap();

    let (input_tx, input_rx) = mpsc::channel(8);
    let events = EventBus::new(64);
    let mut seen = events.subscribe();

    let lane = tokio::spawn(export::run(
        Arc::new(Vec::new()),
        input_rx,
        events.clone(),
        store,
    ));

    // This lane no longer takes a token at all, so "refuses work after
    // cancellation" is now unexpressible rather than merely untrue — the
    // signature is the guarantee. What is left to check is the other half of
    // the contract, and the half that was actually lost: every batch that
    // reaches this lane closes its run, and the lane leaves when, and only
    // when, its input closes.
    let (run_id, batch) = a_batch();
    input_tx
        .send(batch)
        .await
        .expect("the lane must be listening");

    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::RunFinished { run_id, .. }) = seen.recv().await {
                return run_id;
            }
        }
    })
    .await
    .expect("every batch reaching the export lane must close its run");
    assert_eq!(finished, run_id);

    drop(input_tx);
    tokio::time::timeout(Duration::from_secs(5), lane)
        .await
        .expect("the lane must return once its input closes")
        .unwrap();
}

/// A secondary exporter that fails is reported, not merely logged.
///
/// It does not fail the run — the items are stored — but a webhook that has
/// been rejecting every batch for a week must not look like a healthy feed.
/// `Batch::partial_error` carries exactly this reasoning for a downloader that
/// failed alongside one that worked; the export lane logged the failure and
/// dropped it, so the run was recorded `Ok` with `error: None`.
#[tokio::test]
async fn a_secondary_exporter_that_fails_is_named_in_the_run() {
    use rssa_core::plugin::{ExportReport, Exporter};

    struct Refuses;

    #[async_trait::async_trait]
    impl Exporter for Refuses {
        async fn export(&self, _batch: &Batch) -> rssa_core::Result<ExportReport> {
            Err(rssa_core::Error::plugin(
                "refuses",
                anyhow::anyhow!("502 from the endpoint"),
            ))
        }
    }

    struct Stores;

    #[async_trait::async_trait]
    impl Exporter for Stores {
        async fn export(&self, batch: &Batch) -> rssa_core::Result<ExportReport> {
            Ok(ExportReport::exported(batch.items.len()))
        }
    }

    let store = rssa_store::Store::connect("memory", &rssa_core::config::DatabaseConfig::default())
        .await
        .unwrap();

    let (input_tx, input_rx) = mpsc::channel(8);
    let events = EventBus::new(64);
    let mut seen = events.subscribe();

    let exporters = Arc::new(vec![
        export::Named {
            name: "store".into(),
            exporter: Arc::new(Stores),
            is_primary: true,
        },
        export::Named {
            name: "webhook".into(),
            exporter: Arc::new(Refuses),
            is_primary: false,
        },
    ]);
    let lane = tokio::spawn(export::run(exporters, input_rx, events.clone(), store));

    // With a downloader fault already on the batch, which is the case that
    // matters: the bookkeeper writes this string as the SOURCE's `last_error`,
    // so a run-wide exporter fault must not evict the source-specific one.
    let (run_id, mut batch) = a_batch();
    batch.partial_error = Some("some downloaders failed: feed: 404".into());
    input_tx.send(batch).await.unwrap();

    let (status, error) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::RunFinished {
                run_id: id,
                status,
                error,
                ..
            }) = seen.recv().await
            {
                if id == run_id {
                    return (status, error);
                }
            }
        }
    })
    .await
    .expect("the run must be closed");

    assert_eq!(
        status,
        rssa_core::model::RunStatus::Ok,
        "the items are stored, so the run is not a failure"
    );
    let error = error.expect("but the webhook's failure must be on the record");
    assert!(
        error.contains("webhook") && error.contains("502"),
        "and it must say which exporter and why: {error}"
    );
    assert!(
        error.contains("feed: 404"),
        "and it must NOT have evicted the feed's own fault, which is the one \
         thing about this source that its owner can act on: {error}"
    );

    drop(input_tx);
    let _ = tokio::time::timeout(Duration::from_secs(5), lane).await;
}

/// An exporter that panics must not take the lane — and the engine — with it.
///
/// The panic used to propagate out of `export_batch` and kill the export lane's
/// task. That dropped the pipeline's output channel, so the pipeline returned,
/// which dropped merge's, so merge returned; the downloader lane never checks
/// its send, so from that moment every fetch report went nowhere. The scheduler
/// kept firing, the bookkeeper's open-run map grew by an entry per fetch, every
/// `run` row stayed `running`, and every source went on reporting `ok`. One
/// malformed item and the daemon stored nothing again until a restart.
#[tokio::test]
async fn an_exporter_that_panics_does_not_kill_the_lane() {
    use rssa_core::plugin::{ExportReport, Exporter};

    struct Exploding;

    #[async_trait::async_trait]
    impl Exporter for Exploding {
        async fn export(&self, _batch: &Batch) -> rssa_core::Result<ExportReport> {
            panic!("an item this exporter could not survive");
        }
    }

    let store = rssa_store::Store::connect("memory", &rssa_core::config::DatabaseConfig::default())
        .await
        .unwrap();

    let (input_tx, input_rx) = mpsc::channel(8);
    let events = EventBus::new(64);
    let mut seen = events.subscribe();

    let exporters = Arc::new(vec![export::Named {
        name: "exploding".into(),
        exporter: Arc::new(Exploding),
        is_primary: true,
    }]);
    let lane = tokio::spawn(export::run(exporters, input_rx, events.clone(), store));

    // Two batches, so the second proves the lane survived the first.
    for _ in 0..2 {
        let (run_id, batch) = a_batch();
        input_tx
            .send(batch)
            .await
            .expect("the lane must still be listening after a plugin panicked");

        let reported = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Event::RunFinished {
                    run_id: id, error, ..
                }) = seen.recv().await
                {
                    if id == run_id {
                        return error;
                    }
                }
            }
        })
        .await
        .expect("the run must be closed rather than left open for ever");

        assert!(
            reported.is_some_and(|e| e.contains("panicked")),
            "the batch must fail loudly: a batch lost with a message is a bug \
             someone fixes, and a daemon that quietly stops storing is not"
        );
    }

    drop(input_tx);
    tokio::time::timeout(Duration::from_secs(5), lane)
        .await
        .expect("the lane must return once its input closes")
        .unwrap();
}
