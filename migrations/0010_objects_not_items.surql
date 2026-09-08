-- The `item` table goes, and the counters that named it follow.
--
-- An article is an Object of kind `article` now: `object` holds it, the entity
-- catalog says what an article's properties are, and `tagged` carries the
-- topics `item.topics` used to. Nothing reads `item` any more, so it is removed
-- rather than left behind — a SCHEMAFULL table no code touches is exactly the
-- "declared and never consumed" shape this project has spent a lot of effort
-- making unrepresentable, and leaving it would also leave its full-text indexes
-- consuming writes for a table nothing queries.
--
-- There is nothing to preserve out of it. It was never a released schema
-- carrying anybody's data, and the objects the engine now stores are written
-- through the catalog gate — which means a row copied across from `item` would
-- be the one object in the database that had never been validated.
REMOVE TABLE IF EXISTS item;

-- ------------------------------------------------------------- the counters
-- SurrealQL has no RENAME FIELD, so each of these is define, copy, remove.
--
-- They are renamed rather than left alone because a column called `item_count`
-- on a table of URIs that produce objects is a name that has to be explained
-- every time it is read. `rssa feed list` prints it, the TUI sorts on it, and
-- the per-domain totals sum it; all three now say the same word the rest of the
-- system does.

DEFINE FIELD IF NOT EXISTS object_count ON uri TYPE int DEFAULT 0;
UPDATE uri SET object_count = item_count WHERE item_count != NONE;
REMOVE FIELD IF EXISTS item_count ON uri;

DEFINE FIELD IF NOT EXISTS objects_found ON run TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS objects_new   ON run TYPE int DEFAULT 0;
UPDATE run SET objects_found = items_found, objects_new = items_new
    WHERE items_found != NONE;
REMOVE FIELD IF EXISTS items_found ON run;
REMOVE FIELD IF EXISTS items_new   ON run;
