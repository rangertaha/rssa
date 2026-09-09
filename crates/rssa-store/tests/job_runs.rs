//! What a job did, after whoever asked has gone.
//!
//! A job may take an hour and the request that starts it returns as soon as it
//! is spawned. Without a record, "did that job work?" has no answer once the
//! client disconnects — and a progress stream cannot survive a reconnect.
//!
//! The case worth pinning is the interrupted one. A job running when the
//! process stops leaves a row saying `running` that nothing will ever close, so
//! `rssa job runs` reports a job still in flight for ever. Startup is the one
//! moment when nothing can be running, which is what makes closing them
//! unconditionally safe rather than needing to know which are stale.

use rssa_core::plugin::JobOutcome;
use rssa_store::repo::JobStatus;
use rssa_store::Store;
use std::collections::BTreeMap;

fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn a_run_is_recorded_before_the_job_starts() {
    // Before, not after: a job that never returns must still leave a row saying
    // it was asked for, or an invocation that wedged is indistinguishable from
    // one that never happened.
    let store = Store::memory().await.expect("a store");
    let id = store
        .job_runs()
        .start("orphan-sweep", &args(&[("delete", "true")]))
        .await
        .expect("opening");

    let runs = store.job_runs().recent(None, 10).await.expect("listing");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, id);
    assert_eq!(runs[0].status, JobStatus::Running);
    assert!(runs[0].finished_at.is_none());
}

#[tokio::test]
async fn the_arguments_are_kept() {
    // "the orphan sweep deleted four thousand objects" is a different fact from
    // "the orphan sweep ran", and the difference is `delete=true`.
    let store = Store::memory().await.expect("a store");
    store
        .job_runs()
        .start("orphan-sweep", &args(&[("delete", "true")]))
        .await
        .expect("opening");

    let runs = store.job_runs().recent(None, 10).await.expect("listing");
    assert_eq!(runs[0].args.get("delete").map(String::as_str), Some("true"));
}

#[tokio::test]
async fn an_outcome_is_readable_after_the_caller_has_gone() {
    let store = Store::memory().await.expect("a store");
    let id = store
        .job_runs()
        .start("fold-observations", &BTreeMap::new())
        .await
        .expect("opening");

    let outcome = JobOutcome {
        summary: "folded 12 of 40 run(s) into 3 URI observation(s)".into(),
        detail: BTreeMap::from([("uris".to_string(), serde_json::json!(3))]),
    };
    store
        .job_runs()
        .finish(&id, JobStatus::Ok, Some(&outcome), None)
        .await
        .expect("closing");

    let runs = store.job_runs().recent(None, 10).await.expect("listing");
    assert_eq!(runs[0].status, JobStatus::Ok);
    assert!(runs[0].finished_at.is_some());
    assert_eq!(runs[0].summary.as_deref(), Some(outcome.summary.as_str()));
    assert_eq!(runs[0].detail.get("uris"), Some(&serde_json::json!(3)));
    assert!(runs[0].error.is_none());
}

#[tokio::test]
async fn a_failure_says_why() {
    let store = Store::memory().await.expect("a store");
    let id = store
        .job_runs()
        .start("deep-crawl", &args(&[("url", "https://example.com")]))
        .await
        .expect("opening");
    store
        .job_runs()
        .finish(
            &id,
            JobStatus::Failed,
            None,
            Some("no such directory".into()),
        )
        .await
        .expect("closing");

    let runs = store.job_runs().recent(None, 10).await.expect("listing");
    assert_eq!(runs[0].status, JobStatus::Failed);
    assert_eq!(runs[0].error.as_deref(), Some("no such directory"));
}

#[tokio::test]
async fn a_run_the_daemon_interrupted_is_closed_at_the_next_start() {
    // THE case. Without this the row says `running` for ever and the CLI shows
    // a job in flight that stopped days ago.
    let store = Store::memory().await.expect("a store");
    store
        .job_runs()
        .start("deep-crawl", &BTreeMap::new())
        .await
        .expect("opening");

    let closed = store.job_runs().abandon_open().await.expect("abandoning");
    assert_eq!(closed, 1);

    let runs = store.job_runs().recent(None, 10).await.expect("listing");
    assert_eq!(
        runs[0].status,
        JobStatus::Cancelled,
        "cancelled, not failed — nothing was wrong with the job"
    );
    assert!(runs[0].finished_at.is_some());
    assert!(runs[0].error.is_some(), "and it should say what happened");
}

#[tokio::test]
async fn a_finished_run_is_not_reopened_or_re_closed() {
    // `abandon_open` runs unconditionally at every start, so it must touch only
    // what is still open — otherwise every restart rewrites the whole history.
    let store = Store::memory().await.expect("a store");
    let id = store
        .job_runs()
        .start("incomplete-objects", &BTreeMap::new())
        .await
        .expect("opening");
    let outcome = JobOutcome {
        summary: "1 object(s), nothing missing".into(),
        detail: BTreeMap::new(),
    };
    store
        .job_runs()
        .finish(&id, JobStatus::Ok, Some(&outcome), None)
        .await
        .expect("closing");

    assert_eq!(
        store.job_runs().abandon_open().await.expect("abandoning"),
        0
    );
    let runs = store.job_runs().recent(None, 10).await.expect("listing");
    assert_eq!(runs[0].status, JobStatus::Ok);
    assert!(runs[0].error.is_none());
}

#[tokio::test]
async fn runs_can_be_read_for_one_job() {
    let store = Store::memory().await.expect("a store");
    for job in ["fold-observations", "orphan-sweep", "fold-observations"] {
        store
            .job_runs()
            .start(job, &BTreeMap::new())
            .await
            .expect("opening");
    }

    let folds = store
        .job_runs()
        .recent(Some("fold-observations"), 10)
        .await
        .expect("listing");
    assert_eq!(folds.len(), 2);
    assert!(folds.iter().all(|r| r.job == "fold-observations"));

    assert_eq!(
        store.job_runs().recent(None, 10).await.expect("all").len(),
        3
    );
}
