-- What a predictor thinks the best time to crawl this URI is.
--
-- Separate from `schedules`, deliberately. `schedules` is what the OPERATOR
-- asked for; this is what the `optimise-schedule` job worked out from history.
-- Writing the learned value into `schedules` would destroy the operator's
-- expression, and turning prediction off would then mean restoring config from
-- memory rather than clearing a column.
--
-- The planner prefers this when it is set, so the two never both fire — a URI
-- polled on the operator's cron AND a learned interval would be polled twice.
--
-- `learned_at` is what makes it inspectable: a schedule computed six months ago
-- from a site that has since been redesigned is worse than none, and without a
-- date nothing can say so.

DEFINE FIELD IF NOT EXISTS learned_schedule ON uri TYPE option<string>;
DEFINE FIELD IF NOT EXISTS learned_at       ON uri TYPE option<datetime>;
-- Why the job chose it, in one line, for a person asking why a feed is polled
-- every four hours.
DEFINE FIELD IF NOT EXISTS learned_reason   ON uri TYPE option<string>;
