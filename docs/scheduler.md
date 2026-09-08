# Scheduler

![How the scheduler plans fetches](diagrams/scheduler.svg)

## Several schedules per feed

The unit of scheduling is a **(source, schedule) pair**, not a source. This is
what makes the README's example mean what it looks like it means:

```bash
rssa feed create http://example.com/feed -s '@hourly' -s '@daily'
```

Two expressions, two independent timers, in one heap ordered by fire time.
Neither moves the other.

## Expressions

| Form | Example | Meaning |
|---|---|---|
| cron, 5 fields | `*/15 * * * *` | standard cron |
| cron, 6 fields | `0 */5 * * * *` | leading field is seconds |
| macro | `@hourly` | as in crontab(5) |
| interval | `@every 90s` | fixed period, humantime durations |

Supported macros: `@yearly` / `@annually`, `@monthly`, `@weekly`, `@daily` /
`@midnight`, `@hourly`.

An expression that will not parse is rejected by the API, so the error reaches
the person who typed it. If one somehow gets into the database, the scheduler
skips *that expression* with a warning and keeps the URI's others — one bad
string should not silently stop a feed.

## Why hand-rolled

The loop is a `BinaryHeap` over `croner`, not a scheduling crate. Owning it is
what makes the three requirements cheap:

- several schedules per URI is just several heap entries;
- live add and remove is a `select!` arm on a command channel;
- and the whole thing is testable under `tokio::time::pause()` — the tests in
  [`scheduler.rs`](../crates/rssa-server/src/engine/scheduler.rs) assert exact
  fire times without a clock, a database or a network.

## Rescheduling does not drift

When a timer fires, the next occurrence is computed from the time it was
**planned** for, not from the moment it actually ran. A tick that arrives 45
seconds late still puts the next fire on the hour. Anchoring to "now" instead
would let an hourly feed slide later and later all day.

## Jitter

```toml
[scheduler]
jitter = "30s"
```

Each source's fire time is offset by up to `jitter`, derived from a hash of its
id rather than from a random number. So the offset is **stable across
restarts** — a feed's schedule stays predictable — while still stopping a
thousand `@hourly` feeds from stampeding on the stroke of the hour.

## Backoff

A URI that keeps failing is retried ever less often:

```toml
[scheduler.backoff]
base   = "1m"
max    = "6h"
factor = 2.0
```

`base × factor^(failures−1)`, capped at `max`. The source keeps its place in the
rotation — its timers still fire — but the fetch is suppressed until
`backoff_until` passes. One success clears the whole thing: count, deadline and
recorded error.

`rssa feed fetch <url>` ignores backoff entirely. When you are fixing a feed you
do not want to wait six hours to find out whether it worked.

## Catching up after downtime

```toml
[scheduler]
catch_up_on_start = true
```

On startup, a source whose `next_run` has already passed is fetched once
immediately rather than waiting for its next occurrence — which for a `@daily`
feed could be most of a day away.

## Next

- [Engine](engine.md) — what happens to the job once it is emitted
- [Configuration](config.md) — every knob above, in context

## A subscribed feed is not scheduled at all

`Uri::is_runnable` refuses a feed with a live WebSub subscription, so it never
enters the planner's heap. That is the point of push rather than a side effect:
see [WebSub](websub.md) for the state machine and for why only `active` counts.

## How many feeds the defaults carry

The shipped seed makes 1,661 feeds an ordinary number, so the question is
whether the defaults survive it. **They do, with roughly a 2× margin**, and the
arithmetic is worth writing down because the failure would be quiet.

Jitter spreads the stampede but does not reduce it: `@hourly` with a 30-second
window means every feed fires inside that window, so the **peak arrival rate is
the population divided by the jitter**, not by the hour.

| Feeds | Peak arrivals | Worst single second |
|---|---|---|
| 300 | 10/s | 15 |
| 1,661 | 55/s | 70 |
| 16,486 | 550/s | 620 |

Against that, the lane drains `max_concurrent` fetches at a time. Measured on
real feeds, a saturated lane sustained about **2.5 fetches per second per
concurrent slot** — so the stock 16 slots drain roughly 40/s, and the queue
absorbs the difference for as long as the burst lasts.

At 1,661 feeds that is 55/s arriving against 40/s draining for 30 seconds:
about 450 jobs queued at the peak, against a capacity of 1,024. It holds. At ten
times that it would not, and the fix is to widen `jitter` — the queue depth in
`/metrics` is what tells you, and `rssa_queue_depth` approaching
`rssa_queue_capacity` is the signal to act on.

**Measured, 300 feeds firing every minute:** with the shipped defaults the queue
never left zero and nothing was dropped. With a deliberately under-provisioned
lane — 2 concurrent, a 64-deep queue — the queue sat full and 286 runs were
dropped, loudly. Both are correct: a lane that cannot keep up should say so.

That second measurement only became possible after the download lane was fixed
to take a job from the channel *when it has room to run it*. It used to take
every job immediately and spawn a task that then waited on a semaphore, so the
backlog was real and sat somewhere nothing counted — see
[Engine](engine.md#backpressure).
