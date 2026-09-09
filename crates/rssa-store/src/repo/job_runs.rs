//! What a job did, after whoever asked has gone.
//!
//! A job may take an hour and the request that starts it returns as soon as it
//! is spawned, so without a record "did that job work?" has no answer once the
//! client disconnects — and a progress stream cannot survive a reconnect.
//!
//! Deliberately not the `run` table. A `run` is one fetch of one URI, with a
//! URI to hang off and a backoff curve behind it; a job has neither, and
//! putting both in one table would mean a nullable `uri` on the row that every
//! scheduler query filters by.

use crate::dto::{key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::Result;
use std::collections::BTreeMap;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

/// One invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct JobRun {
    pub id: String,
    pub job: String,
    pub args: BTreeMap<String, String>,
    pub status: JobStatus,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub summary: Option<String>,
    pub detail: BTreeMap<String, serde_json::Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Ok,
    Failed,
    /// The daemon shut down, or a client cancelled it. Distinct from `Failed`
    /// because nothing was wrong with the job.
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => Self::Running,
            "ok" => Self::Ok,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, SurrealValue)]
struct JobRunRow {
    id: RecordId,
    job: String,
    args: surrealdb::types::Value,
    status: String,
    started_at: Datetime,
    finished_at: Option<Datetime>,
    summary: Option<String>,
    detail: surrealdb::types::Value,
    error: Option<String>,
}

pub struct JobRuns<'a> {
    pub(crate) store: &'a Store,
}

impl JobRuns<'_> {
    /// Open a record, returning its id.
    pub async fn start(&self, job: &str, args: &BTreeMap<String, String>) -> Result<String> {
        let mut res = self
            .store
            .db()
            .query("CREATE jrun SET job = $job, args = $args, status = 'running' RETURN id")
            .bind(("job", job.to_string()))
            .bind((
                "args",
                crate::dto::json_to_value(&serde_json::to_value(args).unwrap_or_default()),
            ))
            .await
            .map_err(|e| db_err("opening a job run", e))?;

        #[derive(SurrealValue)]
        struct IdRow {
            id: RecordId,
        }
        let row: Option<IdRow> = res.take(0).map_err(|e| db_err("opening a job run", e))?;
        row.map(|r| key_of(&r.id))
            .ok_or_else(|| rssa_core::Error::store("opening a job run returned no record"))
    }

    /// Close it with what the job produced.
    pub async fn finish(
        &self,
        id: &str,
        status: JobStatus,
        outcome: Option<&rssa_core::plugin::JobOutcome>,
        error: Option<String>,
    ) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) SET
                   status = $status, finished_at = time::now(),
                   summary = $summary, detail = $detail, error = $error",
            )
            .bind(("tb", table::JOB_RUN))
            .bind(("id", id.to_string()))
            .bind(("status", status.as_str().to_string()))
            .bind(("summary", outcome.map(|o| o.summary.clone())))
            // An empty OBJECT, not null. `detail` is `TYPE object` and a
            // failing job has no detail — `serde_json::Value::Null` arrives as
            // SQL `NULL`, which the column refuses, so a job that failed could
            // not record that it failed.
            .bind((
                "detail",
                crate::dto::json_to_value(&match outcome {
                    Some(o) => serde_json::to_value(&o.detail).unwrap_or_default(),
                    None => serde_json::Value::Object(Default::default()),
                }),
            ))
            .bind(("error", error))
            .await
            .map_err(|e| db_err("closing a job run", e))?
            .check()
            .map_err(|e| db_err("closing a job run", e))?;
        Ok(())
    }

    /// Recent invocations, newest first. Optionally for one job.
    pub async fn recent(&self, job: Option<&str>, limit: usize) -> Result<Vec<JobRun>> {
        let sql = match job {
            Some(_) => {
                "SELECT * FROM jrun WHERE job = $job ORDER BY started_at DESC, id DESC LIMIT $limit"
            }
            None => "SELECT * FROM jrun ORDER BY started_at DESC, id DESC LIMIT $limit",
        };
        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("job", job.unwrap_or_default().to_string()))
            .bind(("limit", limit as i64))
            .await
            .map_err(|e| db_err("listing job runs", e))?;
        let rows: Vec<JobRunRow> = res.take(0).map_err(|e| db_err("listing job runs", e))?;
        Ok(rows.into_iter().map(decode).collect())
    }

    /// Close every record still open.
    ///
    /// A job running when the process stops leaves a row saying `running` for
    /// ever, which reads in `rssa job runs` as a job still in flight. Called at
    /// startup, because that is the moment nothing can be running.
    pub async fn abandon_open(&self) -> Result<u64> {
        let mut res = self
            .store
            .db()
            .query(
                "UPDATE jrun SET status = 'cancelled', finished_at = time::now(),
                   error = 'the daemon stopped while this was running'
                 WHERE status = 'running' RETURN id",
            )
            .await
            .map_err(|e| db_err("abandoning open job runs", e))?;

        #[derive(SurrealValue)]
        struct IdRow {
            id: RecordId,
        }
        let rows: Vec<IdRow> = res
            .take(0)
            .map_err(|e| db_err("abandoning open job runs", e))?;
        Ok(rows.len() as u64)
    }
}

fn decode(r: JobRunRow) -> JobRun {
    JobRun {
        id: key_of(&r.id),
        job: r.job,
        args: crate::dto::value_to_string_map(r.args),
        status: JobStatus::parse(&r.status).unwrap_or(JobStatus::Running),
        started_at: r.started_at.into(),
        finished_at: r.finished_at.map(Into::into),
        summary: r.summary,
        detail: crate::dto::value_to_json_map(r.detail),
        error: r.error,
    }
}
