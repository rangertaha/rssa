# WebSub: push instead of polling

Polling puts a floor under latency that no amount of tuning removes. An
`@hourly` feed is thirty minutes stale on average, and the only way to hear
sooner is to ask more often — which is both rude and, across two thousand
sites, expensive.

A feed that declares `<link rel="hub">` can be subscribed to instead. The hub
POSTs within seconds of publication, and **the feed stops being polled**, so
latency falls from ~30 minutes to ~2 seconds and request volume falls with it.
Keeping the poll as well would be paying for the feature twice.

Off by default. Turning it on is a decision about exposure, not a performance
setting: a hub can only deliver to a URL it can reach, and the default
deployment is loopback.

```toml
[websub]
enabled       = true
callback_base = "https://rssa.example.com"   # no default is possible
lease         = "10d"
renew_before  = "1d"
```

`enabled` without a `callback_base` is a mistake rather than a state to run in —
every subscription would carry an address no hub can reach, verify against
nothing, and leave the feed unpolled in the belief that push had taken over — so
it is treated as off.

## The state machine, and what each state does about polling

```
                 fetch sees rel="hub"
   (none) ─────────────────────────────▶ discovered
                                             │  sweep POSTs subscribe
                                             ▼
                                          pending
                              hub calls back │ ╲ no callback within an hour
                                             ▼  ╲
                                          active  ─▶ failed
                                             │           ▲
                            lease lapsing    │           │ hub refused
                            → subscribe again┘           │
                                                    (back to polling)
```

| State | Meaning | Polled? |
|---|---|---|
| `discovered` | A hub is known; nothing has been sent to it | **yes** |
| `pending` | Subscribe sent; the hub has not verified | **yes** |
| `active` | Verified; deliveries expected | **no** |
| `failed` | The hub refused, or never verified | **yes** |
| `disabled` | Unsubscribed, or the feed dropped its hub | **yes** |

Only `active` stops the poll. Everything short of a live subscription falls back
to polling, which is the safe direction: an unnecessary poll costs a conditional
GET, and a missed one costs every article the feed publishes.

`discovered` and `pending` look similar and point at different culprits.
`pending` is a hub that has not answered; `discovered` is rssa that has not
asked.

## Discovery happens on the fetch; subscribing does not

The feed downloader is the only thing that can see a hub — it holds the document
and the `Link:` headers. But the download lane sits between a schedule firing
and an article being stored, and a POST to somebody else's hub does not belong
there: a hub that hangs for twenty seconds would hold up a fetch that has
nothing to do with it.

So discovery **writes a row and returns**. The websub task picks it up on its
own cadence, and nothing upstream waits on it. That is the same rule the rest of
the engine follows — the real-time half never waits on the other half.

### `rel="self"` is not the URL you fetched

A feed is commonly reachable at several addresses: with and without `www`, with
a tracking parameter, through a redirect. The hub publishes under exactly one of
them, and it is the one the feed declares.

Subscribing with the URL rssa happens to poll is **accepted by the hub, verified
successfully, and then never delivers anything**. It fails by going quiet, which
is the hardest failure to notice. So the topic comes from the feed's own
`rel="self"` and is never assumed; a feed declaring a hub but no `self` is left
alone rather than guessed at.

`Link:` headers beat the document, per the specification and for a practical
reason: a publisher moving hubs updates the header long before a cached document
follows.

## A delivery is a trigger, not content

When a hub posts, rssa **fetches the feed itself** and discards the body it was
handed. Deliberately:

- There is no path for foreign content to enter the pipeline, so a forged
  delivery can at worst make rssa re-read a feed it already tracks.
- The fetch is conditional, so an unchanged feed costs a 304.
- The merge lane keeps one entry point.

The cost is one request per *publication* rather than per *poll*, which is far
cheaper than what it replaces.

## The two routes a hub calls are outside the bearer token

They have to be: a hub is an anonymous third party that has never heard of
rssa's token. Three things stand in for it, as defence in depth rather than one
mechanism:

1. **The callback URL is unguessable** — 128 bits of randomness, not a
   sequential id.
2. **Deliveries are signed** — HMAC-SHA256 over the body with a secret shared at
   subscribe time, compared in constant time.
3. **The blast radius is a fetch** — the body is thrown away, so the most a
   forged delivery achieves is one conditional GET of a URL rssa was going to
   poll anyway.

That third point is worth stating plainly: because the body is discarded, a
signature failure is a rate limit and a diagnostic rather than a wall holding
back injected articles. The system is safe even if the signature check is wrong,
which is the property you want on the one route anonymous callers can reach.
That is not a reason to leave it wrong, and
[`websub_signature.rs`](../crates/rssa-server/tests/websub_signature.rs) pins it.

Verification also checks that `hub.topic` matches what was subscribed to. A hub
confirming a subscription nobody asked for is either confused or being used to
point the callback at someone else's feed.

## Renewal is not error handling

A lease that lapses **does not fail**. The hub simply stops delivering, and the
feed goes quiet — while the state still reads `active` and the scheduler is
still skipping the poll. That is the worst failure mode available: a feed that
looks healthy, is not polled, and produces nothing.

There is therefore no error to renew from, and renewal is driven by a query
instead: anything whose lease lapses within `renew_before` is resubscribed. The
margin is generous because a redundant resubscription costs one request and a
missed one costs a day of silence.

WebSub has no renew verb. Subscribing again for a topic already subscribed
extends the lease, and the hub re-verifies through the callback exactly as it
did the first time — so renewal is the same request, and passes through
`pending` on the way back to `active`.

## Giving up, and moving on

A hub that accepts a subscribe and never verifies would leave a row in `pending`
for ever, and re-sending on every sweep would hammer it. After an hour the
subscription is written off as `failed` and the feed goes back to being polled.

A refusal is **not** retried because the feed goes on advertising the hub that
refused — it does that on every poll, and treating it as new would retry a
permanent refusal hourly, for ever.

A publisher that **moves** hubs is a different subscription: the old one will
stop delivering, so the row resets to `discovered`, the lease is dropped, and
the feed is polled again while the new subscription is arranged.

## Next

- [Scheduler](scheduler.md) — what happens to a feed that *is* polled
- [Data model](data-model.md) — the `subscription` table
- [HTTP API](api.md) — where the callbacks are mounted
