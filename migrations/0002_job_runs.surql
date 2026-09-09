-- What a job did, after whoever asked has gone.
--
-- A job may take an hour and the request that started it returns immediately,
-- so without this "did that job work?" has no answer once the client
-- disconnects — and streaming alone cannot survive a reconnect.
--
-- `args` is what the caller supplied, already validated against the job's
-- declared parameters. Kept because "the orphan sweep deleted four thousand
-- objects" is a different fact from "the orphan sweep ran", and the difference
-- is `delete=true`.
--
-- `summary` and `detail` are the job's own account of itself, so a reader does
-- not have to know what any particular job means to see what happened.

DEFINE TABLE IF NOT EXISTS job_run SCHEMAFULL;

DEFINE FIELD IF NOT EXISTS job         ON job_run TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS args        ON job_run TYPE object FLEXIBLE DEFAULT {};
DEFINE FIELD IF NOT EXISTS status      ON job_run TYPE string DEFAULT "running";
DEFINE FIELD IF NOT EXISTS started_at  ON job_run TYPE datetime DEFAULT time::now();
DEFINE FIELD IF NOT EXISTS finished_at ON job_run TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS summary     ON job_run TYPE option<string>;
DEFINE FIELD IF NOT EXISTS detail      ON job_run TYPE object FLEXIBLE DEFAULT {};
DEFINE FIELD IF NOT EXISTS error       ON job_run TYPE option<string>;

DEFINE INDEX IF NOT EXISTS job_run_started ON job_run FIELDS started_at;
DEFINE INDEX IF NOT EXISTS job_run_job     ON job_run FIELDS job, started_at;
