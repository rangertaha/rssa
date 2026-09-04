# The engine

![The rssa engine lanes](diagrams/engine.svg)

Five tasks, each owning one stage of the work, connected only by channels. No
lane calls the next one directly.

| Lane | Task | Responsibility |
|---|---|---|
| Scheduler | [`scheduler.rs`](../crates/rssa-server/src/engine/scheduler.rs) | Decide *when*, emit a `FetchJob` |
| Downloaders | [`download.rs`](../crates/rssa-server/src/engine/download.rs) | Run every downloader a source names, concurrently |
| Merge | [`merge.rs`](../crates/rssa-server/src/engine/merge.rs) | Wait for all of them, fold their items into one set |
| Pipeline | [`pipeline.rs`](../crates/rssa-server/src/engine/pipeline.rs) | Run the configured stages in order |
| Exporters | [`export.rs`](../crates/rssa-server/src/engine/export.rs) | Hand the result to every enabled exporter |

A sixth task, the [bookkeeper](../crates/rssa-server/src/engine/bookkeeper.rs),
subscribes to the event bus rather than sitting in the flow. It writes down what
happened: the `run` record, the source's status, and the backoff a failing feed
has earned. Keeping it out of the lanes means every write to a source's outcome
fields has exactly one author, so they cannot be updated from two directions and
disagree.

## Why merge is a task and not a stage

A stage sees one batch. The merge has to join *across* downloader results for
the same run — which is exactly what the fan-in in the diagram is — so it cannot
be a stage. It keys pending results by run id and holds them until every
downloader that job named has reported.

"Has reported" counts **reports, not items**. A downloader that returns nothing
— a 304, or a feed with no entries — has still reported, and that is the normal
steady state of a polled feed. Completing on the count of contributions instead
would leave those runs open forever and grow the pending map on every poll.

## Concurrency

Two limits, for two different reasons:

- **Global** (`scheduler.max_concurrent`) bounds total work, so the engine's
  resource use is a number you choose rather than a number your feed list
  implies.
- **Per host** (`scheduler.per_host_concurrent`) is politeness. Twenty feeds on
  one publisher should not mean twenty simultaneous connections to it.

Both permits are held for the whole fetch, and each downloader runs under
`scheduler.timeout`, so one hung connection cannot occupy a slot indefinitely.

## Shutdown

One `CancellationToken` reaches every task. On SIGINT or SIGTERM:

1. The API stops accepting connections.
2. The token is cancelled; the scheduler stops emitting jobs first.
3. Each lane finishes what it holds and closes its output, so the ones
   downstream drain in order.
4. Every exporter's `flush()` is called — a buffering exporter gets to write out.
5. If that has not finished in ten seconds, the engine says so and stops anyway.

## Next

- [Messaging](messaging.md) — the channels themselves
- [Pipeline](pipeline.md) — merge semantics and the stage chain
- [Scheduler](scheduler.md) — how firing times are decided
