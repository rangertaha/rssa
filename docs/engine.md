# The engine

![The rssa engine lanes](diagrams/engine.svg)

Eight tasks: five lanes that carry the work, and three that watch it. The lanes
are connected only by channels — no lane calls the next one directly.

| Lane | Task | Responsibility |
|---|---|---|
| Scheduler | [`scheduler.rs`](../crates/rssa-server/src/engine/scheduler.rs) | Decide *when*, emit a `FetchJob` |
| Downloaders | [`download.rs`](../crates/rssa-server/src/engine/download.rs) | Run every downloader a source names, concurrently |
| Merge | [`merge.rs`](../crates/rssa-server/src/engine/merge.rs) | Wait for all of them, fold their items into one set |
| Pipeline | [`pipeline.rs`](../crates/rssa-server/src/engine/pipeline.rs) | Run the configured stages in order |
| Exporters | [`export.rs`](../crates/rssa-server/src/engine/export.rs) | Hand the result to every enabled exporter |

Three further tasks sit outside the flow. The
[bookkeeper](../crates/rssa-server/src/engine/bookkeeper.rs) subscribes to the
event bus rather than being called by a lane. It writes down what
happened: the `run` record, the source's status, and the backoff a failing feed
has earned. Keeping it out of the lanes means every write to a source's outcome
fields has exactly one author, so they cannot be updated from two directions and
disagree.

The [retention sweep](../crates/rssa-server/src/engine/retention.rs) prunes aged
rows on a timer, and the metrics lane publishes the counters the TUI's meters
run on — and reports a plugin whose health has changed, which is why that event
has a publisher at all.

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

**Only the scheduler watches the cancellation token.** Every lane after it lives
exactly as long as its input — `merge::run` does not even take a token. That is
not an incidental detail: two earlier attempts had the lanes leave on the token
instead, and both lost work. The download lane deliberately waits for its
in-flight fetches before returning, so a fetch outstanding at SIGTERM reports
*after* cancellation; a merge task that had already left on the token dropped
that result, and the run row stayed `running` forever.

On SIGINT or SIGTERM:

1. The API stops accepting connections, and the SSE streams end.
2. The token is cancelled. The scheduler stops emitting jobs and returns.
3. Returning drops its sender, which closes the downloader lane's input. That
   closure cascades: each lane finishes what it holds, returns, and closes the
   next one's input in turn. Work already in flight is finished, not discarded.
4. Every exporter's `flush()` is called on the way out, so a buffering exporter
   writes out.
5. If the lanes have not finished within ten seconds, the engine says so and
   moves on.
6. **Only then** is the bookkeeper released, via a separate `lanes_done` signal,
   and given five seconds more. It has to outlive the lanes it records for,
   because they publish run completions as they drain — stopping it alongside
   them dropped exactly the records the drain existed to write.

## Next

- [Messaging](messaging.md) — the channels themselves
- [Pipeline](pipeline.md) — merge semantics and the stage chain
- [Scheduler](scheduler.md) — how firing times are decided
