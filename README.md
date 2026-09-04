# rssa

A modular, extensible, plugin-based news aggregation framework in Rust, with an
embedded database and an htop-shaped terminal interface.

![rssa system architecture](docs/diagrams/architecture.svg)

One process owns the engine and the embedded SurrealDB database. The CLI and the
TUI are HTTP clients of it — so there is only ever one writer, and pointing
either at a remote machine costs a flag.

## The engine

![The rssa engine lanes](docs/diagrams/engine.svg)

Four lanes, joined by tokio channels. Every box is a plugin, selected by name in
`config.toml`; `surrealdb` is an exporter with no special status. A URI can be
fetched by several downloaders at once, and their results are merged into one
item that keeps the best of each.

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

# CLI API client
rssa feed list
rssa feed create http://example.com/feed -s '@hourly' -s '@daily'
rssa feed update http://example.com/feed -s '@hourly'
rssa feed remove http://example.com/feed
rssa feed scan   http://example.com      -s '@hourly'

rssa topic list
rssa topic create 'sports'
rssa topic update 'sports' -r football -r goal
rssa topic rename 'sports' 'politics'
rssa topic apply                     # tag already-stored items with topic rules
rssa topic remove 'sports'

rssa search 'btc news'
rssa search 'btc' --topic 'sports politics'

rssa plugin list

# TUI API client
rssa
```

`-s` is repeatable: a feed can carry as many schedules as you like, and each
gets its own timer. Cron expressions, `@hourly`-style macros and `@every 15m`
intervals all work.

## What it does

- **Cron scheduling**, several expressions per feed, with stable per-source
  jitter so a thousand hourly feeds do not stampede on the hour, and exponential
  backoff so a broken feed is not hammered.
- **Conditional fetching** — ETag and Last-Modified are stored and sent, so an
  unchanged feed costs a 304 with no body.
- **Pluggable downloaders** — RSS/Atom/JSON Feed, HTML scraping, and mapped JSON
  APIs, with more than one allowed per URI.
- **Discovery** — `rssa feed scan` finds the feeds a site advertises and tracks
  them as children of the page they were found on.
- **A pipeline** that canonicalizes URLs, fingerprints content, deduplicates
  against the database, detects language and applies topic rules.
- **Pluggable exporters** — SurrealDB, NATS, JSONL and webhooks, all at once if
  you like.
- **Full-text search** with BM25 ranking and topic scoping.
- **A live TUI** driven by a server-sent event stream, not by polling.

## Documentation

Diagram-first, in [`docs/`](docs/README.md):

| | |
|---|---|
| [Architecture](docs/architecture.md) | The process boundary, and why the clients are thin |
| [Engine](docs/engine.md) | The four lanes and what owns which task |
| [Messaging](docs/messaging.md) | Channel topology, message types, backpressure |
| [Plugins](docs/plugins.md) | The registry, the three traits, writing your own |
| [Downloaders](docs/downloaders.md) | `feed`, `html`, `jsonapi`, and discovery |
| [Pipeline](docs/pipeline.md) | Merge semantics and the stage chain |
| [Scheduler](docs/scheduler.md) | Several schedules per feed, jitter, backoff |
| [Data model](docs/data-model.md) | Tables, indexes, and what they guarantee |
| [Configuration](docs/config.md) | `config.toml`, and where it is found |
| [HTTP API](docs/api.md) | Endpoints and the live event stream |
| [TUI](docs/tui.md) | Screen layout and key bindings |

## Writing a plugin

```rust
use rssa_core::plugin::*;

#[async_trait::async_trait]
impl Exporter for MyExporter {
    async fn export(&self, batch: &Batch) -> rssa_core::Result<ExportReport> {
        // …
        Ok(ExportReport::exported(batch.items.len()))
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

## Development

```bash
cargo test --workspace          # unit + integration, against an in-memory database
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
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

MIT OR Apache-2.0
