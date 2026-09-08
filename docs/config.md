# Configuration

`rssa server` reads one TOML file. Feeds are **not** in it — they live in the
database and are managed with `rssa feed`. This file configures the daemon.

## Where it is found

First match wins:

1. `--config <path>` — must exist; a typo is an error, not a silent fallback.
2. `$RSSA_CONFIG` — same rule.
3. `/etc/rssa/config.toml`
4. `~/.config/rssa/config.toml`

If none exists, one is created: `/etc/rssa/` is tried first, and the per-user
directory is the fallback when `/etc` is not writable — which is the ordinary
case for `cargo run`. The daemon logs which it chose at startup, so there is
never any doubt about which file is in effect.

The data directory ladders the same way: `/var/lib/rssa`, falling back to
`~/.local/share/rssa`. A relative `database.url` resolves against it.

```bash
rssa server --check    # print the resolved config and both paths, then exit
```

## Layering

Defaults → the file → `RSSA_*` environment variables → command-line flags.

```bash
RSSA_SCHEDULER__MAX_CONCURRENT=32 rssa server
```

`__` descends into a table. Four names are reserved for the tool itself and are
**not** read as config keys: `RSSA_CONFIG`, `RSSA_SERVER`, `RSSA_TOKEN`,
`RSSA_LOG`.

## Reference

```toml
[server]
listen = "127.0.0.1:8787"
# token = "…"   # required if `listen` is not loopback

[database]
# surrealkv://db   pure Rust, the default, relative to the data directory
# rocksdb://db     needs the `rocksdb` cargo feature
# memory           ephemeral, for testing
# ws://host:8000   an external SurrealDB server — the way past one machine;
#                   see docs/architecture.md for what it does and does not solve
url       = "surrealkv://db"
namespace = "rssa"
database  = "rssa"

[scheduler]
max_concurrent      = 16     # fetches in flight, all sources
per_host_concurrent = 2      # politeness, per publisher
jitter              = "30s"  # stable per-URI offset
timeout             = "30s"  # per downloader
default_schedules   = ["@hourly"]
default_downloaders = ["feed"]
catch_up_on_start   = true

[scheduler.backoff]
base = "1m"
max  = "6h"
factor = 2.0

[http]
user_agent      = "rssa/0.1.1"
timeout         = "20s"
connect_timeout = "10s"
max_redirects   = 5       # each hop is robots-checked; see docs/downloaders.md
respect_robots  = true    # enforced, not merely recorded — see docs/downloaders.md
max_body_bytes  = 16777216

[engine]                     # tokio channel capacities — see docs/messaging.md
fetch_jobs       = 1024
download_results = 512
batches          = 256
events           = 1024
scheduler_cmds   = 64

[pipeline]
stages = ["fields", "normalize", "fingerprint", "dedupe", "language"]
# `extract` is available but not in the default chain — see docs/pipeline.md

[retention]              # how long history is kept
objects  = "0s"          # 0 disables; starred objects are never deleted
runs     = "30d"
interval = "6h"

[downloaders.feed]
enabled = true
[downloaders.html]
enabled = true
[downloaders.jsonapi]
enabled = false

[exporters.surrealdb]
enabled = true
[exporters.jsonl]
enabled = false
[exporters.nats]
enabled = false
[exporters.webhook]
enabled = false

[log]
level  = "info"    # error | warn | info | debug | trace
format = "text"    # text | json
```

## Validation

The config is checked at startup, not at the first fetch. Refused outright:

- an unknown key — typos are errors, not silently ignored settings;
- a non-loopback `listen` with no `token` — or a **blank** or under-16-character
  one — which would put an unauthenticated or trivially-guessed write API on the
  network. A blank value is treated as absent everywhere, so
  `RSSA_SERVER__TOKEN=` from an unset shell variable is refused rather than
  silently accepted;
- every exporter disabled, which would fetch objects and discard them;
- a `default_schedules` entry that will not parse;
- a config file named explicitly is not a different installation: `--config`,
  `$RSSA_CONFIG` and the search ladder all give the same data directory for the
  same file, so `rssa server --config ~/.config/rssa/config.toml` opens the
  database `rssa server` opens on its own;
- a `pipeline.stages` entry, or an enabled plugin, that is not registered — the
  error lists what *is* available;
- an empty `pipeline.stages`;
- a zero `scheduler.max_concurrent` or `per_host_concurrent`;
- a `scheduler.backoff.factor` below 1.0, which would shorten the wait each time;
- a zero `[engine]` capacity — tokio's channels panic on one, so catching it
  here is the difference between a config error and a crash at startup;
- a zero `retention.interval` while retention is set to prune something.

## Next

- [Plugins](plugins.md) — what the `[downloaders.*]` and `[exporters.*]` tables select
- [Scheduler](scheduler.md) — what the timing knobs do
