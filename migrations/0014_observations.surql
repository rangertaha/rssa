-- What each URI has actually done, kept after its runs are gone.
--
-- `run` already records everything a revisit model needs — status, how many
-- objects were new, when it started — one row per fetch. And retention deletes
-- it. A model that has to learn "this paper publishes at 06:00 on weekdays"
-- needs a season of history and finds three weeks of it.
--
-- So this is the fold: one row per URI, updated from runs BEFORE the sweep
-- takes them, holding the two things a predictive scheduler asks.
--
-- == Rate: how often does this change?
--
-- The counters, and the distinction between them is the point:
--
--   unchanged  the publisher answered 304. Nothing changed, definitively, at
--              almost no cost.
--   empty_ok   we fetched a whole page and got nothing out of it.
--   yielded    the fetch produced something new.
--
-- A source going quiet because the publisher stopped shows as rising
-- `unchanged`. A source going quiet because OUR RULES BROKE shows as rising
-- `empty_ok`. They are indistinguishable in a single "nothing new" counter,
-- and conflating them means a site redesign is rewarded with a longer polling
-- interval — the failure hides itself, and the more it hides the less often we
-- look. Any predictor reading this table must treat them as opposite evidence.
--
-- == Phase: WHEN does it change?
--
-- `hour_of_week` is 168 counters: how often a fetch starting in that hour
-- produced something new. A morning paper has two spikes on five days; a wire
-- service is flat. Interval alone cannot express that, and "the best time to
-- crawl" is mostly this.
--
-- 168 integers per URI, permanent and bounded — against one row per fetch per
-- URI for ever, which is what keeping the runs would cost.
--
-- == folded_through
--
-- The watermark. The fold is idempotent because it only reads runs started
-- after this, and advances it to the newest it folded. Without it a job that
-- runs twice counts every run twice, and a counter that silently doubles is
-- worse than no counter: it looks like a source that suddenly got busy.

DEFINE TABLE IF NOT EXISTS observation SCHEMAFULL;

DEFINE FIELD IF NOT EXISTS uri            ON observation TYPE record<uri>;

DEFINE FIELD IF NOT EXISTS fetches        ON observation TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS unchanged      ON observation TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS yielded        ON observation TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS empty_ok       ON observation TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS failed         ON observation TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS objects_new    ON observation TYPE int DEFAULT 0;

DEFINE FIELD IF NOT EXISTS first_seen     ON observation TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS last_yield     ON observation TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS folded_through ON observation TYPE option<datetime>;

-- Sunday 00:00 is index 0, through Saturday 23:00 at 167. UTC, so a source is
-- profiled in one timezone rather than drifting across daylight saving.
DEFINE FIELD IF NOT EXISTS hour_of_week   ON observation TYPE array<int> DEFAULT [];

DEFINE INDEX IF NOT EXISTS observation_uri ON observation FIELDS uri UNIQUE;
