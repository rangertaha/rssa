-- A subscription has a life before it is sent.
--
-- The feed downloader is what discovers a hub — it already has the document and
-- the response headers — but the download lane must not then POST a subscribe
-- request to a third party. That is exactly the coupling the engine is built to
-- avoid: a hub that hangs would hold up a fetch, and the fetch is on the path
-- between a schedule firing and an article being stored.
--
-- So discovery WRITES A ROW and returns. `discovered` means "we know where the
-- hub is and have not asked it anything yet"; the websub task picks those up on
-- its own cadence, sends the subscribe, and moves the row to `pending`. The
-- distinction matters when something goes wrong: `pending` means a hub was
-- asked and has not answered, which is a hub problem, and `discovered` means
-- rssa has not asked, which is ours.
REMOVE INDEX IF EXISTS subscription_state ON subscription;

DEFINE FIELD OVERWRITE state ON subscription TYPE string DEFAULT "discovered"
    ASSERT $value IN ["discovered", "pending", "active", "failed", "disabled"];

DEFINE INDEX IF NOT EXISTS subscription_state ON subscription FIELDS state;

-- When the subscribe request was last sent.
--
-- A hub that never verifies leaves a row in `pending` for ever, and without
-- this there is no way to tell "asked ten seconds ago" from "asked last March".
-- The sweep uses it to give up, and to avoid re-asking a hub every time it runs.
DEFINE FIELD IF NOT EXISTS requested_at ON subscription TYPE option<datetime>;
