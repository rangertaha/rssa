# Data model

![The rssa data model](diagrams/data-model.svg)

An embedded SurrealDB database, every table `SCHEMAFULL`. The schema lives in
[`migrations/`](../migrations) and is applied at startup; applied versions are
recorded in `_migration`, so a restart is a no-op and an upgrade runs only what
is new.

The tables fall into two halves, and keeping them apart is the clarifying
distinction in the whole model:

| Half | Tables | What it is |
|---|---|---|
| **Infrastructure** | `domain`, `uri`, `run`, `topic` | What rssa crawls, and how it went |
| **The graph** | `entity_type`, `property`, `relation_type`, `object`, `link`, `tagged`, `located_in` | What it found |

Only the second half is typed by the catalog. `item` is still present and is
being replaced by `object`; see [Next](#next).

> **A trap this schema has fallen into three times.** A `SCHEMAFULL` table
> *silently discards* a field it was never told about, so a Rust struct can gain
> a field, compile, lint and pass every test while the database drops it on
> every write. It cost `Uri::weight`, `Domain::weight` and `Domain::lang`. Two
> shapes: no `DEFINE FIELD`, or a column no repository ever writes.
> [`schemafull_fields_are_defined.rs`](../crates/rssa-store/tests/schemafull_fields_are_defined.rs)
> now checks both.

## The tables

**`domain`** — a site. `host` is unique, and includes the port when there is
one, because `example.com:8080` and `example.com` serve different things.

That key is derived in exactly one place, `DomainKey::of` in
[`rssa-store`](../crates/rssa-store/src/repo/domains.rs), and the repository
accepts nothing else. It used to be worked out by hand at each call site, and
the copies disagreed about the port: creating a feed on `host:8099` filed it
under `host` while scanning the same origin filed it under `host:8099`, so one
site became two rows with the totals split between them. Derive the key through
that type, or the same crack reopens.

`enabled` is the site-wide switch. Setting it disables every feed beneath the
domain *and* is stored on the domain itself, so the answer can be read back.

**`uri`** — one URI, fetched on a schedule. Its URL is always something the
scheduler can poll: `Uris::create` takes a `FetchableUrl`, so http(s)-with-a-
host is decided in one place rather than re-checked at each entry point — which
is how a `<link rel="alternate" href="ftp://…">` on a publisher's page once
became a feed that failed on every run for ever. The interesting fields:

- `downloaders[]` — more than one means their results are
  [merged](pipeline.md).
- `schedules[]` — one entry per `-s` flag.
- `parent` — the source this one was discovered on, which is what forms the
  `DOMAIN → URI → URI` chain in the diagram.
- `etag` / `last_modified` — HTTP validators, so the next fetch is conditional.
- `status`, `failure_count`, `backoff_until` — the health machinery the
  [scheduler](scheduler.md) reads.
- `extract_rules[]` — where this URI's fields really are, when the feed puts
  them inside HTML. Each rule is a field, a type (`css`, `xpath`, `regex`) and a
  value, with nested `rules[]` asked of what the parent matched. Applied by the
  [`fields` stage](pipeline.md); edited with `rssa feed rules`.

**`item`** — a story. `fingerprint` is unique; see below.

**`topic`** — a tag: a name, a slug and a description. Nothing derives one; items carry topics because someone put them there.

**`run`** — one fetch, with its outcome and counts. What `rssa feed runs` shows.
`run_started` on `started_at` is what retention's sweep uses; without it every
sweep scanned the whole table, and the sweep is on by default.

## The entity graph

**`entity_type`, `property`, `relation_type`** — the catalog: what an `article`
or a `person` *is*, and which of them may be connected. Definitions live in the
database rather than a config file so an agent can declare a type over the API
with the same idiom it uses to write the rules that fill it. Properties are
**ordered** (`position`), because that order is what the rules pane lists, an
object renders, and an identity key composes in.

**`object`** — the actual extracted things. One table, not one per type: types
are declared at runtime, so per-type tables would mean issuing `DEFINE TABLE`
from an API call, outside the migration files every guard reads.

It has a fixed indexed **spine** (`title`, `summary`, `content`, `author`,
`url`, `lang`, `published_at`, `categories`) plus a flexible `properties` bag,
and a type's property **binds** to one of those columns. That binding is what
lets a brand-new type be searchable through the index that already exists —
`person.full_name` binds to `title`, so it costs no new `DEFINE`.
[`catalog_bindings_are_real.rs`](../crates/rssa-core/tests/catalog_bindings_are_real.rs)
checks the closed `Column` enum against the migrations in both directions.

`property_source` records **which rule wrote each property**. It is written at
extraction time because it cannot be recovered afterwards: "the author is wrong"
is only actionable if it resolves to a selector.

`key` is unique across the table and is *not* `option<string>` — a UNIQUE index
treats two `NONE`s as a collision, so the second keyless object would be refused
for colliding with the first. Every object has a key.

The column is `kind`, not `type`, because `type::` is SurrealQL's function
namespace and every query here already writes `type::thing(...)`.

**`link`** — one native `RELATION` table for object-to-object edges. A
relationship's name and permitted endpoints come from `relation_type`, which is
data, so a table per relationship would be DDL generated from data.

**`tagged`** — `object -> topic`. Its own relation because `topic` is curated
vocabulary rather than something the crawl finds, and `link` is declared
`IN object OUT object`.

**`located_in`** — `domain | uri -> object`, where a site or a page is.
`role` separates `based_in` (where the publisher sits) from `covers` (the ground
it reports on): a local paper is both for one city, a wire service is based in a
capital and covers a continent.

> That an edge's endpoints match its declared types is enforced in **Rust**, by
> `Catalog::edge`, not by the database. SurrealDB can say "an object" because
> objects are one table; it cannot say "an object whose kind is place", because
> kinds are rows.

## Filters are written, not guarded

A query names only the conditions the caller gave. `Items::list` and
`Items::search` used to be one fixed statement with `($param = NONE OR …)`
guards, which reads beautifully and cannot use an index: SurrealDB considers
indexes only when every conjunct is ANDed, and each of those guards is an OR.
So `?feed=<id>&limit=50` — the TUI's item view, on a timer — read every row in
`item`, bodies and all, sorted the lot in memory and returned fifty, with
`item_source_pub` sitting unused; and `rssa search` never let the FULLTEXT
indexes drive the scan, using them only to test each row it had already read.

If you add a filter, add its clause to the `WHERE` the same way, and check that
the index you expect to serve it exists below.

## The two indexes that carry the weight

```sql
DEFINE INDEX source_url    ON source FIELDS url         UNIQUE;
DEFINE INDEX item_fingerprint ON item FIELDS fingerprint UNIQUE;
```

`source_url` is why every `rssa feed` verb can address a feed by its URL rather
than by an id nobody wants to type, and why tracking the same feed twice is
refused rather than silently duplicated.

`item_fingerprint` makes deduplication a **database guarantee** rather than a hope. The
`dedupe` stage is an optimisation on top of it: it avoids doing work that would
be thrown away, but correctness does not depend on it. Two concurrent runs of
one URI race, and only the database can settle that.

## Full-text search

```sql
DEFINE ANALYZER rssa_en TOKENIZERS class FILTERS lowercase, snowball(english);
DEFINE INDEX item_search_title   ON item FIELDS title   FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;
DEFINE INDEX item_search_summary ON item FIELDS summary FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;
```

A full-text index covers exactly one column in SurrealDB 3, so title and summary
get one each and `rssa search` sums their BM25 scores.

Article bodies are deliberately **not** indexed. Whole-body indexing multiplies
the index size for a modest gain in recall, and title plus summary answers the
query people actually type.

## Loosely typed columns

`source.config`, `item.media` and `item.extra` are
`FLEXIBLE` objects. Their shape belongs to a plugin, not to the schema, which is
what lets a third-party downloader store whatever it needs without a migration.

These are converted structurally rather than through serde, because SurrealDB's
`Value` derives serde as an externally-tagged enum — a plain JSON object does
not deserialize into it, and doing it through JSON would be lossy anyway.

Two rules keep a flexible column from costing more than the value that broke it:

- **Whole integers wider than `i64` are stored as decimals, never floats.**
  `item.media[].length` is a `u64` and comes from `<enclosure length="…">`
  verbatim, so a feed can hand over anything up to `u64::MAX`. A float would
  round it *and* stop it decoding back into the `u64` the model declares.
- **A row that will not decode costs only itself.** Arrays are decoded element
  by element, and an unreadable element is dropped with a warning rather than
  emptying the column — one odd enclosure must not take an item's other
  enclosures with it. This is the same forward-compatibility bargain an unknown
  `status` string gets: degrade the field, keep the record, say so in the log.

## Next

- [Pipeline](pipeline.md) — where fingerprints come from
- [API](api.md) — how these tables are exposed
