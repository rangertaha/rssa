# rssa

A global news service in Rust. It crawls news sites on a schedule, extracts
what it finds by rules you can edit, and builds a **typed entity graph** — the
articles, and the people, organisations and places they are about.

Modular and plugin-based throughout, with an embedded database and an
htop-shaped terminal interface.

![rssa system architecture](docs/diagrams/architecture.svg)

One process owns the engine and the embedded SurrealDB database. The CLI and the
TUI are HTTP clients of it — so there is only ever one writer, and pointing
either at a remote machine costs a flag.

## The engine

![The rssa engine lanes](docs/diagrams/engine.svg)

Five lanes carry the work, joined by tokio channels, with three more watching. Every box is a plugin, selected by name in
`config.toml`; `surrealdb` is an exporter with no special status. A URI can be
fetched by several downloaders at once, and their results are merged into one
**object** that keeps the best of each.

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
cargo install --path crates/rssa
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

rssa object list
rssa object list --kind article
rssa object list --feed http://example.com/feed
rssa object list --topic 'sports' --unread
rssa object list --starred --limit 10
rssa object show   <id>
rssa object read   <id>
rssa object unread <id>
rssa object star   <id>
rssa object unstar <id>

rssa seed --from feeds.json --verify -o seed.jsonl
rssa import seed.jsonl

rssa job list                            # what this build can run
rssa run fold-observations               # returns as soon as it starts
rssa run incomplete-objects --wait       # ...or wait and print the outcome
rssa run deep-crawl -a url=https://example.com -a depth=2
rssa job runs deep-crawl                 # what each invocation did

rssa topic list
rssa topic create 'sports'
rssa topic create 'sports' -d 'matches, results, transfers'
rssa topic update 'sports' -d 'the good bits'
rssa topic update 'sports' --clear   # drop the description
rssa topic rename 'sports' 'politics'
rssa topic remove 'sports'

rssa object tag   <id> 'sports'
rssa object untag <id> 'sports'

rssa search 'btc news'
rssa search 'btc' --topic 'sports politics'

rssa plugin list

# TUI API client
rssa

# Desktop app: the same engine, in the background, with a window.
# See crates/rssa-desktop/README.md — it is built separately.

# Serve the news service to an AI agent over MCP, on stdin/stdout.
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

### Jobs

Work that runs **outside** the crawl, on its own budget. The engine is built for
time to first item — a 30-second job timeout, bounded channels, per-host
politeness — and a job is the opposite of that in every respect: it may take an
hour, sweep the whole graph, or call a model. The boundary that makes both safe
is that **the engine never waits on a job**.

| | |
|---|---|
| `fold-observations` | Folds run history into per-URI observations before retention deletes it |
| `optimise-schedule` | Learns the best time to crawl each URI and writes it back |
| `deep-crawl` | Walks a site and caches the pages, with no pipeline — the corpus you write rules against |
| `analyse-corpus` | Reads that corpus and proposes URI patterns and rules |
| `incomplete-objects` | Which properties are absent, per type — what rule to write next |
| `orphan-sweep` | Promoted objects nothing points at any more |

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
- **A pipeline** that keys every item and drops what is already stored before
  it becomes an object, then canonicalizes URLs and detects language.
- **Pluggable exporters** — SurrealDB, NATS, JSONL and webhooks, all at once if
  you like.
- **An MCP server** — `rssa mcp` gives an AI agent 25 tools over the same API,
  with a `--read-only` mode that serves only the ten that read. See
  [docs/mcp.md](docs/mcp.md).
- **Topics** — tags you create and apply by hand, from the CLI or the TUI's
  picker. Nothing derives them.
- **Full-text search** with BM25 ranking and topic scoping.
- **Full-article extraction** — an optional stage that fetches each article and
  recovers the body its feed truncated.
- **Retention** — configurable pruning of objects and run history, so the
  database does not grow without bound. Starred objects are never deleted.
- **A live TUI** driven by a server-sent event stream, not by polling.

## Documentation

Diagram-first, in [`docs/`](docs/README.md):

| | |
|---|---|
| [Architecture](docs/architecture.md) | The process boundary, and why the clients are thin |
| [Engine](docs/engine.md) | The five lanes, the three watchers, and shutdown ordering |
| [Messaging](docs/messaging.md) | Channel topology, message types, backpressure |
| [Plugins](docs/plugins.md) | The registry, the three traits, writing your own |
| [Downloaders](docs/downloaders.md) | `feed`, `html`, `jsonapi`, and discovery |
| [Pipeline](docs/pipeline.md) | Merge semantics and the stage chain |
| [Scheduler](docs/scheduler.md) | Several schedules per feed, jitter, backoff |
| [Data model](docs/data-model.md) | Tables, indexes, and what they guarantee |
| [Configuration](docs/config.md) | `config.toml`, and where it is found |
| [WebSub](docs/websub.md) | Push instead of polling, and why only a verified subscription stops one |
| [Import and export](docs/portable.md) | The portable format, and why everything is keyed by natural identity |
| [HTTP API](docs/api.md) | Endpoints and the live event stream |
| [TUI](docs/tui.md) | Screen layout and key bindings |
| [Extending rssa](docs/contributing.md) | Standards, guards, and how to add a plugin |

## Writing a plugin

```rust
use rssa_core::plugin::*;

#[async_trait::async_trait]
impl Exporter for MyExporter {
    async fn export(&self, batch: &Batch) -> rssa_core::Result<ExportReport> {
        // …
        Ok(ExportReport::exported(batch.objects.len()))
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

The end-to-end suite in
`crates/rssa-server/tests/e2e.rs` boots a
real server against an in-memory database, serves real documents from a local
origin, and drives the whole thing through the real HTTP client — the same path
`rssa feed create` takes. It covers fetching, deduplication, merging across two
downloaders, discovery, backoff, search, topics and the API's error messages,
and runs in under a second.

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
  rssa-plugins/  the built-in downloaders, stages and exporters
  rssa-server/   the engine lanes and the axum API
  rssa-client/   the typed HTTP + SSE client
  rssa/          the binary: CLI and TUI
migrations/      *.surql, embedded at compile time
docs/            diagram-first documentation
config/          the commented default config.toml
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
