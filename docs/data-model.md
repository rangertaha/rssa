# Data model

![The rssa data model](diagrams/data-model.svg)

An embedded SurrealDB database, every table `SCHEMAFULL`. The schema lives in
[`crates/rssa-store/migrations/`](../crates/rssa-store/migrations) and is applied at startup; applied versions are
recorded in `_migration`, so a restart is a no-op and an upgrade runs only what
is new.

The tables fall into two halves, and keeping them apart is the clarifying
distinction in the whole model:

| Half | Tables | What it is |
|---|---|---|
| **Infrastructure** | `domain`, `uri`, `rule`, `run`, `observation`, `subscription`, `jrun` | What rssa crawls, how to read it, and how it went |
| **Events** | `event` | What crawls collected, as the feeds said it — one row per story, keyed by its URL |

The first half is the crawl surface, and it reads as a chain:

```text
DOMAIN            URI                    RULES
example.com  ──>  /feed.xml         ──>  <rule>…
             ──>  /sports/
             ──>  /politics/        ──>  <rule>… <rule>…
```

A domain has many URIs — feeds and pages alike, differing only in the downloader
that reads them — and a URI has many rules. All three are tables, so all three
are queryable.

The second half is one table. A crawl produces events and nothing else: a
story is a row with a fixed handful of columns and an `extra` bag for
everything the feed, a stage or an extraction rule added. Nothing about an
event is declared anywhere but on the event.

The two halves meet through two record links, `event.uri` and `event.domain`:
which URI most recently collected the story, and which site it came from. That
is the whole join.

> **A trap this schema has fallen into three times.** A `SCHEMAFULL` table
> *silently discards* a field it was never told about, so a Rust struct can gain
> a field, compile, lint and pass every test while the database drops it on
> every write. Two shapes: no `DEFINE FIELD`, or a column no repository ever
> writes.
> [`schemafull_fields_are_defined.rs`](../crates/rssa-store/tests/schemafull_fields_are_defined.rs)
> parses the migrations and checks every row struct against them, both ways.

## The tables

**`domain`** — a site. `host` is unique, and includes the port when there is
one, because `example.com:8080` and `example.com` serve different things.

That key is derived in exactly one place, `DomainKey::of` in
[`rssa-store`](../crates/rssa-store/src/repo/domains.rs), and the repository
accepts nothing else. Worked out by hand at each call site, the copies
disagreed about the port: creating a feed on `host:8099` filed it under `host`
while scanning the same origin filed it under `host:8099`, so one site became
two rows with the totals split between them. Derive the key through that type,
or the same crack reopens.

`enabled` is the site-wide switch. Setting it disables every feed beneath the
domain *and* is stored on the domain itself, so the answer can be read back.
`lang` is the language the site publishes in, as a BCP-47 tag; absent means
unknown, not English. `tags` is free-form (`no-feed` is the one the seed
uses, and `rssa domain list --tag` filters on it). `domain_lang` indexes the
language so a per-language listing is a lookup rather than a scan.

`event_count` is not a column. It is projected on every read —
`array::len((SELECT VALUE id FROM event WHERE domain = $parent.id))` over the
`event_domain` index — because a stored counter has to be raised and lowered
by every writer and they drift; one definition, computed where it is read,
cannot.

**`uri`** — one URI, fetched on a schedule. Its URL is always something the
scheduler can poll: `Uris::create` takes a `FetchableUrl`, so http(s)-with-a-
host is decided in one place rather than re-checked at each entry point — which
is how a `<link rel="alternate" href="ftp://…">` on a publisher's page once
became a feed that failed on every run for ever. The interesting fields:

- `downloaders[]` — more than one means their results are
  [assembled](pipeline.md) into one set of events.
- `schedules[]` — one entry per `-s` flag. `learned_schedule`, `learned_at`
  and `learned_reason` are what the `optimise-schedule` job worked out; kept
  apart from `schedules` so the operator's expression is never overwritten
  and turning prediction off is clearing a field, not restoring config.
- `parent` — the URI this one was discovered on, which is what forms the
  `DOMAIN → URI → URI` chain in the diagram.
- `etag` / `last_modified` — HTTP validators, so the next fetch is conditional.
- `status`, `failure_count`, `backoff_until`, `next_run`, `last_run`,
  `last_error` — the health machinery the [scheduler](scheduler.md) reads.
- `config` — per-plugin options, a `FLEXIBLE` object because its shape belongs
  to the plugin.
- `extract_rules` — an `array<object> FLEXIBLE` column that the repository no
  longer reads; the rules are rows in `rule` (below) and are assembled into
  `Uri::extract_rules` on every read.

`event_count` is derived the same way a domain's is, over the `event_uri`
index — and it counts the events whose *most recent* collection was this URI.
A story carried by a publisher's main feed and its section feed is one event,
and it is counted under whichever of them saw it last.

`uri_url` is unique: every `rssa feed` verb can address a feed by its URL
rather than an id nobody wants to type, and tracking the same feed twice is
refused rather than silently duplicated. `uri_domain`, `uri_parent` and
`uri_status` serve the per-domain listing, the discovery tree and the health
counters.

**`rule`** — where a URI's fields really are, when the feed puts them inside
HTML. A `field`, a `kind` (`css`, `xpath`, `regex`, `attr`, `jsonld`), a
`value`, a `priority`, an optional `validation` regex and an optional
`normalizer`. `parent` flattens the tree: a rule with children narrows the
document and its children run against what it matched. `position` orders
siblings, and it is load-bearing rather than cosmetic — equal priorities are
tried in declaration order, which is what makes "a rule set that sets no
priorities behaves as a plain ordered list" still true after a round trip.

`field` is a free name. `title`, `summary`, `url`, `published` and `modified`
are the event's own columns; any other name lands in the event's `extra` under
that name. So a site's author can extract a byline, a section or a paywall
flag without declaring anything first. Applied by the
[`fields` stage](pipeline.md); edited with `rssa feed rules`.

Rules are rows rather than a JSON array on the URI because a JSON array gives
a rule no identity: "change this rule's priority" is a read-modify-write of
the whole array, and two agents doing it at once lose one edit with no
conflict and no error. `Rules::set` still replaces a URI's whole set — a rule
has no natural key, since two `css` rules on `.byline` at different priorities
are two rules and neither is an update of the other. `rule_order` on
`(uri, position)` is the read every scheduler startup makes, one query for
every URI at once; `rule_field` answers "which URIs extract `author`?"
without a scan.

**`run`** — one fetch, with its outcome and counts: `trigger`, `status`,
`started_at`, `finished_at`, `events_found`, `events_new`, `error`. What
`rssa feed runs` shows. `run_started` on `started_at` is what retention's
sweep uses; without it every sweep scanned the whole table, and the sweep is
on by default. `run_uri_started` is the per-feed history.

**`observation`** — what each URI has done, kept after its runs are gone. Run
history is pruned after thirty days by default, and a revisit model needs
more than thirty days, so a job folds runs into one row per URI before the
sweep takes them: `fetches`, `unchanged` (the publisher answered 304),
`yielded`, `empty_ok` (a whole page fetched and nothing in it), `failed`,
`events_new`, `first_seen`, `last_yield`, and `hour_of_week` — 168 buckets of
how often a fetch starting in that hour found something. `folded_through` is
the per-URI watermark that makes the fold idempotent. `observation_uri` is
unique: one row per URI.

**`subscription`** — a WebSub subscription: the `hub`, the `topic` the hub
publishes under (the feed's own `rel="self"`, never the URL rssa fetches), the
`secret`, the `state` (`discovered`, `pending`, `active`, `failed`,
`disabled`), and the lease and delivery bookkeeping. One per URI
(`subscription_uri` is unique); `subscription_lease` is what the renewal sweep
reads and `subscription_state` what the scheduler reads. A URI with an
`active` subscription is not polled — see [websub.md](websub.md).

**`jrun`** — what a job did, after whoever asked has gone. A job may take an
hour and the request that started it returns immediately, so without this
"did that job work?" has no answer once the client disconnects. `job`,
`args` (validated against the job's declared parameters), `status`,
`started_at`, `finished_at`, and the job's own `summary`, `detail` and
`error`. `job_run_job` on `(job, started_at)` is `rssa job runs <name>`.

## Events

**`event`** — what a crawl collected, as the feed said it. One row per story.

| Column | Type | Meaning |
|---|---|---|
| `url` | `string`, non-empty, unique | The story's canonical URL. **The identity.** |
| `uri` | `record<uri>` | The URI whose crawl collected it most recently |
| `domain` | `record<domain>` | The site it came from |
| `title` | `string` | The headline |
| `summary` | `none \| string` | The feed's summary, truncated by the `normalize` stage |
| `published` | `none \| datetime` | When the **site** says it was published |
| `collected` | `datetime` | When **we** last collected it — our clock |
| `modified` | `none \| datetime` | When the **site** says it was last changed |
| `extra` | `object FLEXIBLE` | Everything else, as nested JSON |
| `provenance` | `array<string>` | Which downloaders contributed: `feed`, `html`, … |
| `read`, `starred` | `bool` | The reader's flags |
| `valid` | `bool`, default `true` | Good unless a stage or a person said otherwise |

**The three dates are three clocks.** `published` and `modified` are the
publisher's claims and are stored as claimed, except that the `normalize`
stage clamps a `published` in the future to now. `collected` is ours: it moves
every time a crawl sees the story, so "what arrived in the last hour" is a
question about `collected` and "what happened yesterday" is a question about
`published`. `modified` is only set when the site gives one and it differs
from `published`, so its absence means "never changed, as far as the site
said" rather than "unknown".

**The URL is the identity, and the record id.** It is canonicalized by the
`normalize` stage — tracking parameters off, host lowercased, fragment and
trailing slash dropped — and every event is stored as
`type::record('event', $url)`. The `event_url` unique index sits on top of
that. So the same story from two polls, or from two feeds, or from a feed and
the page behind it, is one row; and a story with no usable URL is not an
event. Putting the URL in the id rather than only in an indexed column is
what makes storing an `UPSERT` by identity and `stored_by` a point lookup by
id — two concurrent runs of one URI race, and only the database can settle
that.

**`extra` is nested JSON.** The fixed columns are kept small on purpose. What
a downloader knew (`content`, `author`, `guid`, `image`, `categories` as an
array, `media` as an array of `{url, mime, length, kind}`), what a stage found
(`lang`), and what an extraction rule pulled out of a page under the rule's
`field` name, all live here. `Event::text`, `set_text`, `list`, `content()`,
`author()`, `lang()` and `categories()` are the readers; nothing about the
bag is declared in the schema, which is what lets a rule extract a field no
release knew about.

**`valid`** is a judgement, not a filter. The `validate` stage marks an event
that fails a URI's profile as `valid = false` and stores it anyway, because a
suspicious story is worth a look and a dropped one is invisible. A person can
overrule in either direction (`rssa event valid|invalid`, `PATCH /events/{url}`).

### Storing is a merge

`Events::store` does not overwrite. A story reaches the store more than once —
a later poll, a second feed, or the page behind a feed entry fetched by another
downloader — and each arrival knows something the last did not: the feed knew
the date and the guid, the page knew the full body. So a re-arrival is folded
into the stored row:

- `title` and `summary` are replaced only by a non-empty value;
- `published` and `modified` are kept unless the newcomer has them;
- `extra` is joined key by key, the newcomer winning where both have a key;
- `provenance` is the union;
- `read` and `starred` are the reader's and are never touched;
- `valid` is written, because the pipeline's stages decide it;
- `uri`, `domain` and `collected` are always the newcomer's.

Nothing is ever emptied by an arrival that simply did not know it. The result
is reported as `Stored::Created`, `Stored::Modified` (something the feed said
changed) or `Stored::Seen` (nothing moved but `collected`), and the store
exporter counts only `Created` as exported.

Before the pipeline runs at all, the assembly asks `stored_by` which of a
run's URLs are already here — one query per run — and `touch`es them: their
`collected` moves to now and their `uri` becomes the URI that just saw them.
They are counted as duplicates and dropped; only new stories go on to the
stages. That is why `uri` means "most recent collector" and why a URI's
`event_count` is the count of what it last saw.
[`events_are_what_was_collected.rs`](../crates/rssa-store/tests/events_are_what_was_collected.rs)
pins the merge and the touch.

### Indexes, and what each one serves

```sql
DEFINE INDEX event_url            ON event FIELDS url UNIQUE;
DEFINE INDEX event_collected      ON event FIELDS collected;
DEFINE INDEX event_uri            ON event FIELDS uri, collected;
DEFINE INDEX event_domain         ON event FIELDS domain, collected;
DEFINE INDEX event_search_title   ON event FIELDS title   FULLTEXT ANALYZER rssa_en BM25(1.2,0.75) HIGHLIGHTS;
DEFINE INDEX event_search_summary ON event FIELDS summary FULLTEXT ANALYZER rssa_en BM25(1.2,0.75) HIGHLIGHTS;
```

- `event_url` makes deduplication a **database guarantee** rather than a
  hope; the assembly's `stored_by` is an optimisation on top of it.
- `event_collected` is the default listing (`GET /events`, the TUI's events
  view, newest first), `?since=`, the per-minute rate, and retention's
  `collected < cutoff` scan.
- `event_uri` is `?feed=` — one feed's events, most recently collected first
  — and the `event_count` a URI reports.
- `event_domain` is `?domain=` and a domain's `event_count`.
- The two full-text indexes are `rssa search`. A full-text index covers
  exactly one column in SurrealDB 3, so title and summary get one each and
  the query sums their BM25 scores — a hit in the headline outranks a hit in
  the summary.

`read = false` and `starred = true` are filtered without an index; they are
always conjoined with one of the above.

### Deletion and retention

An event points at the URI that collected it, so deleting a URI takes its
events with it, along with its rules, runs, observation and subscription.
`URI_DEPENDENTS` in
[`repo/mod.rs`](../crates/rssa-store/src/repo/mod.rs) is the one list of
those tables; every cascade renders its `DELETE`s from it, and a unit test
checks the list against every `record<uri>` field in the schema, because
SurrealDB cascades nothing and a table left off the list is rows pointing at
a record that is gone. Deleting a domain does the same for every URI beneath
it, in one transaction, and returns the URIs it removed so the scheduler can
be told about exactly those. Children discovered under a deleted URI are
detached rather than deleted — they may live under another domain.

Retention prunes events whose `collected` is older than `[retention].events`
(`"0s"`, the default, disables it — silently deleting an archive nobody asked
to be pruned would be the wrong surprise) and **never prunes starred ones**,
whatever the window says. It deletes in batches of a thousand so a sweep
does not hold one transaction open over a million rows.

## Filters are written, not guarded

A query names only the conditions the caller gave. `Events::list` builds its
`WHERE` from the filters that are present, each a conjunct on an indexed
column, rather than one fixed statement with `($param = NONE OR …)` guards.
The guarded form reads beautifully and cannot use an index: SurrealDB
considers indexes only when every conjunct is ANDed, and each of those guards
is an OR — so `?feed=<id>&limit=50`, the TUI's events view on a timer, would
read every row in the table, sort the lot in memory and return fifty.

If you add a filter, add its clause to the `WHERE` the same way, and check that
the index you expect to serve it exists above. Nothing about a *result* says
whether it worked — an unindexed query returns exactly the right rows and only
gets slower — so
[`queries_use_their_indexes.rs`](../crates/rssa-store/tests/queries_use_their_indexes.rs)
asserts on the plan `Store::explain` reports.

## Loosely typed columns

`uri.config`, `event.extra`, `jrun.args` and `jrun.detail` are `FLEXIBLE`
objects. Their shape belongs to a plugin, a rule or a job, not to the schema,
which is what lets a third-party downloader store whatever it needs without a
migration.

These are converted structurally rather than through serde, because SurrealDB's
`Value` derives serde as an externally-tagged enum — a plain JSON object does
not deserialize into it, and doing it through JSON would be lossy anyway.

Two rules keep a flexible column from costing more than the value that broke it:

- **Whole integers wider than `i64` are stored as decimals, never floats.**
  A media enclosure's `length` is a `u64` and comes from `<enclosure length="…">`
  verbatim, so a feed can hand over anything up to `u64::MAX`. A float would
  round it *and* stop it decoding back into the `u64` the model declares.
- **A row that will not decode costs only itself.** Arrays are decoded element
  by element, and an unreadable element is dropped with a warning rather than
  emptying the column — one odd enclosure must not take an event's other
  enclosures with it. This is the same forward-compatibility bargain an unknown
  `status` string gets: degrade the field, keep the record, say so in the log.

## Next

- [Pipeline](pipeline.md) — how what a downloader fetched becomes an event
- [API](api.md) — how these tables are exposed
- [Import and export](portable.md) — the same tables as a file
