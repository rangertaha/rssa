# Architecture

![rssa system architecture](diagrams/architecture.svg)

## One process, two thin clients

`rssa server` is the whole system. It opens the embedded SurrealDB database,
runs the engine, and serves the HTTP API. The CLI and the TUI are clients of
that API and nothing more — they hold no logic, and they never open the
database.

This is not an arbitrary split. An embedded key-value store admits **one
writer**. If `rssa feed create` opened the database directly, it would either
fail while the daemon held it or corrupt the picture the daemon had of its own
state. Making the daemon the sole owner removes the question entirely.

The consequences are worth being explicit about:

- **The TUI needs a running server.** With none, it says so and tells you how to
  start one, rather than opening a screen it cannot fill.
- **Remote works for free.** `--server https://host:8787` or `$RSSA_SERVER`
  points either client at another machine. Nothing else changes.
- **The clients cannot drift apart.** Both go through
  [`rssa-client`](../crates/rssa-client), so a change to the wire format breaks
  or fixes them together.

## Crates

A workspace, not one crate, because `rssa-core` is precisely what a third-party
plugin author depends on — and that dependency should not drag in a database, an
HTTP server and a terminal UI.

| Crate | Holds |
|---|---|
| [`rssa-core`](../crates/rssa-core) | Domain types, the three plugin traits, the registry, the message bus, configuration |
| [`rssa-store`](../crates/rssa-store) | Every line of SurrealQL, and the mapping to and from the core types |
| [`rssa-plugins`](../crates/rssa-plugins) | The built-in downloaders, stages and exporters |
| [`rssa-server`](../crates/rssa-server) | The engine lanes and the axum API |
| [`rssa-client`](../crates/rssa-client) | The typed HTTP + SSE client |
| [`rssa`](../crates/rssa) | The binary: clap CLI and ratatui TUI |

Two boundaries are load-bearing:

**No SurrealDB type escapes `rssa-store`.** The core model uses `String` ids,
`chrono` timestamps and plain `Vec`s. A plugin author never links a database,
and a SurrealDB upgrade touches one crate.

**No plugin depends on the server.** `rssa-core` has no HTTP, no database and no
terminal. Everything a plugin needs is there and nothing else is.

## Where a request goes

`rssa feed create <url> -s '@hourly'`:

1. The CLI resolves the server, builds a `CreateFeed`, and POSTs `/api/v1/feeds`.
2. The API validates the URL and every schedule expression, so a typo in a cron
   string is reported to the person who typed it rather than silently skipped
   later.
3. It ensures the `domain` record exists, creates the `uri`, and pushes a
   `SchedulerCmd::Upsert` down a channel.
4. The scheduler re-plans immediately. No restart, no polling.
5. The CLI prints what was created.

## The shape the engine follows

The engine is Scrapy's shape, because that shape is what a crawler settles
into once it has to be polite and restartable: a **scheduler** decides what is
due; a **downloader** fetches it, wrapped in middlewares that apply robots.txt,
per-host limits and conditional GET; a **parse step** (`to_event`, in the
assembly lane) turns each item a downloader returned into an event, fixed
fields first and everything else into `extra`; **item pipelines** — the
stages — normalize, detect language, extract and validate; and **feed
exporters** write the result wherever it is wanted, the database being one of
them. Naming the parts by their well-known names is what lets a newcomer read
the lanes without a tour. See [Engine](engine.md) for the lanes as they are
actually wired.

## Growing past one machine

The default deployment is one process with an embedded database, and the whole
design leans on that: there is exactly one writer, the store is a function call
rather than a network hop, and the operator has one thing to run.

The first scaling limit is not the crawl. It is that one process owns one
database file, so a second daemon cannot exist. That is the constraint
`[database].url` removes:

```toml
[database]
url      = "ws://surreal.internal:8000"
username = "rssa"
password = "…"
```

Pointing at an external SurrealDB server changes nothing above `rssa-store` —
the repositories and every guard are the same code, because no SurrealDB type
escapes that crate. What it buys is that **several daemons share one
database**: split the two thousand sites between them by domain, and each
crawls its own share while every event lands in the same place. The API, the
TUI and any agent can talk to any of them.

Three things that are not solved by doing it, and are worth knowing before you
do:

- **Nothing partitions the sites for you.** Each daemon crawls what its own
  database says it should, so two daemons sharing a store will both fetch every
  feed. Splitting the work means each having its own idea of which URIs are
  theirs, which is a feature that does not exist yet.
- **The per-host politeness limit is per process.** Two daemons crawling the
  same publisher are twice as rude as one, and neither knows about the other.
- **The embedded store is faster.** Every read becomes a network round trip,
  and the read-per-scheduler-fire that makes backoff and ETags apply is on the
  hot path. This is a capacity trade, not a performance one.

Until those matter, one process with `surrealkv://` is the right answer, and the
upgrade path is a URL.

## Next

- [Engine](engine.md) — what happens once a schedule fires
- [Messaging](messaging.md) — how the lanes are actually connected
