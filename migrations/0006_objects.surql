-- Objects and links: what the crawl found, as a graph.
--
-- ONE object table, not one per type. Types are created at runtime by agents,
-- so a table per type would mean issuing DEFINE TABLE from an API call —
-- schema generated from user input, outside the migration files every guard
-- test reads. It would also turn every cross-type query into a UNION that
-- silently changes shape whenever somebody declares a new type.
--
-- Instead: a fixed indexed spine, plus a flexible bag for everything else, and
-- a per-type BINDING that says which properties land in which spine column.

DEFINE TABLE IF NOT EXISTS object SCHEMAFULL;

-- What kind of thing this is. Names a type in `entity_type`.
--
-- `kind`, not `type`: `type::` is SurrealQL's function namespace and every
-- query in this crate already writes `type::thing(...)`. A column called `type`
-- makes every WHERE clause an argument with the parser.
DEFINE FIELD IF NOT EXISTS kind ON object TYPE string DEFAULT "article";

-- The object's natural identity, unique across the whole table.
--
-- NOT `option<string>`: a UNIQUE index treats two NONEs as a collision, so the
-- second keyless object would be refused for colliding with the first. Every
-- object has a key. An article's is a content fingerprint; anything else
-- derives one from its type's `identity` properties.
DEFINE FIELD IF NOT EXISTS key ON object TYPE string ASSERT $value != "";

DEFINE FIELD IF NOT EXISTS source     ON object TYPE record<source>;
DEFINE FIELD IF NOT EXISTS domain     ON object TYPE record<domain>;
DEFINE FIELD IF NOT EXISTS fetched_at ON object TYPE datetime DEFAULT time::now();
-- Which downloaders contributed, after the merge.
DEFINE FIELD IF NOT EXISTS provenance ON object TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS read       ON object TYPE bool DEFAULT false;
DEFINE FIELD IF NOT EXISTS starred    ON object TYPE bool DEFAULT false;

-- ------------------------------------------------------- the bindable spine
-- THIS IS THE CLOSED SET. `Column` in crates/rssa-core/src/entity.rs mirrors
-- it, and crates/rssa-core/tests/catalog_bindings_are_real.rs fails the build
-- if the two ever disagree. A property bound to a column with no DEFINE FIELD
-- here would be dropped in silence by SCHEMAFULL — which is exactly how
-- `source.weight` came to be a field that existed in Rust and nowhere else.

DEFINE FIELD IF NOT EXISTS title        ON object TYPE string DEFAULT "";
DEFINE FIELD IF NOT EXISTS summary      ON object TYPE option<string>;
DEFINE FIELD IF NOT EXISTS content      ON object TYPE option<string>;
DEFINE FIELD IF NOT EXISTS author       ON object TYPE option<string>;
DEFINE FIELD IF NOT EXISTS url          ON object TYPE string DEFAULT "";
DEFINE FIELD IF NOT EXISTS lang         ON object TYPE option<string>;
DEFINE FIELD IF NOT EXISTS published_at ON object TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS categories   ON object TYPE array<string> DEFAULT [];

-- Every declared property WITHOUT a column binding. One field covers every type
-- present and future, which is what makes declaring a type a write rather than
-- a migration.
DEFINE FIELD IF NOT EXISTS properties ON object TYPE object FLEXIBLE DEFAULT {};

-- Which rule wrote each property: { "author": { ruleset, rule, weight } }.
--
-- Recorded at write time because it cannot be recovered later. "The author is
-- wrong" is only actionable if it resolves to a selector, and the alternative —
-- adding this once objects exist — means rewriting every row. Flagging a bad
-- extraction is deferred work; the evidence it will need is not.
DEFINE FIELD IF NOT EXISTS property_source ON object TYPE object FLEXIBLE DEFAULT {};

-- Untyped plugin scratch. Distinct from `properties`, which is the declared and
-- validated surface: merging them would mean either validating scratch or not
-- validating properties.
DEFINE FIELD IF NOT EXISTS extra ON object TYPE object FLEXIBLE DEFAULT {};

DEFINE INDEX IF NOT EXISTS object_key        ON object FIELDS key UNIQUE;
DEFINE INDEX IF NOT EXISTS object_kind       ON object FIELDS kind;
DEFINE INDEX IF NOT EXISTS object_source_pub ON object FIELDS source, published_at;
DEFINE INDEX IF NOT EXISTS object_fetched    ON object FIELDS fetched_at;

-- A person's `full_name` binds to `title` and a `bio` to `summary`, so a type
-- that did not exist when these were written is searchable through them with no
-- new DEFINE. That is the whole point of the binding design.
DEFINE INDEX IF NOT EXISTS object_search_title ON object
    FIELDS title FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;
DEFINE INDEX IF NOT EXISTS object_search_summary ON object
    FIELDS summary FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;

-- --------------------------------------------------------------------- link
-- ONE edge table for every relationship between objects. A relationship's name
-- and its permitted endpoints come from `relation_type`, which is data — so a
-- table per relationship would be DDL generated from data, with IN/OUT lists
-- that grow every time somebody declares a type.
--
-- A native RELATION, so `SELECT ->link->object FROM $article` is a traversal
-- rather than a join written by hand.

DEFINE TABLE IF NOT EXISTS link TYPE RELATION IN object OUT object SCHEMAFULL;

DEFINE FIELD IF NOT EXISTS kind       ON link TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS properties ON link TYPE object FLEXIBLE DEFAULT {};
DEFINE FIELD IF NOT EXISTS created_at ON link TYPE datetime DEFAULT time::now();

-- The same edge asserted twice is one edge. Re-running an extractor over the
-- same article is the expected case, not an error, and the database is the only
-- thing that can settle two concurrent runs claiming it at once.
DEFINE INDEX IF NOT EXISTS link_edge ON link FIELDS in, out, kind UNIQUE;
DEFINE INDEX IF NOT EXISTS link_kind ON link FIELDS kind;

-- ------------------------------------------------------------------- tagged
-- Topics are a curated vocabulary rather than something the crawl finds, so
-- `topic` stays its own table and is not an object type. That makes tagging an
-- object -> topic edge, which `link` cannot hold: it is declared IN object OUT
-- object. Its own relation table, then, rather than loosening `link`.

DEFINE TABLE IF NOT EXISTS tagged TYPE RELATION IN object OUT topic SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS created_at ON tagged TYPE datetime DEFAULT time::now();
-- Set when a rule assigned this tag from the site's own section markup, rather
-- than a person choosing it.
DEFINE FIELD IF NOT EXISTS automatic  ON tagged TYPE bool DEFAULT false;

DEFINE INDEX IF NOT EXISTS tagged_edge ON tagged FIELDS in, out UNIQUE;
