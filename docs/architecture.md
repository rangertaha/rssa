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
3. It ensures the `domain` record exists, creates the `source`, and pushes a
   `SchedulerCmd::Upsert` down a channel.
4. The scheduler re-plans immediately. No restart, no polling.
5. The CLI prints what was created.

## Next

- [Engine](engine.md) — what happens once a schedule fires
- [Messaging](messaging.md) — how the lanes are actually connected
