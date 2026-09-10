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
| **Infrastructure** | `domain`, `uri`, `rule`, `run`, `topic` | What rssa crawls, how to read it, and how it went |
| **Events** | `event` | What crawls collected, as the feeds said it — one row per story, keyed like the object it became |
| **The graph** | `objtype`, `prop`, `reltype`, `object`, `found`, `link`, `tagged`, `located_in` | What it found, and where |
| **Classification** | `mapping`, `classifier` | How values came to mean objects — the review queue, the training set, the models. See [classifier.md](classifier.md) |

The first half is the crawl surface, and it reads as a chain:

```text
DOMAIN            URI                    RULES
example.com  ──>  /feed.xml         ──>  <rule>…
             ──>  /sports/
             ──>  /politics/        ──>  <rule>… <rule>…
```

A domain has many URIs — feeds and pages alike, differing only in the downloader
that reads them — and a URI has many rules. All three are tables, so all three
are queryable; the rules were a JSON array on the URI until the third node was
made real.

Only the second half is typed by the catalog, and it is the only half that
holds what a crawl found. There is no `item` table: an article is an `object` of
kind `article`, its properties are whatever the catalog says an article has, and
its topics are `tagged` edges.

The two halves meet at one edge, `uri -found-> object`, and **only** there. An
object carries no URI and no domain of its own, because it is not specific to
a website: the same story is carried by a publisher's main feed and its section
feed, the same person is named in bylines on three sites, and a column on the
object could hold one of those and lose the rest. One `found` edge per URI
whose crawl reached the object holds them all.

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
**`rule`** — where a URI's fields really are, when the feed puts them inside
HTML. A field, a kind (`css`, `xpath`, `regex`, `attr`, `jsonld`), a value and a
priority. `parent` flattens the tree: a rule with children narrows the document
and its children run against what it matched. `position` orders siblings, and it
is load-bearing rather than cosmetic — equal priorities are tried in declaration
order, which is what makes "a rule set that sets no priorities behaves as a
plain ordered list" still true after a round trip. Applied by the
[`fields` stage](pipeline.md); edited with `rssa feed rules`.

> These were a JSON array on the URI (`extract_rules`, an `array<object>
> FLEXIBLE`). That worked, and it hid the third node of the model. A rule had no
> identity, so "change this rule's priority" was read-modify-write of the whole
> array — two agents doing it at once lost one edit with no conflict and no
> error. `array<object> FLEXIBLE` is unvalidated by construction, so a rule with
> a misspelled field name stored fine and did nothing. And "which sources target
> `author`?" was a full scan and a JSON walk rather than an index.
>
> `Uri.extract_rules` is still the assembled tree in Rust, so every reader is
> unchanged; only where it comes from moved. One query attaches rules for a
> whole result set, because `list()` is how the scheduler loads every source at
> startup.

**`topic`** — a tag: a name, a slug and a description. Nothing derives one;
objects carry topics because someone put them there. The count of objects
carrying a topic is computed from the `tagged` edges on every read rather than
kept as a column, so it cannot drift and no writer has to remember it.

**`run`** — one fetch, with its outcome and counts. What `rssa feed runs` shows.
`run_started` on `started_at` is what retention's sweep uses; without it every
sweep scanned the whole table, and the sweep is on by default.

## The entity graph

**`objtype`, `prop`, `reltype`** — the catalog: what an `article`
or a `person` *is*, and which of them may be connected. Definitions live in the
database rather than a config file so an agent can declare a type over the API
with the same idiom it uses to write the rules that fill it. There is one way
to change them, `Store::write_catalog`, which validates, writes and refreshes
the in-memory snapshot every later write is checked against — three steps
each writer used to have to remember, and one forgot the third. Properties are
**ordered** (`order`), because that order is what the rules pane lists, an
object renders, and the first of which is the type's identity. A property also carries a
`label`, a `plural`, a `description` and an optional `regex`; the pattern is
enforced at the gate, so a value that does not match is refused at
`Catalog::object`, never stored.

A relationship (`reltype`) is **owned by one type and points at one type**:
`reltype.type` is the owner and `reltype.object` the far end, and the name is
unique only within its owner, so `article.mentions_person` and
`article.mentions_place` are two relationships rather than one with a list of
targets. That single far end is what lets a bare string in an item resolve to
an object — see `docs/pipeline.md`.

**`object`** — the actual extracted things. One table, not one per type: types
are declared at runtime, so per-type tables would mean issuing `DEFINE TABLE`
from an API call, outside the migration files every guard reads.

Everything a type declares lives in the flexible `properties` column. Beside
it the store fills four **derived** columns, by rule and never by anything a
type says about storage: `name` is the value of the type's first property
(its identity), `text` is every string value joined, `url` is the first
url-kind property, `published_at` the first datetime-kind one. The rules hold
for a type declared tomorrow exactly as for the shipped ones, so a new type is
searchable and listable through the indexes that already exist, and adding one
is never a schema change.
[`derived_columns_are_real.rs`](../crates/rssa-core/tests/derived_columns_are_real.rs)
checks those four columns against the migration.

`property_source` records **which rule wrote each property**, as the rule's
kind and selector (`attr:link[rel="canonical"]@href`). It is written at
extraction time because it cannot be recovered afterwards: "the author is wrong"
is only actionable if it resolves to a selector.

`key` is unique across the table and is *not* `option<string>` — a UNIQUE index
treats two `NONE`s as a collision, so the second keyless object would be refused
for colliding with the first. Every object has a key.

The column is `kind`, not `type`, because `type::` is SurrealQL's function
namespace and every query here already writes `type::thing(...)`.

**`event`** — what a crawl collected, as the feed said it: `url`, `title`,
`summary`, `published`, and when it was `collected`, `created` and `updated`.
One row per story, keyed by the item key — the same key `object.key` carries
— so the object an event became is a lookup, never a link a deletion has to
clear. A story seen again is the same row with `collected` moved on. The
title, summary, url and date are read off the item by the same rules the
object's derived columns use (`rssa_core::derive`), never by property name.
Pruned with the objects; gone with the URI.

**`found`** — `uri -> object`: where an object was found, one edge per URI
whose crawl reached it, with `first_seen` and `last_seen`. The store exporter
writes it for every object a run stores or merges into; promotion writes it
for the person or organization a byline became, from the article's URI.

A URI's `object_count` is the number of these edges, computed per read. It
was a column once, raised on the fetch path by what a run created, raised on
the import path by what an import carried, and lowered by retention by what a
URI found — three writers that had to agree on what the number meant, and did
not. One definition, computed where it is read, cannot drift.

Three things hang off it. The **per-feed listing** (`?feed=`) is a walk of
its `(in, first_seen)` index — what this URI found, most recently found first
— rather than a filter over the object table. **Deduplication** asks which
URIs found a key, so the same feed repeating itself is dropped while a second
URI contributing to the same object goes through. And a **URI's deletion**
follows it: an object the URI alone found goes with it, one another URI also
found stays, and a person named on two sites survives the deletion of one.
Before the edge, that last case had to be guessed at — promoted people were
never deleted, for fear of taking somebody else's byline — and the ones nobody
else had were left for a sweep that did not exist.

**`link`** — one native `RELATION` table for object-to-object edges. A
relationship's name and its two endpoints (`reltype.type` and
`reltype.object`) come from `reltype`, which is data, so a table per
relationship would be DDL generated from data.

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

### Promotion: the properties that are really objects

An article arrives with `author = "Paul Adams"`. That is a string in a column,
and a string is not in the graph — "everything by Paul Adams" is a text search,
and the same byline on a second article is an unrelated string that happens to
match. **Promotion** turns it into a `person` object and an `authored_by` edge,
and reaches the *same* person object both times, because the key comes from the
name.

It is declared on the relationship, by `reltype.from_property`:

| Relationship | From | Into | Key from |
|---|---|---|---|
| `authored_by` | `article.author` | `person` | `person`'s first property, `full_name` |
| `published_by` | `article.publisher` | `organization` | `organization`'s first property, `name` |

That one field is the whole declaration. There is no table in the pipeline to
keep in step — which is the point, because a table is how you get a relationship
nothing ever builds with nothing to say so. Declaring a promoting relationship
over the API gets promotion for it, with no release.

A type's **identity is its first property** — there is no separate list to
keep in step with the properties, and the order the type declares is the
declaration. `Catalog::validate` enforces what promotion needs: the far type
declares a property, and its first one holds text.

**Where it runs, and why not in a pipeline stage.** `link` is `ENFORCED`, so
both endpoints must already be rows. The article becomes a row in the store
exporter, at the end of the lane, and not a moment earlier; a stage could only
record an intention for something later to carry out. So it runs from the
exporter, on the id that insert returned, through `Objects` and `Links` like
everything else — `TypedObject` and `ValidEdge` stay the only way in.

It is allowed on the crawl's budget because its worst case is statable: one
`CREATE` and one `RELATE` per promoting relationship per object, no network and
no model call. Contrast `mentions_person`, which comes out of the article's
text and is therefore a **job**, never something the engine waits on.

**What it will not do.** It does not *merge*: two spellings of one byline stay
two people, and `same_as` (one per kind: `person.same_as` and so on) exists
for claiming they are one, with a confidence and an asserter, reversibly. And it does not *split*: `"Josh Baker, Sara
Obeidat"` becomes one person with a comma in their name, because rssa was given
one string and cannot know whether that comma separates two people or sits
inside one name — splitting on punctuation invents people.

## Filters are written, not guarded

A query names only the conditions the caller gave. `Objects::list` and
`Objects::search` used to be one fixed statement with `($param = NONE OR …)`
guards, which reads beautifully and cannot use an index: SurrealDB considers
indexes only when every conjunct is ANDed, and each of those guards is an OR.
So `?feed=<id>&limit=50` — the TUI's object view, on a timer — read every row in
the table, bodies and all, sorted the lot in memory and returned fifty, with
`object_uri_pub` sitting unused; and `rssa search` never let the FULLTEXT
indexes drive the scan, using them only to test each row it had already read.

If you add a filter, add its clause to the `WHERE` the same way, and check that
the index you expect to serve it exists below. Nothing about a *result* says
whether it worked — an unindexed query returns exactly the right rows and only
gets slower — so
[`queries_use_their_indexes.rs`](../crates/rssa-store/tests/queries_use_their_indexes.rs)
asserts on the plan `Store::explain` reports.

## The two indexes that carry the weight

```sql
DEFINE INDEX uri_url    ON uri    FIELDS url UNIQUE;
DEFINE INDEX object_key ON object FIELDS key UNIQUE;
```

`uri_url` is why every `rssa feed` verb can address a feed by its URL rather
than by an id nobody wants to type, and why tracking the same feed twice is
refused rather than silently duplicated.

`object_key` makes deduplication a **database guarantee** rather than a hope. The
`dedupe` stage is an optimisation on top of it: it avoids doing work that would
be thrown away, but correctness does not depend on it. Two concurrent runs of
one URI race, and only the database can settle that.

## Full-text search

```sql
DEFINE ANALYZER rssa_en TOKENIZERS class FILTERS lowercase, snowball(english);
DEFINE INDEX object_search_name ON object FIELDS name FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;
DEFINE INDEX object_search_text ON object FIELDS text FULLTEXT ANALYZER rssa_en BM25 HIGHLIGHTS;
```

A full-text index covers exactly one column in SurrealDB 3, so the derived
`name` and `text` get one each and `rssa search` sums their BM25 scores — a
hit on the name outranks a hit in the body.

Both are **derived**, which is what makes a round-trip test unable to prove
search works: the properties bag round-trips whether or not the store filled
them. [`objects.rs`](../crates/rssa-store/tests/objects.rs) searches instead,
for a title and for a plain string property no type said anything about.

`text` is capped at two thousand characters per object: enough for a name, a
summary and the head of a body, which is what the query people actually type
finds, without multiplying the index by every article's full length.

## Loosely typed columns

`uri.config`, `object.properties` and `object.extra` are
`FLEXIBLE` objects. Their shape belongs to a plugin, not to the schema, which is
what lets a third-party downloader store whatever it needs without a migration.

These are converted structurally rather than through serde, because SurrealDB's
`Value` derives serde as an externally-tagged enum — a plain JSON object does
not deserialize into it, and doing it through JSON would be lossy anyway.

Two rules keep a flexible column from costing more than the value that broke it:

- **Whole integers wider than `i64` are stored as decimals, never floats.**
  a media enclosure's `length` is a `u64` and comes from `<enclosure length="…">`
  verbatim, so a feed can hand over anything up to `u64::MAX`. A float would
  round it *and* stop it decoding back into the `u64` the model declares.
- **A row that will not decode costs only itself.** Arrays are decoded element
  by element, and an unreadable element is dropped with a warning rather than
  emptying the column — one odd enclosure must not take an object's other
  enclosures with it. This is the same forward-compatibility bargain an unknown
  `status` string gets: degrade the field, keep the record, say so in the log.

## Next

- [Pipeline](pipeline.md) — where object keys come from
- [API](api.md) — how these tables are exposed
