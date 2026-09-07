-- An index for retention's run sweep.
--
-- `DELETE run WHERE started_at < $cutoff` runs on a timer, and run retention is
-- ON by default. `run_source_started` is `(source, started_at)`, so `started_at`
-- is not its leading column and the planner cannot use it for this predicate:
-- every sweep scanned the whole `run` table, including rows nowhere near the
-- cutoff. The `item` table has had exactly this index for the equivalent
-- predicate since the beginning; `run` did not.
DEFINE INDEX IF NOT EXISTS run_started ON run FIELDS started_at;
