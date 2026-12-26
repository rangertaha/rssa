# rssa

[![CI](https://github.com/rangertaha/rssa/actions/workflows/ci.yml/badge.svg)](https://github.com/rangertaha/rssa/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/rangertaha/rssa)](https://github.com/rangertaha/rssa/releases/latest)
[![crates.io](https://img.shields.io/crates/v/rssa.svg)](https://crates.io/crates/rssa)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue.svg)](LICENSE)
[![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](https://www.rust-lang.org)

A news crawler in Rust. It fetches feeds and pages on a schedule, extracts what
it finds by rules you can edit, and stores every story it collects as an
**event** — one row per story, keyed by its URL, with a title, summary, dates
and everything else the site said.

Modular and plugin-based throughout, with an embedded database and an
htop-shaped terminal interface.

![rssa system architecture](docs/diagrams/architecture.svg)

One process owns the engine and the embedded SurrealDB database. The CLI and the
TUI are HTTP clients of it — so there is only ever one writer, and pointing
either at a remote machine costs a flag.

## The engine

![The rssa engine lanes](docs/diagrams/engine.svg)

Five lanes carry the work, joined by tokio channels, with three more watching.
Every box is a plugin, selected by name in `config.toml`; `surrealdb` is an
exporter with no special status. A URI can be fetched by several downloaders at
once, and their results are assembled into one **event** per story that keeps
the best of each.

The engine follows Scrapy's shape, because that is the shape a polite crawler
settles into: a scheduler decides what is due; a downloader fetches it behind
middlewares for robots.txt, per-host limits and conditional GET; a parse step
turns each item into an event; item pipelines (the stages) normalize, detect
language, extract and validate it; and feed exporters write it out. See
[docs/architecture.md](docs/architecture.md).

## It arrives knowing where the news is

A fresh install already knows about **16,486 news sites in 134 countries**,
**1,661 of them with a working feed** in 54 languages. Every feed URL was
fetched and parsed before it was checked in — of the 2,422 in the source
directories, 761 were dead and are not here. A URL that 404s is worse than no
URL: it looks like a tracked feed and fails on every poll for ever.

The other 15,428 arrive as sites with no feed yet, tagged `no-feed` — the queue
`rssa domain scan` works through.

Everything arrives **disabled**. Thousands of feeds scheduled at first launch
would fire thousands of requests before you had chosen anything.

```bash
rssa domain list --tag no-feed        # sites with no feed yet
rssa domain list -q guardian          # find one by name
rssa domain scan guardian.co.uk       # turn a site into feeds
rssa feed update <url> --enable       # opt in, one at a time
```

It lands in the background a few minutes after the daemon starts, so the port
answers immediately. Turn it off with `[seed] enabled = false`, or bring your
own list with `rssa seed --from <opml|json|urls> --sites <urls> --verify`.

## Install

```bash
cargo install rssa
# or, from a checkout
cargo build --release && ./target/release/rssa --help
```

## Use

```bash
# Run the API server daemon. It writes /etc/rssa/config.toml on first run,
# or ~/.config/rssa/config.toml when /etc is not writable.
rssa server
rssa server --config ./rssa.toml --listen 0.0.0.0:8787
rssa server --check                  # validate the config and exit

# CLI API client
rssa feed list
rssa feed list --domain example.com --status error --filter rust
rssa feed create http://example.com/feed -s '@hourly' -s '@daily'
rssa feed create http://example.com/feed --now -d feed -d html
rssa feed update http://example.com/feed -s '@hourly'
rssa feed update http://example.com/feed --enable    # or --disable
rssa feed remove http://example.com/feed
rssa feed scan   http://example.com      -s '@hourly'
rssa feed fetch  http://example.com/feed             # fetch once, now
rssa feed runs   http://example.com/feed --limit 20  # recent run history
rssa feed rules  http://example.com/feed             # show extraction rules
rssa feed rules  http://example.com/feed --from rules.toml
rssa feed rules  http://example.com/feed --clear

rssa domain list
rssa domain scan example.com -s '@hourly'
rssa domain remove example.com

rssa event list                                      # newest collected first
rssa event list --feed http://example.com/feed
rssa event list --domain example.com --unread
rssa event list --starred --limit 10
rssa event show    https://example.com/story         # the whole row, `extra` too
rssa event read    https://example.com/story         # or unread
rssa event star    https://example.com/story         # or unstar
rssa event valid   https://example.com/story         # overrule a doubting stage
rssa event invalid https://example.com/story         # "this is not a story"

rssa search 'btc news'
rssa search 'btc' --limit 50

rssa seed --from feeds.json --verify -o seed.jsonl
rssa import seed.jsonl
rssa export -o sites.jsonl               # sites, feeds and their rules
rssa export --events -o everything.jsonl # ...and every event collected

rssa job list                            # what this build can run
rssa run fold-observations               # returns as soon as it starts
rssa run optimise-schedule --wait        # ...or wait and print the outcome
rssa run deep-crawl -a url=https://example.com -a depth=2
rssa job runs deep-crawl                 # what each invocation did

rssa plugin list

# TUI API client
rssa

# Desktop app: the same engine, in the background, with a window.
# See crates/rssa-desktop/README.md — it is built separately.

# Serve the crawler to an AI agent over MCP, on stdin/stdout.
rssa mcp
rssa mcp --read-only     # only the tools that read

# Is the daemon up? Exit status only — for a container healthcheck.
rssa health
```

[`config/feeds.master.toml`](config/feeds.master.toml) is a list of real news
feeds to get started with — chosen for variety rather than popularity, so it
covers RSS 2.0, RSS 1.0/RDF, Atom, JSON Feed, a podcast with enclosures and one
feed that is not UTF-8. It doubles as the index for the end-to-end suite: every
entry names a local fixture in the same shape, which is what CI actually
fetches.

`-s` is repeatable: a feed can carry as many schedules as you like, and each
gets its own timer. Cron expressions, `@hourly`-style macros and `@every 15m`
intervals all work.

An event is addressed by its URL everywhere — the CLI, the API, the TUI and
MCP — because the URL *is* its identity: canonicalized on the way in, unique in
the store, and the same one a search hit or a listing shows you. There is no
id to look up first.

### Jobs

Work that runs **outside** the crawl, on its own budget. The engine is built for
time to first event — a 30-second job timeout, bounded channels, per-host
politeness — and a job is the opposite of that in every respect: it may take an
hour, sweep the whole database, or call a model. The boundary that makes both
safe is that **the engine never waits on a job**.

| | |
|---|---|
| `fold-observations` | Folds run history into per-URI observations before retention deletes it |
| `optimise-schedule` | Learns the best time to crawl each URI and writes it back |
| `deep-crawl` | Walks a site and caches the pages, with no pipeline — the corpus you write rules against |
| `analyse-corpus` | Reads that corpus and proposes URI patterns and rules |

A job is asked for **by name**, never by command line, and its arguments are
checked against what it declares — an unknown key is refused rather than
ignored. `rssa run` returns as soon as the daemon has started the work and hands
back a run id; `rssa job runs <name>` is where the outcome lives, because a
request held open for an hour is a timeout waiting to happen. `--wait` is for
the short ones, and exits non-zero if the job failed, so a cron entry notices.

## What it does

- **Cron scheduling**, several expressions per feed, with stable per-URI
  jitter so a thousand hourly feeds do not stampede on the hour, and exponential
  backoff so a broken feed is not hammered.
- **Conditional fetching** — ETag and Last-Modified are stored and sent, so an
  unchanged feed costs a 304 with no body.
- **robots.txt is enforced**, not merely recorded, with one cached fetch per
  host. A permanently disallowed URL backs off far harder than a network blip.
- **Pluggable downloaders** — RSS/Atom/JSON Feed, HTML scraping, and mapped JSON
  APIs, with more than one allowed per URI.
- **Discovery** — `rssa feed scan` finds the feeds a site advertises and tracks
  them as children of the page they were found on.
- **One event per story.** A URL already stored is touched, not re-run: the
  assembly step asks the store once per run, and only new events go through
  the pipeline. What re-arrives merges into the stored row — non-empty fields
  win, `extra` merges key by key, provenance unions, and your read and starred
  flags are kept.
- **Extraction rules** — CSS, XPath, regex, attribute and JSON-LD rules per
  feed, filling the event's own fields or anything else under a name of your
  choosing in `extra`. Shipped rulesets cover HTML metadata, microdata, Open
  Graph, schema.org and Twitter cards.
- **A pipeline** of stages that canonicalizes URLs, detects language (a site's
  declared language outranks the guess), fetches the full article a feed
  truncated, and marks an event it doubts `valid = false` rather than dropping
  it — so a person can overrule it.
- **Pluggable exporters** — SurrealDB, NATS, JSONL and webhooks, all at once if
  you like.
- **An MCP server** — `rssa mcp` gives an AI agent 18 tools over the same API,
  with a `--read-only` mode that serves only the nine that read. See
  [docs/mcp.md](docs/mcp.md).
- **Full-text search** with BM25 ranking over titles and summaries.
- **Retention** — configurable pruning of events and run history, so the
  database does not grow without bound. Starred events are never deleted.
- **A live TUI** driven by a server-sent event stream, not by polling.

## Documentation

Diagram-first, in [`docs/`](docs/README.md):

| | |
|---|---|
| [Architecture](docs/architecture.md) | The process boundary, why the clients are thin, and the shape the engine follows |
| [Engine](docs/engine.md) | The five lanes, the three watchers, and shutdown ordering |
| [Messaging](docs/messaging.md) | Channel topology, message types, backpressure |
| [Plugins](docs/plugins.md) | The registry, the three traits, writing your own |
| [Downloaders](docs/downloaders.md) | `feed`, `html`, `jsonapi`, and discovery |
| [Pipeline](docs/pipeline.md) | How an item becomes an event, and the stage chain |
| [Scheduler](docs/scheduler.md) | Several schedules per feed, jitter, backoff |
| [Data model](docs/data-model.md) | Tables, indexes, and what they guarantee |
| [Configuration](docs/config.md) | `config.toml`, and where it is found |
| [WebSub](docs/websub.md) | Push instead of polling, and why only a verified subscription stops one |
| [Import and export](docs/portable.md) | The portable format, and why everything is keyed by natural identity |
| [HTTP API](docs/api.md) | Endpoints and the live event stream |
| [TUI](docs/tui.md) | Screen layout and key bindings |
| [MCP](docs/mcp.md) | Serving the crawler to AI agents, and the tool list |
| [Extending rssa](docs/contributing.md) | Standards, guards, and how to add a plugin |

## Writing a plugin

```rust
use rssa_core::plugin::*;

#[async_trait::async_trait]
impl Exporter for MyExporter {
    async fn export(&self, batch: &Batch) -> rssa_core::Result<ExportReport> {
        // …
        Ok(ExportReport::exported(batch.events.len()))
    }
}

let registry = rssa_plugins::builder(store)
    .exporter(MyExporterFactory)
    .build()?;
```

```toml
[exporters.mine]
enabled = true
```

`rssa-core` is the only crate a plugin needs — no database, no HTTP server, no
terminal. See [docs/plugins.md](docs/plugins.md) for the whole story.

## Run it in a container

```bash
docker run -d --name rssa -p 8787:8787 \
  -e RSSA_SERVER__TOKEN=$(openssl rand -hex 24) \
  -v rssa-data:/var/lib/rssa \
  ghcr.io/rangertaha/rssa
```

The token is not optional: rssa refuses a non-loopback listener without one,
because the API can create and delete feeds. Point the CLI at it with
`--server` and `--token`, or `$RSSA_SERVER` and `$RSSA_TOKEN`.

## Development

```bash
cargo test --workspace          # unit, integration and end-to-end
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

The integration suites under `crates/*/tests` boot a real engine against an
in-memory database, serve real documents from a local origin, and drive it
through the real HTTP client — the same path `rssa feed create` takes. They
cover fetching, deduplication before the pipeline, assembly across two
downloaders, discovery, backoff, search and the API's error messages.
[docs/contributing.md](docs/contributing.md) lists the guards — the tests that
exist to stop one class of mistake recurring — and what each is for.

## Releases

The release workflow is started by hand on a `v*` tag. It builds binaries for Linux, macOS and Windows, attaches them
to a GitHub Release, publishes a multi-architecture image to
`ghcr.io/rangertaha/rssa`, and — when a `CARGO_REGISTRY_TOKEN` secret is
present — publishes the crates to crates.io.

```bash
git tag v0.1.1 && git push origin v0.1.1
gh workflow run release.yml --ref v0.1.1 -f tag=v0.1.1
```

## Layout

```
crates/
  rssa-core/     types, plugin traits, registry, message bus, config
  rssa-store/    SurrealDB: migrations and repositories
  rssa-plugins/  the built-in downloaders, stages, exporters and jobs
  rssa-server/   the engine lanes and the axum API
  rssa-client/   the typed HTTP + SSE client
  rssa/          the binary: CLI, TUI and MCP server
  rssa-desktop/  the Tauri window; outside the workspace, built on its own
docs/            diagram-first documentation
config/          a sample feed list; the default config is in rssa-core/config
```

## License

GNU General Public License, version 3 — see [LICENSE](LICENSE).

rssa is free software: you can redistribute it and/or modify it under the terms
of the GNU General Public License as published by the Free Software Foundation,
version 3.

It is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY;
without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR
PURPOSE. See the GNU General Public License for more details.

### A note on the embedded database

rssa's default store is [SurrealDB](https://surrealdb.com), which is published
under the **Business Source License 1.1** — not an open-source licence, with a
change date of 2030-01-01 after which it becomes Apache-2.0. Its additional use
grant permits any use except offering it as a database service.

rssa's own source is GPL-3.0 and unaffected. A **binary** built from this
repository links SurrealDB in, so anything you redistribute that way carries the
BSL terms too, and BSL's use restriction is a condition GPL-3.0 §7 does not
allow to be added to a GPL work. If you intend to redistribute binaries, that is
worth taking advice on; building from source for your own use is not affected.
