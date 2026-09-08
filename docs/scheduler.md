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
