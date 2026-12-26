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

Every section and option of [`crates/rssa-core/config/config.default.toml`](../crates/rssa-core/config/config.default.toml),
which is the file written on first run. Commented lines are options whose
default is what the daemon does when they are absent; the template carries the
same ones, so anything you can uncomment here exists.

```toml
[server]
listen = "127.0.0.1:8787"
# token = "…"     # required if `listen` is not loopback; at least 16 characters there
# metrics = true  # serve GET /metrics in Prometheus format, outside the bearer token

[database]
# surrealkv://db   pure Rust, the default, relative to the data directory
# rocksdb://db     needs the `rocksdb` cargo feature
# memory           ephemeral, for testing
# ws://host:8000   an external SurrealDB server — the way past one machine;
#                   see docs/architecture.md for what it does and does not solve
url       = "surrealkv://db"
namespace = "rssa"
database  = "rssa"
# username = "root"   # only meaningful for a remote ws:// database
# password = "root"

[scheduler]
max_concurrent      = 16     # fetches in flight, all sources
per_host_concurrent = 2      # ADMISSION: a host's jobs in flight — not politeness
jitter              = "30s"  # stable per-URI offset
timeout             = "60s"  # per downloader; must be at least 2 x http.timeout
default_schedules   = ["@hourly"]
default_downloaders = ["feed"]
catch_up_on_start   = true

[scheduler.backoff]          # base * factor^(failures-1), capped at max
base   = "1m"
max    = "6h"
factor = 2.0

[http]
user_agent        = "rssa/0.1.1"
# user_agents     = ["default"]   # rotate the header only; robots.txt still matches on user_agent
timeout           = "20s"
connect_timeout   = "10s"
max_redirects     = 5       # each hop is robots-checked; see docs/downloaders.md
respect_robots    = true    # enforced, not merely recorded — see docs/downloaders.md
max_body_bytes    = 16777216
per_host_requests = 2       # POLITENESS: what a publisher's server actually sees

[http.cache]                 # the shared response cache every fetch goes through
# enabled        = true
# min_refetch    = "6h"      # never applies to a poll carrying its own validators
# max_entries    = 20000
# max_bytes      = 268435456
# max_body_bytes = 1048576   # larger bodies are revalidated but never stored
# dir = "/var/lib/rssa/httpcache"   # a durable second tier; absent means memory only

[engine]                     # tokio channel capacities — see docs/messaging.md
fetch_jobs     = 1024
batches        = 256
events         = 1024
scheduler_cmds = 64

[pipeline]
stages = ["normalize", "language"]
# `extract`, `fields` and `validate` are available but not in the default
# chain — see docs/pipeline.md

# [pipeline.options.language]
# min_confidence = 0.9        # the detector's own bar for a reliable answer
# min_chars = 40
# only = ["en", "de"]         # empty keeps everything

# [pipeline.options.extract]
# min_content_chars = 600     # only fetch when the stored body is shorter
# concurrency = 4

[downloaders.feed]
enabled = true
[downloaders.html]
enabled = true
[downloaders.jsonapi]
enabled = false
# items_path = "articles"
# [downloaders.jsonapi.headers]   # sent on every fetch; this is where an API key goes
# X-Api-Key = "your-key-here"
# [downloaders.jsonapi.fields]
# title = "headline"
# url = "web_url"
# published = "pub_date"

[exporters.surrealdb]
enabled = true
[exporters.jsonl]
enabled = false
# path = "/var/log/rssa/items.jsonl"
[exporters.nats]
enabled = false
# url = "nats://127.0.0.1:4222"
# subject = "rssa.items"
[exporters.webhook]
enabled = false
# url = "https://example.com/hook"
# batch = true

[seed]                       # populate an EMPTY database with the shipped news sites, all disabled
enabled = true

[retention]                  # how long history is kept
events   = "0s"              # 0 disables; starred events are never deleted
runs     = "30d"
interval = "6h"

[log]
enabled  = true
level    = "info"    # error | warn | info | debug | trace, or a per-target filter
format   = "text"    # text | json
# file   = "default"  # also write to a file; "default" is /var/log/rssa or ~/.local/state/rssa
rotation = "daily"   # never | hourly | daily; only applies when `file` is set

[websub]                     # push delivery; off by default — see docs/websub.md
# enabled = true
# callback_base = "https://rssa.example.com"   # empty leaves WebSub off however `enabled` is set
# lease = "10d"
# renew_before = "1d"
```

## Two per-host limits, and why both

They look like duplicates and are not; deleting either reintroduces a real bug.

| | Counts | Prevents |
|---|---|---|
| `scheduler.per_host_concurrent` | fetch **jobs** | One busy publisher holding every global slot while queuing. It is taken *before* the global permit, so a task never waits for a host slot while occupying a global one. |
| `http.per_host_requests` | **requests** | Opening a hundred connections to one server. A job is not a request: `extract` fetches an article per event, a crawler fetches a page per link, and a redirect or a robots lookup is another request again. |

The second is the one a publisher feels, and it lives inside the HTTP client so
that nothing can route around it by not being a downloader. It sits inside the
cache — a hit sends nothing, so waiting for a slot would be queuing for
permission not to make a request — and outside the robots layer, because a
`robots.txt` lookup *is* a request to that host.

## Validation

The config is checked at startup, not at the first fetch. Refused outright:

- an unknown key — typos are errors, not silently ignored settings;
- a non-loopback `listen` with no `token` — or a **blank** or under-16-character
  one — which would put an unauthenticated or trivially-guessed write API on the
  network. A blank value is treated as absent everywhere, so
  `RSSA_SERVER__TOKEN=` from an unset shell variable is refused rather than
  silently accepted;
- every exporter disabled, which would fetch events and discard them;
- a `default_schedules` entry that will not parse;
- a config file named explicitly is not a different installation: `--config`,
  `$RSSA_CONFIG` and the search ladder all give the same data directory for the
  same file, so `rssa server --config ~/.config/rssa/config.toml` opens the
  database `rssa server` opens on its own;
- a `pipeline.stages` entry, or an enabled plugin, that is not registered — the
  error lists what *is* available;
- an empty `pipeline.stages`;
- a zero `scheduler.max_concurrent`, `per_host_concurrent` or
  `http.per_host_requests` — zero is not "unlimited", it is a permit nobody can
  ever take, and it presents as a hang;
- a `scheduler.timeout` below twice `http.timeout`. One fetch job is several
  *sequential* requests — a `robots.txt` lookup on a cold host, then the
  document, plus one per redirect — so a smaller budget abandons fetches in
  which every request succeeded, and charges them to the **publisher's** backoff
  curve. A site answering correctly in ten seconds a time was marked failing and
  progressively stopped being polled, for a choice of ours;
- a `scheduler.backoff.factor` below 1.0, which would shorten the wait each time;
- a zero `[engine]` capacity — tokio's channels panic on one, so catching it
  here is the difference between a config error and a crash at startup;
- a zero `retention.interval` while retention is set to prune something.

## Next

- [Plugins](plugins.md) — what the `[downloaders.*]` and `[exporters.*]` tables select
- [Scheduler](scheduler.md) — what the timing knobs do
