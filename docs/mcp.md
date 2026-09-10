# MCP: the news service as agent tools

![rssa system architecture](diagrams/architecture.svg)

`rssa mcp` speaks the [Model Context Protocol] over stdin and stdout, so an AI
agent can read what rssa has collected and manage what it collects. It is
another client of the same [HTTP API](api.md) — the picture above does not
change, an MCP client is simply one more box on the left. Nothing about it
touches the database directly, and it can do exactly what a person at the
terminal can do, no more.

```
agent  ⇄  rssa mcp  ⇄  HTTP  ⇄  rssa server  ⇄  SurrealDB
        (stdio, JSON-RPC)
```

## Connecting

Claude Code:

```bash
claude mcp add rssa -- rssa mcp
```

Anything that takes the usual JSON:

```json
{
  "mcpServers": {
    "rssa": { "command": "rssa", "args": ["mcp"] }
  }
}
```

The daemon must be running (`rssa server`). The server address and token come
from the same places the CLI reads them — `--server`, `--token`, `RSSA_SERVER`,
`RSSA_TOKEN` — so a remote daemon is `rssa mcp --server https://…` with
`RSSA_TOKEN` in the client's environment.

Logs go to **stderr**, which is where an MCP client shows them. stdout is the
protocol and carries nothing else. `RSSA_LOG=debug` turns them up.

## Read-only mode

```bash
rssa mcp --read-only
```

serves only the ten tools that read. Use it when the agent's job is to
summarise, search or report and it has no business changing what is tracked.

The filter is the tools' own `readOnlyHint` annotation — the one the protocol
already defines and clients already show users before approving a call — not a
second list of names kept in step by hand. A tool that has not declared itself
a reader is therefore **excluded**, which is the safe direction: forgetting the
annotation costs a tool in read-only mode rather than handing an agent a delete
it was told it could not have. A test in `crates/rssa/src/mcp.rs` fails the
build when a tool omits the annotation entirely.

## The tools

Reading, all available under `--read-only`:

| Tool | What it does |
|---|---|
| `list_feeds` | The tracked feeds, with schedules, health and object counts. Narrow by `domain`, `status`, `filter` |
| `get_feed` | One feed in full, including its extraction rules and last error |
| `feed_runs` | Recent fetches of a feed: when, how long, what came back, what failed |
| `list_domains` | The sites feeds have been found on |
| `list_objects` | Stored objects, newest first, by `kind`, `feed`, `topic`, `unread`, `starred`, with `limit`/`offset` |
| `get_object` | One object in full, with every property, its topics and its provenance |
| `search` | Ranked full-text search, optionally within a topic |
| `list_topics` | The topic vocabulary: names, slugs, descriptions |
| `list_plugins` | The downloader, stage and exporter plugins this build has |
| `stats` | Counters, queue depths and health for the running daemon |
| `list_mappings` | The review queue: values items carried and what the [classifier](classifier.md) made of each, with the nearest candidates |
| `get_mapping` | One mapping in full: where it was seen, its topics, its candidates, the prediction |
| `classifier` | The models — trained or not, on how many reviews, how accurate — and the queue's size |

Writing:

| Tool | What it does |
|---|---|
| `create_feed` | Track a new feed, optionally fetching it at once |
| `update_feed` | Replace a feed's schedules or downloaders, enable or disable it |
| `set_feed_rules` | Replace a feed's [extraction rules](pipeline.md); every expression is compiled before anything is stored, and an empty list needs `clear: true` |
| `fetch_feed` | Fetch now, ignoring the schedule and any backoff |
| `scan_domain` | Discover the feeds a site advertises and track them |
| `set_domain_enabled` | Switch a whole site, and every feed beneath it |
| `set_object_flags` | Mark an object read/unread and starred/unstarred; the two are independent |
| `tag_object`, `untag_object` | Put a topic on an object, or take it off |
| `review_mapping` | Say what a value means: `valid` with a `target` or a `kind` (+`relation`), or `valid: false`. Applied at once; refused if the catalog cannot apply it |
| `train_classifier` | Refit the classifier on every reviewed mapping; a fit replaces the live model only if it is not worse held-out |
| `create_topic`, `describe_topic`, `rename_topic` | Manage the vocabulary. A rename keeps every object's tag |

Destructive — these delete data, and are annotated `destructiveHint` so a client
can ask before running them:

| Tool | What it does |
|---|---|
| `remove_feed` | Stop tracking a feed **and delete the objects only it found** — one another feed also found, or an article elsewhere still links to, stays |
| `remove_domain` | Remove a site and every feed beneath it, and the objects only those feeds found |
| `remove_topic` | Delete a topic and take it off every object carrying it |

## Errors

A 4xx from the API comes back as `invalid_params`: a feed the agent invented, a
schedule it mistyped, an extraction rule that does not compile. That is the
agent's mistake to correct, and the message says what is wrong in the same
words the CLI would print. Anything else — the daemon down, a timeout — is an
internal error, which tells the agent the problem is not its arguments.

## Adding a tool

One method in the `#[tool_router]` block of `crates/rssa/src/mcp.rs`. Its doc
comment becomes the description the agent reads and its argument struct becomes
the JSON Schema, so there is no registry to update and no schema to write:

```rust
/// Recent fetches of a feed: when, how long, what came back, what failed.
#[tool(annotations(read_only_hint = true, title = "Feed run history"))]
async fn feed_runs(
    &self,
    Parameters(args): Parameters<RunsArgs>,
) -> Result<CallToolResult, ErrorData> {
    let runs = self
        .client
        .feed_runs(&args.feed, args.limit.unwrap_or(20))
        .await
        .map_err(failed)?;
    ok(runs)
}
```

Two things are on you, and both are checked by tests in that file: annotate it
(`read_only_hint` for a reader, `destructive_hint` for anything that removes
data), and add a row for it to the tables above.

Argument and result types come from `rssa-core` and `rssa-client` rather than
being restated for the schema — `ExtractRule`'s own doc comment is what an agent
reads when it writes an extraction rule, which is why `set_feed_rules` needed no
prose of its own. A second definition shaped for the schema would drift from the
one the daemon stores.

## Next

- [HTTP API](api.md) — what every tool is really calling
- [Pipeline](pipeline.md) — extraction rules, and what the stages do

[Model Context Protocol]: https://modelcontextprotocol.io
