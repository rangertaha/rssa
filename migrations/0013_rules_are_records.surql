-- RULES become records, so the model reads DOMAIN -> URI -> RULES.
--
-- A rule was a JSON object inside `uri.extract_rules`, an
-- `array<object> FLEXIBLE`. That worked and it hid the third node of the model:
--
--     DOMAIN            URI                    RULES
--     example.com  ──>  /feed.xml         ──>  <rule>…
--                  ──>  /sports/
--                  ──>  /politics/        ──>  <rule>… <rule>…
--
-- A domain has many URIs and a URI has many rules, and only the first of those
-- was a relation anything could query. Concretely, as an embedded array:
--
--   * A rule had no identity, so nothing could address one. "Change the
--     priority of this rule" was read-modify-write of the whole array, and two
--     agents doing it at once lost one of the edits with no conflict.
--   * `array<object> FLEXIBLE` is unvalidated by construction — a rule with a
--     misspelled field name stored fine and did nothing.
--   * "Which rules target `author` across every source?" and "how many sources
--     have no rules?" were not queries. They were a full scan and a JSON walk.
--
-- `kind`, not `type`: `type::` is SurrealQL's function namespace and every
-- query in this crate already writes `type::record(...)`.
--
-- `parent` flattens the tree. A rule with children narrows the document and its
-- children run against what it matched, so the nesting is real and has to
-- survive. A self-reference is how a tree becomes rows without a second table.

DEFINE TABLE IF NOT EXISTS rule SCHEMAFULL;

DEFINE FIELD IF NOT EXISTS uri        ON rule TYPE record<uri>;
-- The rule this one narrows under. NONE is a top-level rule.
DEFINE FIELD IF NOT EXISTS parent     ON rule TYPE option<record<rule>>;
-- Order among siblings. Load-bearing: equal priorities are tried in declaration
-- order, so this is what makes "a rule set that sets no priorities behaves as a
-- plain ordered list" true after a round trip through the database.
DEFINE FIELD IF NOT EXISTS position   ON rule TYPE int;

-- The property to assign. NONE on a rule that only narrows.
DEFINE FIELD IF NOT EXISTS field      ON rule TYPE option<string>;
DEFINE FIELD IF NOT EXISTS kind       ON rule TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS value      ON rule TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS priority   ON rule TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS validation ON rule TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at ON rule TYPE datetime DEFAULT time::now();

DEFINE INDEX IF NOT EXISTS rule_uri    ON rule FIELDS uri;
DEFINE INDEX IF NOT EXISTS rule_parent ON rule FIELDS parent;
-- Reading one URI's rules back in order is the hot path: it runs once per job.
DEFINE INDEX IF NOT EXISTS rule_order  ON rule FIELDS uri, position;
-- "Which sources target `author`?" — the question the embedded array could not
-- answer without scanning every source and walking its JSON.
DEFINE INDEX IF NOT EXISTS rule_field  ON rule FIELDS field;
