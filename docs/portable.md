# Import and export

```
rssa export                       the crawl definition: types, sites, URIs, rules
rssa export --objects             plus everything extracted
rssa export --links               plus the edges between objects (implies --objects)
rssa import <file>                apply one, upserting by natural identity
```

An export is **JSON Lines in dependency order**: one record per line, and
nothing appears before the thing it refers to. That ordering is the contract,
which is what lets a reader apply the stream top to bottom without holding it
in memory or making a second pass.

```
{"kind":"header","rssa":1,"contains":["type","relation","topic","domain","uri","object"]}
{"kind":"type","name":"article","properties":[…]}
{"kind":"relation","name":"authored_by","from_types":["article"],"to_types":["person"]}
{"kind":"topic","name":"business"}
{"kind":"domain","host":"example.com","lang":"en"}
{"kind":"uri","url":"https://example.com/feed.xml","domain":"example.com","rules":[…]}
{"kind":"object","key":"d395a0c2…","type":"article","uri":"https://example.com/feed.xml",…}
{"kind":"link","relation":"authored_by","from":"d395a0c2…","to":"9f1e77b0…"}
```

## Everything is keyed by natural identity

A domain by its host, a URI by its URL, an object by its content key, a topic
and a type by their names, and an **edge by its endpoints' keys**. Never by a
record id.

That is the whole reason an export is portable. A record id is meaningful only
in the database that issued it, so a file keyed by ids imports without error and
produces a graph pointing at nothing — the objects arrive, the edges arrive, and
every traversal returns empty. Natural keys also make an import an **upsert**: a
curated list of two thousand news sites merges into an installation that already
has its own, and running it twice changes nothing the second time.

## What a selection includes, and what it drags in with it

| Selection | Records |
|---|---|
| default | types, relations, topics, domains, URIs, rules |
| `--objects` | the above, plus every extracted object and its tags |
| `--links` | the above, plus the edges |

Asking for links alone is not a smaller export, it is a broken one, so
`Selection::closed` widens a selection until every reference it can emit is
satisfied: links need objects, objects need the types that describe them and the
URIs they came from, URIs need their domains. That is enforced rather than
documented, because the person who discovers an export missing its own
references is whoever is restoring it.

**It is not a database backup.** It carries no fetch history, no read or starred
flags, and no HTTP validators. The definition half is meant to be read, diffed
and kept in version control.

## The import is not a privileged writer

Objects go through `Catalog::object` and edges through `Catalog::edge`, exactly
as an agent's API request does. A hand-edited file asserting `works_for` from an
article to a topic is refused with the same message and for the same reason —
the sole-constructor design is worth nothing if the importer has a side door.
[`the_catalog_gate_is_the_only_door.rs`](../crates/rssa-store/tests/the_catalog_gate_is_the_only_door.rs)
is what keeps that true.

Two things follow from validating against the **stream's** catalog rather than
the destination's: an export carrying a new type and its objects imports in one
pass, and an object of a type nobody declared is refused rather than stored as
something nothing can render.

## Failures are reported, not fatal

One malformed URL in a list of two thousand must not discard the other 1,999, so
a record that cannot be applied is counted in `skipped` with the reason and the
run continues. A caller that wants strictness checks that `skipped` is empty.

The report counts what happened by kind rather than reporting success, because
"imported 2,000 sites" and "imported 2,000 sites, every one of which already
existed" are different outcomes and only one of them means anything changed.

```
$ rssa import sites.jsonl
created 2004, updated 0
  4 types
  2000 uris
```

Records refused for reasons worth stating out loud:

- **An object whose URI is not tracked here.** Attaching it to some other URI
  would corrupt both the record link and that URI's object count.
- **An edge whose endpoint is missing**, or whose endpoints the relationship
  forbids.
- **A URL that is not a URL.**

## Streaming

`Store::export` hands each record to a callback rather than building a `Vec`,
and objects are read by keyset paging. A crawl of two thousand sites holds
millions of objects with their article bodies attached; nothing here ever holds
the whole export, and the API route writes each line to the socket as it is
produced.

Keyset paging is also the only kind that survives the engine inserting while an
export runs. An offset scan silently skips or repeats rows when the table
changes underneath it, and reports having exported everything either way.

## Seeding from a published directory

```
rssa seed --from <file> [--verify] [-o seed.jsonl]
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
deduplicated by feed URL — a wire service appears in every list that has one.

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
research, and a proportion of any such list is dead. Across the two directories
rssa ships from, 761 of 2,422 feeds — **31%** — did not fetch or did not parse.
The rate is not uniform: a curated, recently generated list was 8% dead and an
older hand-maintained one 31%, which is the argument for verifying every list
rather than trusting the tidy-looking ones. Verification uses the
feed downloader's own parser, so "verified" means "the daemon can read it"
rather than "some other library could".

The binary carries one: `crates/rssa-data/data/news-sites.jsonl` — **1,661 verified feeds and
16,486 sites in 134 countries** — generated this way and applied to an empty
database on first launch. It takes about two and a half minutes. It runs **after the port is bound**, in
the background — inline it cost 81 seconds during which `/healthz` did not
answer, which a supervisor's startup probe would read as a hung daemon and
restart into the same wait. And it is gated on there being **no URIs at all**,
not on each feed being absent, so deleting a feed makes it stay deleted.

**Everything is seeded disabled.** Two thousand feeds scheduled on first launch
would fire thousands of requests before the user has chosen anything, and the
per-host limiter does not help when every host is different. Enabling is the
deliberate act: `rssa feed update <url> --enable`, or `--enabled` at seed time.

An import of that size takes a minute or two — every record is its own
transaction against a store that fsyncs each commit — so the client allows this
one call far longer than the thirty seconds every other request gets. The
default was worse than a slow import: the server kept going and committed the
work while the caller gave up, so the report was lost and re-running looked like
the obvious response.

## Next

- [Data model](data-model.md) — what the natural keys are keys *of*
- [HTTP API](api.md) — `GET /api/v1/export`, `POST /api/v1/import`
