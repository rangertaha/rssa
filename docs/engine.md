# The engine

![The rssa engine lanes](diagrams/engine.svg)

Seven tasks: four lanes that carry the work, and three that watch it. The lanes
are connected only by channels — no lane calls the next one directly.

| Lane | Task | Responsibility |
|---|---|---|
| Scheduler | [`scheduler.rs`](../crates/rssa-server/src/engine/scheduler.rs) | Decide *when*, emit a `FetchJob` |
| Downloaders | [`download.rs`](../crates/rssa-server/src/engine/download.rs) | Run every downloader a source names, concurrently, then assemble the run ([`runs.rs`](../crates/rssa-server/src/engine/runs.rs)): parse each raw item into an event with the URI's rules on the document, drop what the store already holds, emit one batch |
| Pipeline | [`pipeline.rs`](../crates/rssa-server/src/engine/pipeline.rs) | Run the configured stages, in order, over the batch's events |
| Exporters | [`export.rs`](../crates/rssa-server/src/engine/export.rs) | Hand the events to every enabled exporter |

Three further tasks sit outside the flow. The
[bookkeeper](../crates/rssa-server/src/engine/bookkeeper.rs) subscribes to the
event bus rather than being called by a lane. It writes down what
happened: the `run` record, the URI's status, and the backoff a failing feed
has earned. Keeping it out of the lanes means every write to a URI's outcome
fields has exactly one author, so they cannot be updated from two directions and
disagree.

The [retention sweep](../crates/rssa-server/src/engine/retention.rs) prunes aged
rows on a timer, and the metrics lane publishes the counters the TUI's meters
run on — and reports a plugin whose health has changed, which is why that event
has a publisher at all.

## Why there is no merge lane

There was one. It consumed a `DownloadResult` channel, kept a map of runs in
flight and counted reports against an expected total, purely to rediscover
when a run was complete. The download task that spawned a run's downloaders
already knows that — it drains them itself — so it assembles the batch in place
and the channel, the map and the counting are gone.

What is left is genuinely necessary and lives in `runs::Assembly`: a URI naming
`-d feed -d html` produces two outcomes, and the run's status depends on both.
"Every downloader has reported" counts **reports, not events**: a 304 has
reported and contributed nothing, and that is the normal steady state of a
polled feed. Merging two contributions to one article is not part of it —
they meet at the store, where `Events::store` folds them by URL: a fixed
field is replaced only by a non-empty value, `extra` is joined key by key,
`provenance` is unioned. One code path, whether the two arrived in one batch
or a week apart.

## Concurrency

Two limits, for two different reasons:

- **Global** (`scheduler.max_concurrent`) bounds total work, so the engine's
  resource use is a number you choose rather than a number your feed list
  implies.
- **Per host** (`scheduler.per_host_concurrent`) is politeness. Twenty feeds on
  one publisher should not mean twenty simultaneous connections to it.

Both permits are held for the whole fetch, and each downloader runs under
`scheduler.timeout`, so one hung connection cannot occupy a slot indefinitely.

**The per-host permit is taken first.** Taking the global one first meant a task
could hold it while queuing for a host permit, so twenty feeds on one publisher
took the whole global budget while two fetches were actually on the wire —
head-of-line blocking for every unrelated host, and a TUI meter reading full
while the engine was idle, since that counts global permits. Waiting for the
cheap, contended limit before claiming the scarce one is what makes the two
numbers mean what they say.

Each downloader's outcome is absorbed from the job's **join loop**, not from
inside its task. A task that ends without reporting — a panic, an early return
— is reported by the join loop as a failure of ours, so a run can never wait for
a report that will not come: no `RunFinished` missing, no `run` row stuck at
`running`. Absorbing from the join loop makes "every downloader reports exactly
once" a property of the structure rather than of every path through the task
body.

## Shutdown

**Two things watch the cancellation token, and both of them are things that
*start* work.** The scheduler stops emitting jobs; the downloader lane stops
accepting them and abandons the fetches already in flight. Everything after
those two lives exactly as long as its input — `pipeline::run` and
`export::run` do not even take a token — because shutdown is a cascade of
channel closures, not a broadcast.

That is not an incidental detail. Three separate attempts had a later lane leave
on the token instead, and every one of them lost work:

- The merge task that used to sit between download and pipeline left on the
  token and dropped the results of fetches that were still being reported, and
  the run row stayed `running` forever.
- The pipeline and exporter lanes then did the same thing behind a `try_recv`
  drain, which looks like it prevents exactly that and does not: `try_recv` sees
  only what is *already buffered*, and the downloader lane reports its abandoned
  fetches microseconds **after** cancellation. The last batch of every shutdown
  was discarded, with no `RunFinished`.

The rule and its history are written down at
[`engine::lane`](../crates/rssa-server/src/engine/lane.rs), next to the helper
that makes following it practical, because it has been got wrong more than once.

### Bounding the work without stopping the lane

Shutdown still cannot take forever — the `extract` stage makes a network call
per event. So the bound is on the *work*, not on the loop: `lane::drain_budget`
hands the pipeline a token that stays live until shutdown begins and for three
seconds after it. The stages watch that; the receive loop watches nothing.

A chain that runs out of budget returns an **error**, not the half-processed
batch it happens to be holding. Returning the batch is what an earlier version
did: events that had skipped stages were stored and exported as they were,
and the source was penalised with backoff for a shutdown that was ours. The run
is recorded as `Skipped`, which the bookkeeper leaves out of the failure
count.

### The order

1. The API stops accepting connections, and the SSE streams end.
2. The token is cancelled. The scheduler stops emitting jobs and returns; the
   downloader lane stops accepting them, abandons its in-flight fetches and
   waits for each to report. An abandoned fetch reports `Error::Cancelled`,
   which is deliberately **not** a failure: counting it as one gave every feed
   mid-fetch at restart a failure and a backoff, so a restart loop walked
   healthy sources up the curve.
3. Returning drops the scheduler's sender, which closes the downloader lane's
   input. That closure cascades: each lane finishes what it holds, returns, and
   closes the next one's input in turn. Work already in flight is finished, not
   discarded.
4. Every exporter's `flush()` is called on the way out, so a buffering exporter
   writes out.
5. If the lanes have not finished within ten seconds, the engine says so and
   moves on. The three-second stage budget sits comfortably inside that, so a
   lane that spends all of it still returns on its own.
6. **Only then** is the bookkeeper released, via a separate `lanes_done` signal,
   and given five seconds more. It has to outlive the lanes it records for,
   because they publish run completions as they drain — stopping it alongside
   them dropped exactly the records the drain existed to write.

The periodic watchers — retention and the metrics sampler — do watch the token,
like the scheduler: they too are timers that start work rather than lanes that
carry it.

## Next

- [Messaging](messaging.md) — the channels themselves
- [Pipeline](pipeline.md) — how a run becomes events, and the stage chain
- [Scheduler](scheduler.md) — how firing times are decided

## Backpressure

The download lane takes a job off the channel **only when it has room to run
it** — the `recv` arm is guarded on the spawned set being smaller than
`max_concurrent`, and `biased` puts the reap arm first so a full set drains
before the lane looks at the channel again.

That one guard is what makes three other things true, and all three were false
without it:

- **`queue_depth` is the backlog.** The lane used to empty the channel as fast
  as the scheduler filled it and spawn a task per job, which then waited on the
  per-host and global semaphores. The work still waited; it waited somewhere
  nothing was counting. An operator saw an idle engine while every run took a
  minute.
- **`[engine].fetch_jobs` bounds something.** Its own documentation says to
  raise it if jobs are being dropped, and `JobDropped { QueueFull }` could
  essentially never fire.
- **A run's duration is the fetch.** `RunStarted` is published inside the task,
  so a publisher answering in 200ms was recorded as a 60-second run — which
  makes the run history useless for finding a slow one.

Dropping a job when the queue is full is the right answer for a lane that cannot
keep up; the defect was that it never happened and the work piled into memory
instead. See [Scheduler](scheduler.md#how-many-feeds-the-defaults-carry) for the
measured capacity.