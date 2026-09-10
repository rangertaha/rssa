# rssa documentation

A news crawler in Rust: fetches feeds and pages on a schedule and stores what
they yield as **events** — one per story, keyed by its URL.

Every page here opens with a diagram and explains it underneath. Nothing is
introduced in prose that you have not already seen drawn.

## The two pictures worth knowing

**One process owns everything.** The CLI and the TUI are HTTP clients; the
server owns the engine and the embedded database, so there is only ever one
writer.

![rssa system architecture](diagrams/architecture.svg)

**The engine is five lanes of plugins**, joined by tokio channels. A scheduler
fires, downloaders fetch, their results are assembled into events, a pipeline
of stages transforms, and every enabled exporter receives the result.

![The rssa engine lanes](diagrams/engine.svg)

## Pages

| Page | What it covers |
|---|---|
| [Architecture](architecture.md) | The process boundary, why the clients are thin, and the shape the engine follows |
| [Engine](engine.md) | The five lanes, the three watchers, and shutdown ordering |
| [Messaging](messaging.md) | Channel topology, message types, backpressure |
| [Plugins](plugins.md) | The registry, the three traits, writing your own |
| [Downloaders](downloaders.md) | `feed`, `html`, `jsonapi`, and discovery |
| [Pipeline](pipeline.md) | How an item becomes an event, and the stage chain |
| [Scheduler](scheduler.md) | Several schedules per feed, jitter, backoff |
| [Data model](data-model.md) | Tables, indexes, and what they guarantee |
| [Configuration](config.md) | `config.toml`, and where it is found |
| [WebSub](websub.md) | Push instead of polling: discovery, the state machine, renewal |
| [Import and export](portable.md) | The portable format, natural keys, and what a selection drags in |
| [HTTP API](api.md) | Endpoints and the live event stream |
| [TUI](tui.md) | Screen layout and key bindings |
| [MCP](mcp.md) | Serving the news crawler to AI agents, and the tool list |
| [Desktop app](../crates/rssa-desktop/README.md) | Running the engine in the background, with a window |
| [Extending rssa](contributing.md) | The standards this project keeps, the guards, and how to add a plugin |

## Quick start

```bash
# Run the daemon. It writes /etc/rssa/config.toml on first run, or
# ~/.config/rssa/config.toml when /etc is not writable.
rssa server

# Track a feed on two schedules.
rssa feed create https://news.ycombinator.com/rss -s '@hourly' -s '@daily'

# See what is happening.
rssa feed list
rssa event list --unread
rssa search 'btc news'

# Or watch it live.
rssa
```

## Diagram sources

The diagrams are hand-authored SVG in [`diagrams/`](diagrams/). They carry no
external references, so they render anywhere, and they define a dark palette
under `prefers-color-scheme`, so they stay legible in either theme.
[`diagrams/theme.css`](diagrams/theme.css) is the reference copy of the palette;
each file inlines it, because an SVG loaded through an `<img>` cannot fetch an
external stylesheet.

`rssa` and `rssa.png` in the repository root are the original hand-drawn sketch
(a Dia document and its export), kept as a record of where the design came from.
Neither is on any build path.
