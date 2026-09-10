# Internal messaging

![The tokio channel topology](diagrams/messaging.svg)

The lanes are tasks joined by tokio channels. That is a deliberate choice, not
plumbing: it gives backpressure somewhere to live, lets the TUI watch every hop,
and means a lane can be reasoned about — and tested — on its own.

## The messages

Defined in [`rssa-core/src/bus.rs`](../crates/rssa-core/src/bus.rs).

| Message | Hop | Carries |
|---|---|---|
| `FetchJob` | scheduler → downloaders | The URI, which schedule fired, why |
| `Batch` | downloaders → pipeline → exporters | The run's new events, plus counters accumulated along the way and the reasons for any drops |
| `SchedulerCmd` | API → scheduler | Upsert, remove, fetch-now, reload |
| `Event` | anywhere → everywhere | What just happened, for the bookkeeper and the TUI |

**There is no `DownloadResult` hop any more.** A URI naming several downloaders
used to send one result per downloader to a `merge` task, which kept a map of
runs in flight and counted reports against an expected total before emitting a
batch. All of that was bookkeeping for a hop that did not need to exist:
`run_job` spawns every downloader of one job and drains them itself, so it has
always known when a run is complete. Assembling the run happens there now — see
[`engine/runs.rs`](../crates/rssa-server/src/engine/runs.rs) — and one lane, one
channel and one `HashMap` went with it.

## Backpressure, chosen per hop

This is the part worth understanding, because the three hops behave differently
on purpose.

**Scheduler → downloaders uses `try_send`.** A cron tick must never block. If it
did, one saturated queue would delay every other URI's fire time, and the
schedule would quietly stop meaning what it says. So when the queue is full the
run is dropped, a `JobDropped` event is emitted, and the TUI's queue meter turns
red. Losing one run visibly is better than skewing every schedule invisibly.

**Every hop after it awaits.** Real backpressure: a slow exporter throttles the
pipeline, which throttles fetching. The alternative is an unbounded queue,
which is a memory leak with extra steps.

**Events are lossy.** The bus is a `broadcast`. A subscriber that cannot keep up
is told it lagged and continues from the present. A TUI that misses a frame is a
non-event; a TUI that stalls the engine is not.

## Capacities

```toml
[engine]
fetch_jobs       = 1024   # scheduler → downloaders
batches          = 256    # downloaders → pipeline → exporters
events           = 1024   # the broadcast bus
scheduler_cmds   = 64     # API → scheduler
```

A dropped job says **why**. `JobDropped` carries a `reason`, because the two
causes need different responses and telling an operator to raise a capacity when
the fault was a database read sends them to fix the wrong thing:

| `reason` | Means | Do |
|---|---|---|
| `queue_full` | The fetch queue was full when a timer fired | Raise `engine.fetch_jobs`, or `scheduler.max_concurrent` so it drains faster |
| `source_unreadable` | The URI could not be read from the store | Look at the database, not the capacities |

## Live changes

Schedule changes take effect without a restart. The API writes to the database,
then sends a `SchedulerCmd`. The scheduler's `select!` covers both its sleep and
that channel, so it re-plans the moment the command arrives.

## Next

- [Engine](engine.md) — what each lane does
- [API](api.md) — the SSE stream the events end up on
