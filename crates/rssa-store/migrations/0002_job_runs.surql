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

DEFINE TABLE IF NOT EXISTS jrun SCHEMAFULL;

DEFINE FIELD IF NOT EXISTS job         ON jrun TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS args        ON jrun TYPE object FLEXIBLE DEFAULT {};
DEFINE FIELD IF NOT EXISTS status      ON jrun TYPE string DEFAULT "running";
DEFINE FIELD IF NOT EXISTS started_at  ON jrun TYPE datetime DEFAULT time::now();
DEFINE FIELD IF NOT EXISTS finished_at ON jrun TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS summary     ON jrun TYPE option<string>;
DEFINE FIELD IF NOT EXISTS detail      ON jrun TYPE object FLEXIBLE DEFAULT {};
DEFINE FIELD IF NOT EXISTS error       ON jrun TYPE option<string>;

DEFINE INDEX IF NOT EXISTS job_run_started ON jrun FIELDS started_at;
DEFINE INDEX IF NOT EXISTS job_run_job     ON jrun FIELDS job, started_at;
