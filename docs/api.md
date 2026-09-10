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
GET    /api/v1/events                      SSE event stream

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

GET    /api/v1/objects?kind=&feed=&topic=&min_score=&since=&unread=&starred=&limit=&offset=
                                           `feed=` lists what that feed found,
                                           most recently found first; the rest
                                           is a timeline by published_at
GET    /api/v1/objects/{id}                one object, every property, and
                                           `sources`: the feeds that found it
PATCH  /api/v1/objects/{id}                {read, starred}; null leaves a flag alone
GET    /api/v1/search?q=&topic=&limit=
POST|DELETE /api/v1/objects/{id}/topics/{topic}   tag and untag

GET|POST /api/v1/topics
GET|PATCH|DELETE /api/v1/topics/{id}
POST   /api/v1/topics/{id}/rename

GET    /api/v1/event?feed=&limit=&offset=  what crawls collected, as the feeds
                                           said it, most recent first — one row
                                           per story, keyed like the object it
                                           became. Singular: /events is the SSE
                                           stream below
GET    /api/v1/mappings?status=&decision=&property=&limit=&offset=
                                           the review queue — see
                                           docs/classifier.md. `status` is
                                           unreviewed | valid | invalid
GET    /api/v1/mappings/{id}               one value, its candidates, what
                                           the classifier predicted
POST   /api/v1/mappings/{id}/review        {valid, target?, kind?, relation?};
                                           applied at once, 400 if the catalog
                                           cannot apply it
GET    /api/v1/classifier                  the models and the queue's size
POST   /api/v1/classifier/train            refit on every reviewed row
POST   /api/v1/classifier/reindex          re-embed after changing the embedder

GET    /api/v1/export?objects=&links=      JSON Lines, streamed, in dependency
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
fetches in flight, feeds failing, objects stored — and no article content, feed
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

## Topics have a degree

A story is rarely about one thing: it is mostly politics and somewhat
economics. `tagged` carries a `score` from 0 to 1 saying how much of the object
a topic is, and `?min_score=` filters on it:

```
GET /api/v1/objects?topic=politics                 every story that mentions it
GET /api/v1/objects?topic=politics&min_score=0.4   stories substantially about it
```

Without a floor a topic listing is everything that so much as mentioned the
topic, which is the difference between a topic and a keyword.

A tag a **person** applies scores 1.0 — that is an answer, not a guess carrying
a confidence. A classifier's tag carries what the classifier thought, and
tagging the same pair again revises the degree rather than adding a second edge.

`min_score` is meaningless without `topic` and is ignored without it: a degree
is always a degree of something.

`{id}` accepts what the caller has to hand:

- a feed by **record id or URL** — `rssa feed remove http://example.com/feed`
  works because of this;
- a topic by **id, name, or slug**;
- a domain by **id, host, or any URL on it** — including in `?domain=` on the
  feed list, which `rssa feed list --domain example.com` relies on.

Percent-encode the segment when it is a URL.

A host includes the port when there is one: `example.com:8080` and
`example.com` are different origins and are addressed separately. A domain
named in any of these places but not tracked is a 404, never an empty list.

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
full-text guess. Articles still carry their own detected language, because a
site can print a wire story in another one.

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
| 400 | Bad input — an unparseable schedule, an unknown downloader, a URL already tracked |
| 401 | Missing or wrong bearer token |
| 404 | No such domain, feed, object, entity type or topic |
| 500 | Something went wrong on the server |

The message is written for a person, and the CLI prints it verbatim rather than
wrapping it in a status code.

## The event stream

`GET /api/v1/events` is Server-Sent Events. This is what makes the TUI's meters
move without polling.

```
data: {"event":"run_started","run_id":"…","uri":"…","url":"…","trigger":"schedule","at":"…"}
data: {"event":"run_finished","run_id":"…","status":"ok","stats":{"found":30,"stored":4,"filtered":26,"dropped":[{"stage":"language","reason":"language not in [\"eng\"]","count":26}]},…}
data: {"event":"objects_stored","run_id":"…","objects":["…"],…}
data: {"event":"metrics","fetches_active":12,"queue_depth":47,"objects_per_min":340.0,…}
data: {"event":"job_dropped","uri":"…","reason":"queue_full","at":"…"}
data: {"event":"plugin_health","kind":"exporter","name":"nats","health":{"state":"degraded",…}}
data: {"event":"uri_updated","uri":"…","at":"…"}
data: {"event":"uri_removed","uri":"…","at":"…"}
data: {"event":"uri_discovered","uri":"…","parent":"…","url":"…","at":"…"}
data: {"event":"job_progress","run":"…","job":"deep-crawl","done":142,"total":500,"note":"…","at":"…"}
data: {"event":"job_finished","run":"…","job":"deep-crawl","status":"ok","summary":"…","error":null,"at":"…"}
data: {"event":"lagged","missed":18,"at":"…"}
```

A job reports `job_progress` as often as it has something to say, so a client
that renders every frame will render thousands over a deep crawl; the TUI puts
them on its transient status line rather than in the log for that reason.
`total` is **zero** when the job cannot say how much there is, which is honest
and better than a percentage invented from nothing. `job_finished` carries
`ok`, `failed` or `cancelled`, and is the one frame that answers "did that job
work?" after the client that started it has gone.

`stats.dropped` says WHY a stage removed objects, and is present only when one
did. A count on its own is not enough: `"found": 40, "filtered": 40` reads as a
filter doing its job, and is exactly what an `only = ["en"]` allow-list looked
like while it was silently dropping every article from every `en-GB` feed. The
reason names the configured value, so it says what to change.

`lagged` is not an error condition to hide: the underlying channel is a
broadcast, and a client that cannot keep up is told how many events it missed so
it can refresh rather than drift quietly out of date. See
[messaging](messaging.md) for why that is the right trade.

It is the one frame that never travels on the internal bus, because lagging is a
fact about a single subscriber rather than about the engine — but it is built
from the same `Event` enum as the rest, so a client deserializes it like any
other. It was hand-written JSON once, with no matching variant, so every client
silently discarded the notice telling it that events had been silently
discarded. The TUI reloads its state when it arrives.

A keep-alive comment every 15 seconds stops proxies closing an idle stream.

## Examples

```bash
export RSSA_SERVER=http://127.0.0.1:8787

curl -s "$RSSA_SERVER/api/v1/feeds" | jq '.[] | {url, status, object_count}'

curl -s -X POST "$RSSA_SERVER/api/v1/feeds" \
  -H 'content-type: application/json' \
  -d '{"url":"https://lobste.rs/rss","schedules":["@every 15m"],"fetch_now":true}'

curl -s "$RSSA_SERVER/api/v1/search?q=rust&topic=tech&limit=5" | jq '.[].properties.title'

curl -sN "$RSSA_SERVER/api/v1/events"
```

## Next

- [TUI](tui.md) — the main consumer of the event stream
- [Messaging](messaging.md) — where these events come from
