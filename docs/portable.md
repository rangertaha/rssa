# Import and export

```
rssa export                       the crawl definition: sites, URIs, rules
rssa export --events              plus everything collected
rssa export -o crawl.jsonl        to a file instead of standard output
rssa import <file>                apply one, upserting by natural identity (`-` reads stdin)
```

Over HTTP the same two operations are `GET /api/v1/export?events=true` and
`POST /api/v1/import` with the stream as the body.

An export is **JSON Lines in dependency order**: one record per line, and
nothing appears before the thing it refers to. That ordering is the contract,
which is what lets a reader apply the stream top to bottom without holding it
in memory or making a second pass.

```
{"kind":"header","rssa":1,"version":"0.1.1","exported_at":"2026-09-10T08:00:00Z","contains":["domain","uri","event"]}
{"kind":"domain","host":"example.com","lang":"en","enabled":true}
{"kind":"uri","url":"https://example.com/feed.xml","domain":"example.com","downloaders":["feed"],"schedules":["@hourly"],"rules":[…],"enabled":false}
{"kind":"event","uri":"https://example.com/feed.xml","url":"https://example.com/2026/09/story","title":"…","published":"…","collected":"…","extra":{"author":"…"},"provenance":["feed"],"valid":true}
```

Four record kinds, in the order they are written:

| Kind | Key | Carries |
|---|---|---|
| `header` | — | `rssa` (the format version, `1`), the rssa `version` that wrote it, `exported_at`, an optional `note`, and `contains` |
| `domain` | `host` | `title`, `lang`, `tags`, `enabled` |
| `uri` | `url` | its `domain` (a host), `title`, `parent` (a URL), `downloaders`, `schedules`, `config`, `rules`, `enabled` |
| `event` | `url` | its `uri` (a URL), `title`, `summary`, `published`, `collected`, `modified`, `extra`, `provenance`, `valid` |

`contains` lists which kinds the stream holds, so a reader can tell "no events
were exported" from "this installation has no events". An import refuses a
header whose `rssa` is not a version it knows, and a stream with no header at
all, rather than guessing: a file that half-imports is worse than one that does
not import, because the result is a partial crawl definition that looks
complete.

## Everything is keyed by natural identity

A domain by its **host**, a URI by its **URL**, an event by its **URL**. Never
by a record id.

That is the whole reason an export is portable. A record id is meaningful only
in the database that issued it, so a file keyed by ids would import without
error into a database that already had different ids and point at nothing.
Natural keys make an import an **upsert**: a curated list of two thousand news
sites merges into an installation that already has its own, running it twice
changes nothing the second time, and two exports from different machines
concatenate and import without colliding.

References are natural keys too. A URI names its domain by host and its parent
by URL; an event names its URI by URL. A parent that is missing from the stream
leaves the child unparented rather than failing the import — a discovery chain
is a convenience, not a correctness property. An event whose URI is not tracked
here is refused, because an event is a fact about a crawl of that URI, and
inventing one would create a feed nobody asked for.

## What a selection includes, and what it drags in with it

`Selection { crawl, events }`, and two named ones:

| Selection | Records |
|---|---|
| `definition()` — the default | domains, URIs and their rules |
| `all()` — `--events` | the above, plus every collected event |

Asking for events alone is not a smaller export, it is a broken one, so
`Selection::closed` widens a selection until every reference it can emit is
satisfied: events need the URIs they came from, URIs need their domains. That
is enforced rather than documented, because the person who discovers an export
missing its own references is whoever is restoring it.

The definition is the default because it is the small, readable, shareable
thing — what a person wants to read, diff and keep in version control — and
events can be millions of rows.

**It is not a database backup.** It carries no fetch history, no HTTP
validators, no learned schedules, and no `read` or `starred` flags; a URI
whose domain row is gone is left out rather than given an invented site. For
disaster recovery use SurrealDB's own export, which is lossless and
engine-native.

## Import is a merge

Each record kind is applied through the same repository the API uses, so an
import cannot write what a request could not:

- A **domain** that exists has its `lang`, `tags` and `enabled` updated where
  the record says something; an absent `lang` or empty `tags` leaves the stored
  value alone.
- A **URI** that exists has its `schedules`, `downloaders`, `config`, `title`
  and `enabled` replaced, and its rules replaced when the record carries any.
  A new one goes through `FetchableUrl`, so an `ftp://` in an imported list is
  refused here rather than becoming a URI that fails on every run for ever.
- An **event** goes through `Events::store`, so importing a story that is
  already here merges into it exactly as a second crawl would — non-empty
  fields win, `extra` joins key by key, and the reader's `read` and `starred`
  are untouched. See [data-model.md](data-model.md#storing-is-a-merge).

Parents are linked after every URI exists, so a child may precede its parent
within the `uri` records.

## Failures are reported, not fatal

One malformed URL in a list of two thousand must not discard the other 1,999, so
a record that cannot be applied is counted in `skipped` with the reason and the
run continues. A caller that wants strictness checks that `skipped` is empty.

The report counts what happened by kind rather than reporting success, because
"imported 2,000 sites" and "imported 2,000 sites, every one of which already
existed" are different outcomes and only one of them means anything changed:

```json
{
  "domains_created": 4, "domains_updated": 0,
  "uris_created": 2000, "uris_updated": 0,
  "events_created": 0, "events_updated": 0,
  "skipped": ["uri `ftp://example.org/feed`: rssa can only fetch http(s) URLs, not `ftp`"]
}
```

An event that already existed counts as updated whether or not the merge
changed anything. `ImportReport::created_counts` and `updated_counts` are the
single place the breakdown is enumerated; anything that prints one iterates
them, so a new counter cannot be summed into the total and left out of the
itemised line.

## Streaming

`Store::export` hands each record to a callback rather than building a `Vec`,
and events are read in pages of five hundred by keyset on the record id —
which is the URL — so an installation with a million of them exports in
constant memory on the store's side. The HTTP route does not yet stream:
the callback is synchronous and the store's readers are async, so the whole
selection is serialised before the first byte is sent, and the client's
timeout for an export is set accordingly.

Keyset paging is also the only kind that survives the engine inserting while an
export runs. An offset scan silently skips or repeats rows when the table
changes underneath it, and reports having exported everything either way.

[`portable_roundtrip.rs`](../crates/rssa-store/tests/portable_roundtrip.rs)
asserts on content after a full round trip through a second database, not
merely that the operations succeeded, because the failure this format can have
is quiet: an export that drops a field produces a file that looks complete and
an installation that looks populated.

## Seeding from a published directory

```
rssa seed --from <file> [--sites <file>] [--verify] [--enabled] [--limit N] [--schedule '@hourly'] [-o seed.jsonl]
rssa import seed.jsonl
```

`seed` is a **generator**, not a second importer: it reads a feed directory and
writes an ordinary portable export, so a seed is reviewable as a diff,
versionable as data, and applied through the one import path there is.

The list has to be *ingested*, never written from memory. Two thousand domains
with live feed URLs cannot come from anyone's recollection, and a generated URL
that 404s is worse than an empty database — it looks like a tracked feed and
fails on every poll for ever, charging the publisher's backoff curve for a
mistake of ours.

It reads a country-keyed JSON directory, OPML, or a bare list of URLs, chosen by
extension. `--from` is repeatable, and several directories merge into one export
deduplicated by feed URL — a wire service appears in every list that has one,
and `uri.url` is unique, so a duplicate would otherwise be refused on import and
counted as skipped.

`--sites` is different in kind. It takes a list of URLs and keeps only their
**hosts**, as domains with no feed, tagged `no-feed`. A list of nine hundred
thousand article URLs describes sixteen thousand publishers, and it is the
publishers that are worth knowing: the URLs themselves are individual stories,
and polling one on a schedule would fetch the same unchanging page for ever.
Those domains are the queue `rssa domain scan` works through.

```
rssa domain list --tag no-feed          # sites with no feed yet
rssa domain list -q guardian            # find one by name
rssa domain scan guardian.co.uk         # turn it into feeds
```

**`--verify` fetches each feed once and drops the ones that do not parse.** It
is slow and it is the point: a directory is a snapshot of somebody else's
research, and a proportion of any such list is dead. Of the 2,422 feeds in the
directories rssa ships from, 761 did not fetch or did not parse. Verification
uses the feed downloader's own parser, so "verified" means "the daemon can read
it" rather than "some other library could".

The binary carries one: `crates/rssa-data/data/news-sites.jsonl` — **1,661
verified feeds and 16,486 sites** — generated this way and applied to an empty
database on first launch, followed by the curated sites under
`crates/rssa-data/sites/<host>/`, which carry the extraction rules an address
list cannot and overwrite what the bulk list said about the same host. It runs
**after the port is bound**, in the background — inline it cost 81 seconds
during which `/healthz` did not answer, which a supervisor's startup probe
would read as a hung daemon and restart into the same wait. And it is gated on
there being **no URIs at all**, not on each feed being absent, so deleting a
feed makes it stay deleted. `[seed] enabled = false` turns it off.

**Everything is seeded disabled.** Two thousand feeds scheduled on first launch
would fire thousands of requests before the user has chosen anything, and the
per-host limiter does not help when every host is different. Enabling is the
deliberate act: `rssa feed update <url> --enable`, or `--enabled` at seed time.

An import of that size takes a minute or two — every record is its own
transaction against a store that fsyncs each commit — so the client allows
this one call, and an export, far longer than the thirty seconds every other
request gets. The default was worse than a slow import: the server kept going
and committed the work while the caller gave up, so the report was lost and
re-running looked like the obvious response.

## Next

- [Data model](data-model.md) — what the natural keys are keys *of*
- [HTTP API](api.md) — `GET /api/v1/export`, `POST /api/v1/import`
