//! Running a job, and asking what jobs there are.
//!
//! # Why this takes a NAME
//!
//! `POST /api/v1/jobs/{name}/run`. The set of runnable things is the set of
//! registered [`Job`](rssa_core::plugin::Job) implementations, fixed when the
//! binary was built — an endpoint that took a command line would be remote code
//! execution with extra steps, however well authenticated, and no amount of
//! validation on the string makes that untrue.
//!
//! Arguments are a map checked against the job's declared
//! [`JobParam`](rssa_core::plugin::JobParam)s before it starts. An unknown key
//! is refused rather than ignored: a caller who misspells `depth` should be
//! told, not silently given the default.
//!
//! # Why it runs in the daemon rather than in the CLI
//!
//! The store is embedded and single-writer. A job run from `rssa` while the
//! daemon holds the database would not contend for a lock — it would fail to
//! open it at all. So the CLI asks the daemon, which is also what makes
//! progress reportable and a run recordable.
//!
//! # Why the request returns before the job does
//!
//! A job may take an hour. Holding an HTTP request open for that is a timeout
//! waiting to happen at every proxy between here and the caller, so `run`
//! spawns the work and returns the run's id immediately. Progress goes to the
//! event stream, and the outcome to `job_run`.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, State};
use axum::Json;
use rssa_core::bus::Event;
use rssa_core::plugin::{JobCtx, PluginConfig, PluginKind, ProgressSink};
use rssa_store::repo::JobStatus;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub struct JobView {
    pub name: String,
    pub description: String,
    pub params: Vec<ParamView>,
}

#[derive(Debug, Serialize)]
pub struct ParamView {
    pub name: String,
    pub description: String,
    pub required: bool,
    /// The regex a value must match in full, when the job declares one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

/// Every job this binary can run.
pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Vec<JobView>>> {
    let mut out = Vec::new();
    for meta in state.engine.registry.describe() {
        if meta.kind != PluginKind::Job {
            continue;
        }
        let params = state
            .engine
            .registry
            .job_params(meta.name)
            .unwrap_or(&[])
            .iter()
            .map(|p| ParamView {
                name: p.name.to_string(),
                description: p.description.to_string(),
                required: p.required,
                pattern: p.pattern.map(str::to_string),
            })
            .collect();
        out.push(JobView {
            name: meta.name.to_string(),
            description: meta.description.to_string(),
            params,
        });
    }
    Ok(Json(out))
}

#[derive(Debug, Default, Deserialize)]
pub struct RunRequest {
    #[serde(default)]
    pub args: BTreeMap<String, String>,
    /// Wait for the job instead of returning as soon as it starts.
    ///
    /// For the short ones, and for a CLI that wants to print the outcome.
    /// Anything that might take minutes should not use it — see the module
    /// header.
    #[serde(default)]
    pub wait: bool,
}

#[derive(Debug, Serialize)]
pub struct RunResponse {
    pub job: String,
    /// The `job_run` record, so a caller can come back and ask how it went.
    pub run: String,
    pub started: bool,
    /// Present only when `wait` was set and the job finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<rssa_core::plugin::JobOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub async fn run(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(request): Json<RunRequest>,
) -> ApiResult<Json<RunResponse>> {
    if !state.engine.registry.has_job(&name) {
        return Err(ApiError::not_found(format!("no job called `{name}`")));
    }

    let declared = state.engine.registry.job_params(&name).unwrap_or(&[]);
    validate(&request.args, declared).map_err(ApiError::bad_request)?;

    let job = state
        .engine
        .registry
        .job(&name, &PluginConfig::default())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    // Recorded before it starts, so a job that never returns still leaves a
    // row saying it was asked for. `abandon_open` closes those at the next
    // start, which is the only moment nothing can be running.
    let record = state
        .engine
        .store
        .job_runs()
        .start(&name, &request.args)
        .await?;

    // Progress goes to the event stream, which is where every other live
    // signal in this daemon already goes — so the TUI and `rssa run --wait`
    // both see a long job move without either learning a second mechanism.
    //
    // A forwarding task rather than a direct call, because `JobCtx::progress`
    // is sync and deliberately non-blocking: a job reporting every page must
    // not be slowed by anything downstream. The channel absorbs bursts and
    // drops the rest.
    let (progress_tx, mut progress_rx) =
        tokio::sync::mpsc::channel::<rssa_core::plugin::Progress>(64);
    {
        let events = state.engine.events.clone();
        let job = name.clone();
        let run = record.clone();
        tokio::spawn(async move {
            while let Some(p) = progress_rx.recv().await {
                events.publish(Event::JobProgress {
                    run: run.clone(),
                    job: job.clone(),
                    done: p.done,
                    total: p.total,
                    note: p.note,
                    at: p.at,
                });
            }
        });
    }

    let ctx = JobCtx {
        args: request.args,
        http: state.engine.http.clone(),
        // The daemon's shutdown token, so a job stops when the process is
        // asked to. A job that ignored it would hold shutdown open for as long
        // as it felt like running.
        cancel: state.engine.cancel_token(),
        reporter: ProgressSink::new(progress_tx),
    };

    if request.wait {
        let result = job.run(&ctx).await;
        let store = state.engine.store.clone();
        return match result {
            Ok(outcome) => {
                let _ = store
                    .job_runs()
                    .finish(&record, JobStatus::Ok, Some(&outcome), None)
                    .await;
                state.engine.events.publish(Event::JobFinished {
                    run: record.clone(),
                    job: name.clone(),
                    status: JobStatus::Ok.as_str().to_string(),
                    summary: Some(outcome.summary.clone()),
                    error: None,
                    at: chrono::Utc::now(),
                });
                Ok(Json(RunResponse {
                    job: name,
                    run: record,
                    started: true,
                    outcome: Some(outcome),
                    error: None,
                }))
            }
            Err(e) => {
                let _ = store
                    .job_runs()
                    .finish(&record, JobStatus::Failed, None, Some(e.to_string()))
                    .await;
                state.engine.events.publish(Event::JobFinished {
                    run: record.clone(),
                    job: name.clone(),
                    status: JobStatus::Failed.as_str().to_string(),
                    summary: None,
                    error: Some(e.to_string()),
                    at: chrono::Utc::now(),
                });
                Ok(Json(RunResponse {
                    job: name,
                    run: record,
                    started: true,
                    outcome: None,
                    error: Some(e.to_string()),
                }))
            }
        };
    }

    let spawned = name.clone();
    let store = state.engine.store.clone();
    let events = state.engine.events.clone();
    let id = record.clone();
    tokio::spawn(async move {
        match job.run(&ctx).await {
            Ok(outcome) => {
                tracing::info!(job = %spawned, "{}", outcome.summary);
                let _ = store
                    .job_runs()
                    .finish(&id, JobStatus::Ok, Some(&outcome), None)
                    .await;
                events.publish(Event::JobFinished {
                    run: id.clone(),
                    job: spawned.clone(),
                    status: JobStatus::Ok.as_str().to_string(),
                    summary: Some(outcome.summary),
                    error: None,
                    at: chrono::Utc::now(),
                });
            }
            Err(e) => {
                tracing::warn!(job = %spawned, "job failed: {e}");
                let _ = store
                    .job_runs()
                    .finish(&id, JobStatus::Failed, None, Some(e.to_string()))
                    .await;
                events.publish(Event::JobFinished {
                    run: id.clone(),
                    job: spawned.clone(),
                    status: JobStatus::Failed.as_str().to_string(),
                    summary: None,
                    error: Some(e.to_string()),
                    at: chrono::Utc::now(),
                });
            }
        }
    });

    Ok(Json(RunResponse {
        job: name,
        run: record,
        started: true,
        outcome: None,
        error: None,
    }))
}

/// Check a caller's arguments against what the job declares.
///
/// Unknown keys are refused rather than dropped: a caller who writes `dpeth`
/// has made a mistake, and silently running with the default is the version of
/// that mistake nobody notices until the results are wrong.
fn validate(
    args: &BTreeMap<String, String>,
    declared: &[rssa_core::plugin::JobParam],
) -> Result<(), String> {
    for key in args.keys() {
        if !declared.iter().any(|p| p.name == key) {
            let known: Vec<&str> = declared.iter().map(|p| p.name).collect();
            return Err(if known.is_empty() {
                format!("`{key}` is not accepted; this job takes no arguments")
            } else {
                format!("`{key}` is not accepted. Accepted: {}", known.join(", "))
            });
        }
    }

    for param in declared {
        match args.get(param.name) {
            None if param.required => return Err(format!("`{}` is required", param.name)),
            None => {}
            Some(value) => {
                if let Some(pattern) = param.pattern {
                    // Anchored, so a pattern matching part of a value does not
                    // accept the whole of it — `^\d+$` written as `\d` would
                    // otherwise pass `12; rm -rf /`.
                    let anchored = format!("^(?:{pattern})$");
                    let re = regex::Regex::new(&anchored)
                        .map_err(|e| format!("`{}` has an unusable pattern: {e}", param.name))?;
                    if !re.is_match(value) {
                        return Err(format!("`{}` does not match {pattern}", param.name));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Recent invocations, newest first.
pub async fn runs(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Vec<RunView>>> {
    let runs = state
        .engine
        .store
        .job_runs()
        .recent(Some(&name), 50)
        .await?;
    Ok(Json(runs.into_iter().map(RunView::from).collect()))
}

#[derive(Debug, Serialize)]
pub struct RunView {
    pub id: String,
    pub job: String,
    pub status: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub detail: BTreeMap<String, serde_json::Value>,
}

impl From<rssa_store::repo::JobRun> for RunView {
    fn from(r: rssa_store::repo::JobRun) -> Self {
        Self {
            id: r.id,
            job: r.job,
            status: r.status.as_str().to_string(),
            started_at: r.started_at,
            finished_at: r.finished_at,
            summary: r.summary,
            error: r.error,
            detail: r.detail,
        }
    }
}
