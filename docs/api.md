# HTTP API

![rssa system architecture](diagrams/architecture.svg)

Every CLI verb and every TUI action is one call here. Loopback-only by default;
set `[server].token` for a bearer token, which becomes mandatory the moment
`listen` is not a loopback address.

## Endpoints

```
GET    /healthz

GET    /api/v1/plugins                     what this build has installed
GET    /api/v1/stats                       live counters

GET    /api/v1/jobs                        what jobs this build can run, and
                                           the arguments each accepts
POST   /api/v1/jobs/{name}/run             {args, wait} — returns a run id
GET    /api/v1/jobs/{name}/runs            what each invocation did

GET    /api/v1/domains?tag=&q=&enabled=&limit=&offset=   POST /api/v1/domains
GET|PATCH|DELETE /api/v1/domains/{id}      PATCH {enabled} switches the whole
                                           site; DELETE takes the feeds too
POST   /api/v1/domains/{id}/scan           discovery

GET    /api/v1/feeds?domain=&status=&q=    POST /api/v1/feeds
       status= matches what is SHOWN: a feed with enabled=false
       reads `disabled`, whatever the stored column says
GET|PATCH|DELETE /api/v1/feeds/{id}     PATCH {schedules, downloaders,
                                           enabled, title, config, extract_rules}
POST   /api/v1/feeds/{id}/fetch            run now
GET    /api/v1/feeds/{id}/runs?limit=      recent fetches

GET    /api/v1/events?feed=&domain=&since=&unread=&starred=&limit=&offset=
                                           collected events, most recently
                                           collected first — one per story,
                                           keyed by URL
GET|PATCH /api/v1/events/{url}             one event (URL percent-encoded as a
                                           segment); PATCH {read, starred,
                                           valid}; null leaves a flag alone
GET    /api/v1/search?q=&limit=            BM25 over title and summary
GET    /api/v1/stream                      server-sent events — see below

GET    /api/v1/export?events=              JSON Lines, streamed, in dependency
                                           order — see docs/portable.md
POST   /api/v1/import                      the same, upserted by natural key
```

Outside `/api/v1` and outside the bearer token:

```
GET    /healthz                            status and version
GET    /metrics                            Prometheus text format; 404 unless
                                           [server].metrics is on
GET|POST /websub/{id}                      hub callbacks — see docs/websub.md
```

`/metrics` and `/api/v1/stats` render the **same** `Metrics` value: the JSON one
answers "how is it doing now" for the TUI header and for a person with `curl`,
and the Prometheus one is flat, typed and stable because a scraper polls it on a
timer and a metric name is a contract with every dashboard built on it. There is
no second source of truth.

It sits outside the token because a metrics endpoint nobody can scrape is one
nobody has. What that exposes is eleven integers about rssa's own workload —
fetches in flight, feeds failing, events stored — and no article content, feed
URLs or tokens. It is off unless asked for, because it is still a judgement an
operator may disagree with.

## Jobs are invoked by NAME

`POST /api/v1/jobs/{name}/run` takes a job's name and a map of arguments. It
never takes a command line, and that is not a matter of validation: the set of
runnable things is the set of registered `Job` implementations, fixed when the
binary was built. An endpoint accepting a command would be remote code
execution with extra steps, however well authenticated.

Arguments are checked against the job's declared parameters before it starts.
An unknown key is **refused**, not ignored — a caller who writes `dpeth` has
made a mistake, and silently running with the default is the version of that
mistake nobody notices until the results are wrong. Patterns are anchored, so a
job declaring `^\d+$` cannot be passed `12; rm -rf /`.

```
POST /api/v1/jobs/deep-crawl/run
{"args": {"url": "https://example.com", "depth": "2"}, "wait": false}

{"job": "deep-crawl", "run": "01hq…", "started": true}
```

**The request returns before the job does.** A job may take an hour, and
holding an HTTP request open for that is a timeout waiting to happen at every
proxy between here and the caller. `wait: true` is for the short ones.

So the outcome is read back from `GET /api/v1/jobs/{name}/runs` rather than from
the response — the `run` id is the handle. Every invocation is recorded
**before** the job starts, so one that wedges still leaves a row saying it was
asked for; a job running when the daemon stops is closed as `cancelled` at the
next start, because nothing can be running at that moment.

## Identifiers are forgiving

`{id}` accepts what the caller has to hand:

- a feed by **record id or URL** — `rssa feed remove http://example.com/feed`
  works because of this;
- a domain by **id, host, or any URL on it** — including in `?domain=` on the
  feed and event lists, which `rssa feed list --domain example.com` relies on;
- an event by **its URL**, which is its identity. There is no separate id to
  look up first: the URL a search hit or a listing reports is the one to
  address it by.

Percent-encode the segment when it is a URL.

A host includes the port when there is one: `example.com:8080` and
`example.com` are different origins and are addressed separately. A domain
named in any of these places but not tracked is a 404, never an empty list.

## Events are one row per story

`GET /api/v1/events` lists what the crawls collected, most recently collected
first. Each event carries its `url` (the identity — canonicalized, unique),
`title`, `summary`, three dates (`published` and `modified` as the site says
them, `collected` on our clock), `provenance` (which downloaders contributed),
the three reader flags, and `extra`: a nested object holding everything else
the site said — `content`, `author`, `categories`, `media`, `lang`, and whatever
the feed's extraction rules pulled out under their own field names.

`?feed=` and `?domain=` take the same forgiving identifiers as the paths above.
`?since=` is a timestamp on `collected`, not on `published`: it answers "what
arrived since I last looked", which is the question a poller asks, and a site's
own dates are neither reliable nor monotonic. `?unread=true` and
`?starred=true` narrow to the flags.

`PATCH /api/v1/events/{url}` takes `read`, `starred` and `valid`, each
independently; a flag not sent, or sent as `null`, is left alone. `valid` is a
person's verdict on whether this is a story at all: the `validate` stage marks
an event it doubts `valid = false` rather than dropping it, so the row is there
to be overruled, and `PATCH {"valid": true}` is how. The same key set to
`false` by hand says "not a story" — a terms page, a duplicate, noise — and the
TUI shows it with a `!`.

`GET /api/v1/search?q=` is BM25 over `title` and `summary`, and answers
`[{…event fields…, "score": 3.1}]` — the event's own fields flattened alongside
the score, so a hit is usable without a second fetch.

## PATCH replaces a field, it does not merge into it

A `PATCH` body names only the fields it wants to change; everything it leaves
out keeps its stored value. A field it *does* name is replaced whole — including
`config`, which is the one nested object among them:

```bash
# was {"html": {"item_selector": "article.post"}}
curl -s -X PATCH "$RSSA_SERVER/api/v1/feeds/$id" \
  -H 'content-type: application/json' \
  -d '{"config": {"feed": {"timeout_ms": 5000}}}'
# now {"feed": {"timeout_ms": 5000}} — the html section is gone
```

That is deliberate. Retargeting a feed from the `html` scraper to `feed` must
not leave the scraper's selectors behind for the plugin loader to keep reading,
and `{"config": {}}` has to be a way to clear a feed's config rather than a
no-op. Send the whole config you want, not the delta.

`PATCH /api/v1/domains/{id}` takes `enabled` and `lang`.

`lang` is a BCP-47 tag — `en`, `fr`, `pt-BR` — recording what the site
publishes in. `null` clears it back to unknown, which is deliberately not the
same as English: a global news service that cannot tell those apart files every
unlabelled site as English. It is a fact about the *site*, and having it before
anything is fetched is what makes "news in French" a filter rather than a
full-text guess. Events still carry their own detected language in
`extra.lang`, because a site can print a wire story in another one.

`enabled` is a **site-wide switch, not an undo**. It writes the flag to every feed beneath the domain, so enabling a site
enables all of them — including any you had disabled individually beforehand.
The per-feed state is not remembered across a site-wide disable, and restoring
it would mean recording, per URI, whether the site or the operator turned it
off. If you keep a feed disabled inside an otherwise-active site, re-check it
after a domain disable/enable cycle.

A field that is nullable takes `null` to mean **clear it**, which is different
from leaving it out: `PATCH {"title": null}` removes a feed's stored title and
lets the publisher's be adopted again, while a body with no `title` key leaves
it alone. `""` is not a way to clear anything — it stores an empty value.

`extract_rules` works the same way: the array replaces the stored set, and `[]`
clears it. Every expression in it is compiled before anything is stored — an
unparseable selector, XPath or pattern is a `400`, and so is a rule with neither
a field to assign nor children to run, which could only ever do nothing. See
[the `fields` stage](pipeline.md) for what the rules mean.

## Errors

A failing call returns `{"error": "…"}` with a status chosen to mean something:

| Status | When |
|---|---|
| 400 | Bad input — an unparseable schedule, an unknown downloader, a URL already tracked, a search with no query |
| 401 | Missing or wrong bearer token |
| 404 | No such domain, feed or event |
| 500 | Something went wrong on the server |

The message is written for a person, and the CLI prints it verbatim rather than
wrapping it in a status code.

## The event stream

`GET /api/v1/stream` is Server-Sent Events: what the daemon is doing *now*, as
opposed to `/api/v1/events`, which is what it has collected. This is what makes
the TUI's meters move without polling. Every frame is one variant of
`rssa_core::bus::Event`, tagged by `event`:

```
data: {"event":"run_started","run_id":"…","uri":"…","url":"…","trigger":"schedule","at":"…"}
data: {"event":"run_finished","run_id":"…","uri":"…","status":"ok","stats":{"found":30,"duplicates":0,"filtered":26,"stored":4,"dropped":[{"stage":"language","reason":"language not in [\"eng\"]","count":26}]},"elapsed_ms":412,"error":null,"fault":"publisher","transient":false,"at":"…"}
data: {"event":"events_stored","run_id":"…","uri":"…","events":["https://example.com/story"],"at":"…"}
data: {"event":"job_progress","run":"…","job":"deep-crawl","done":142,"total":500,"note":"…","at":"…"}
data: {"event":"job_finished","run":"…","job":"deep-crawl","status":"ok","summary":"…","error":null,"at":"…"}
data: {"event":"uri_updated","uri":"…","at":"…"}
data: {"event":"uri_removed","uri":"…","at":"…"}
data: {"event":"uri_discovered","uri":"…","parent":"…","url":"…","at":"…"}
data: {"event":"job_dropped","uri":"…","reason":"queue_full","at":"…"}
data: {"event":"plugin_health","kind":"exporter","name":"nats","health":{"state":"degraded",…},"at":"…"}
data: {"event":"metrics","fetches_active":12,"fetches_limit":32,"queue_depth":47,"queue_capacity":1024,"events_per_min":340.0,"error_rate":0.02,"sources_total":1661,"sources_failing":3,"sources_backoff":9,"events_total":48211,"uptime_secs":3600}
data: {"event":"lagged","missed":18,"at":"…"}
```

`events_stored` carries the **URLs** of the events a run stored — their
identities — so a client can prepend them to a list, or fetch each from
`/api/v1/events/{url}`, without re-listing. It is published after the primary
store has succeeded, never before, so a URL in it can be fetched.

`run_finished` carries `fault` and `transient` alongside `status` because the
two questions "did it fail?" and "whose fault was it?" have different
consequences: only a `publisher` fault counts against the feed's health and
backoff, and a `transient` one is retried sooner. `stats.dropped` says WHY a
stage removed events, and is present only when one did. A count on its own is
not enough: `"found": 40, "filtered": 40` reads as a filter doing its job, and
is exactly what an `only = ["en"]` allow-list looked like while it was silently
dropping every article from every `en-GB` feed. The reason names the configured
value, so it says what to change. `duplicates` counts what was already stored
and was touched rather than re-run.

A job reports `job_progress` as often as it has something to say, so a client
that renders every frame will render thousands over a deep crawl; the TUI puts
them on its transient status line rather than in the log for that reason.
`total` is **zero** when the job cannot say how much there is, which is honest
and better than a percentage invented from nothing. `job_finished` carries
`ok`, `failed` or `cancelled`, and is the one frame that answers "did that job
work?" after the client that started it has gone.

`job_dropped` is a scheduled run that did not happen, with a `reason`:
`queue_full` means the engine is undersized for its schedule and
`engine.fetch_jobs` is the knob; `source_unreadable` means the store could not
be read and the queue size is not the problem.

`metrics` is the same `Metrics` value `/api/v1/stats` returns, on a timer, and
only while something is listening — the sampler does no work for nobody.

`lagged` is not an error condition to hide: the underlying channel is a
broadcast, and a client that cannot keep up is told how many events it missed so
it can refresh rather than drift quietly out of date. See
[messaging](messaging.md) for why that is the right trade.

It is the one frame that never travels on the internal bus, because lagging is a
fact about a single subscriber rather than about the engine — but it is built
from the same `Event` enum as the rest, so a client deserializes it like any
other. The TUI reloads its state when it arrives.

A keep-alive comment every 15 seconds stops proxies closing an idle stream, and
the stream ends when the daemon shuts down rather than holding the socket open.

## Examples

```bash
export RSSA_SERVER=http://127.0.0.1:8787

curl -s "$RSSA_SERVER/api/v1/feeds" | jq '.[] | {url, status, event_count}'

curl -s -X POST "$RSSA_SERVER/api/v1/feeds" \
  -H 'content-type: application/json' \
  -d '{"url":"https://lobste.rs/rss","schedules":["@every 15m"],"fetch_now":true}'

curl -s "$RSSA_SERVER/api/v1/events?unread=true&limit=5" | jq '.[] | {url, title, collected}'

curl -s "$RSSA_SERVER/api/v1/search?q=rust&limit=5" | jq '.[].title'

url='https://example.com/story'
curl -s -X PATCH "$RSSA_SERVER/api/v1/events/$(jq -rn --arg u "$url" '$u|@uri')" \
  -H 'content-type: application/json' \
  -d '{"read": true, "starred": true}'

curl -sN "$RSSA_SERVER/api/v1/stream"
```

## Next

- [TUI](tui.md) — the main consumer of the event stream
- [Messaging](messaging.md) — where these events come from
