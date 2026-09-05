-- rssa initial schema.
--
-- The shape follows the architecture diagram: a `domain` owns a tree of
-- `source` records (the DOMAIN -> URI -> URI chain, via `source.parent`), each
-- source produces `item` records, and every fetch is recorded as a `run`.

-- ---------------------------------------------------------------- analyzers

DEFINE ANALYZER IF NOT EXISTS rssa_en
    TOKENIZERS class
    FILTERS lowercase, snowball(english);

-- ------------------------------------------------------------------ domain

DEFINE TABLE IF NOT EXISTS domain SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS host       ON domain TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS title      ON domain TYPE option<string>;
DEFINE FIELD IF NOT EXISTS enabled    ON domain TYPE bool DEFAULT true;
DEFINE FIELD IF NOT EXISTS tags       ON domain TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS created_at ON domain TYPE datetime DEFAULT time::now();

DEFINE INDEX IF NOT EXISTS domain_host ON domain FIELDS host UNIQUE;

-- ------------------------------------------------------------------ source
-- One URI, fetched on a schedule by one or more downloaders.

DEFINE TABLE IF NOT EXISTS source SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS domain        ON source TYPE record<domain>;
DEFINE FIELD IF NOT EXISTS parent        ON source TYPE option<record<source>>;
DEFINE FIELD IF NOT EXISTS url           ON source TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS title         ON source TYPE option<string>;
-- Names of downloader plugins. More than one means their results are merged.
DEFINE FIELD IF NOT EXISTS downloaders   ON source TYPE array<string> DEFAULT [];
-- Cron expressions or @macros; a repeatable -s on the CLI lands here.
DEFINE FIELD IF NOT EXISTS schedules     ON source TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS config        ON source TYPE object FLEXIBLE DEFAULT {};
-- How to pull fields out of this source's documents; see `ExtractRule`.
DEFINE FIELD IF NOT EXISTS extract_rules ON source TYPE array<object> FLEXIBLE DEFAULT [];
DEFINE FIELD IF NOT EXISTS enabled       ON source TYPE bool DEFAULT true;
DEFINE FIELD IF NOT EXISTS status        ON source TYPE string DEFAULT "new";
DEFINE FIELD IF NOT EXISTS etag          ON source TYPE option<string>;
DEFINE FIELD IF NOT EXISTS last_modified ON source TYPE option<string>;
DEFINE FIELD IF NOT EXISTS last_run      ON source TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS next_run      ON source TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS last_error    ON source TYPE option<string>;
DEFINE FIELD IF NOT EXISTS failure_count ON source TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS backoff_until ON source TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS item_count    ON source TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS created_at    ON source TYPE datetime DEFAULT time::now();
DEFINE FIELD IF NOT EXISTS updated_at    ON source TYPE datetime DEFAULT time::now();

-- A URL identifies a source; `rssa feed update <url>` relies on this.
DEFINE INDEX IF NOT EXISTS source_url    ON source FIELDS url UNIQUE;
DEFINE INDEX IF NOT EXISTS source_domain ON source FIELDS domain;
DEFINE INDEX IF NOT EXISTS source_parent ON source FIELDS parent;
DEFINE INDEX IF NOT EXISTS source_status ON source FIELDS status;

-- ------------------------------------------------------------------- topic

DEFINE TABLE IF NOT EXISTS topic SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS name       ON topic TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS slug        ON topic TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS description ON topic TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at ON topic TYPE datetime DEFAULT time::now();

DEFINE INDEX IF NOT EXISTS topic_slug ON topic FIELDS slug UNIQUE;
DEFINE INDEX IF NOT EXISTS topic_name ON topic FIELDS name UNIQUE;

-- -------------------------------------------------------------------- item

DEFINE TABLE IF NOT EXISTS item SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS source       ON item TYPE record<source>;
DEFINE FIELD IF NOT EXISTS domain       ON item TYPE record<domain>;
DEFINE FIELD IF NOT EXISTS url          ON item TYPE string;
DEFINE FIELD IF NOT EXISTS guid         ON item TYPE option<string>;
-- Stable content hash. The unique index below is what makes deduplication and
-- cross-downloader merging correct rather than best-effort.
DEFINE FIELD IF NOT EXISTS fingerprint  ON item TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS title        ON item TYPE string;
DEFINE FIELD IF NOT EXISTS summary      ON item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS content      ON item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS author       ON item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS lang         ON item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS published_at ON item TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS fetched_at   ON item TYPE datetime DEFAULT time::now();
DEFINE FIELD IF NOT EXISTS categories   ON item TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS topics       ON item TYPE array<record<topic>> DEFAULT [];
DEFINE FIELD IF NOT EXISTS media        ON item TYPE array<object> FLEXIBLE DEFAULT [];
-- Which downloaders contributed, after the merge.
DEFINE FIELD IF NOT EXISTS provenance   ON item TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS read         ON item TYPE bool DEFAULT false;
DEFINE FIELD IF NOT EXISTS starred      ON item TYPE bool DEFAULT false;
DEFINE FIELD IF NOT EXISTS extra        ON item TYPE object FLEXIBLE DEFAULT {};

DEFINE INDEX IF NOT EXISTS item_fingerprint ON item FIELDS fingerprint UNIQUE;
DEFINE INDEX IF NOT EXISTS item_source_pub  ON item FIELDS source, published_at;
DEFINE INDEX IF NOT EXISTS item_fetched     ON item FIELDS fetched_at;
DEFINE INDEX IF NOT EXISTS item_topics      ON item FIELDS topics;

-- Full-text search, backing `rssa search`. A FULLTEXT index covers exactly one
-- column, so title and summary get one each and the query sums their scores.
-- Content is deliberately not indexed: whole article bodies multiply the index
-- size, and title+summary answers the query well. See docs/data-model.md.
DEFINE INDEX IF NOT EXISTS item_search_title ON item
    FIELDS title
    FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;
DEFINE INDEX IF NOT EXISTS item_search_summary ON item
    FIELDS summary
    FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;

-- --------------------------------------------------------------------- run

DEFINE TABLE IF NOT EXISTS run SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS source      ON run TYPE record<source>;
DEFINE FIELD IF NOT EXISTS trigger     ON run TYPE string;
DEFINE FIELD IF NOT EXISTS started_at  ON run TYPE datetime DEFAULT time::now();
DEFINE FIELD IF NOT EXISTS finished_at ON run TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS status      ON run TYPE string;
DEFINE FIELD IF NOT EXISTS items_found ON run TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS items_new   ON run TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS error       ON run TYPE option<string>;

DEFINE INDEX IF NOT EXISTS run_source_started ON run FIELDS source, started_at;
