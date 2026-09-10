# Downloaders

![Fan-out, merge, and the stage chain](diagrams/pipeline.svg)

A downloader turns a URI into items. A URI names one or more; when it names
more than one they run concurrently and their results are
[merged](pipeline.md).

## `feed`

RSS 2.0, Atom, RDF and JSON Feed, via `feed-rs`.

```toml
[downloaders.feed]
enabled = true
max_age_days = 0        # 0 = no cut-off
max_items = 500         # cap per document
discover_from_html = true
```

`discover_from_html` handles the commonest mistake: `rssa feed create
https://example.com` points at a *page*, not a feed. Rather than just failing,
the downloader notices it received HTML and reports the feeds that page
advertises, which then become child URIs.

The downloader sends `If-None-Match` and `If-Modified-Since` from the URI's
stored validators, so an unchanged feed costs a 304 with no body. That is the
normal outcome of most polls.

## `html`

Scrapes a page with CSS selectors, and discovers URIs beneath it.

```toml
[downloaders.html]
enabled = true
item_selector    = "article"
title_selector   = "h1, h2, h3, .title"
link_selector    = "a[href]"
summary_selector = "p"
discover_feeds   = true    # <link rel="alternate">
discover_links   = false   # same-host <a href>; off by default
max_discovered   = 100
```

`discover_links` is off deliberately. On a large site it surfaces thousands of
pages, and turning one scan into a full crawl is not what anyone means by
"scan".

Selectors are usually set **per URI**, since every site is different:

```bash
curl -X PATCH "$RSSA_SERVER/api/v1/feeds/$(printf %s "https://example.com/blog" | jq -sRr @uri)" \
  -H 'content-type: application/json' \
  -d '{"config":{"html":{"item_selector":"article.post","title_selector":"h1.headline"}}}'
```

## `jsonapi`

A generic JSON endpoint with a field mapping, so a NewsAPI-shaped source needs
TOML rather than code.

```toml
[downloaders.jsonapi]
enabled = true
items_path = "articles"      # dotted path to the array; empty = the body is the array

[downloaders.jsonapi.fields]
title     = "headline.main"  # dotted paths descend into nested objects
url       = "web_url"
published = "pub_date"

[downloaders.jsonapi.headers]  # sent on every fetch; this is where a key goes
X-Api-Key = "your-key-here"
```

Dates are parsed from RFC 3339, RFC 2822, and the usual `%Y-%m-%d[ T]%H:%M:%S`
shapes, because APIs emit all of them.

## Discovery, and the URI chain

## Scanning a site looks before it writes

`rssa domain scan <host>` fetches the page **before** it creates anything —
above both the `uri` and the `domain` insert. A page a site forbids in
`robots.txt`, or one that simply is not there, would otherwise become a source
that fails on every poll for ever, climbing the backoff curve; and a scan the
caller was told did not happen would still leave a domain record behind, listed
with no feeds under it and nothing to distinguish it from a site that has gone
quiet.

That matters at scale rather than on one host. The shipped seed carries 15,428
sites with no feed — the queue this command exists for — and a bulk scan of them
would otherwise leave thousands of dead sources, with rssa going on politely
asking servers that had said no.

Measured on 20 of those sites, chosen at random: **every one yielded at least
one feed**, 29 sources in total, 26 of them healthy, 329 articles. The three
that failed were exactly the cases the check now refuses.

A downloader returns discovered URIs alongside its items. The merge task turns
them into **child URIs** of the one they were found on, inheriting its
schedules, capped at 50 per run. That is what grows the `DOMAIN → URI → URI`
chain, and what makes `rssa feed scan` do anything:

```bash
rssa feed scan http://example.com -s '@hourly'
```

registers the page itself with the `html` downloader, and each feed it
advertises appears in `rssa feed list` shortly afterwards. Press `F5` in the TUI
to see them indented under their parent.

An already-tracked URL is skipped rather than reported as an error —
rediscovering the same feed on every scan is the normal case.

## robots.txt

`[http].respect_robots` is on by default and is **enforced**, not merely
recorded. The HTTP client every downloader receives is wrapped in a check, so a
third-party plugin honours robots.txt without having to remember to.

One `robots.txt` is fetched per host and cached for six hours, so politeness
costs one extra request per host rather than one per fetch — and loads are
single-flight, so twenty feeds on one publisher coming due together share one
request rather than issuing twenty. Rules aimed at `rssa` specifically take
precedence over `User-agent: *`.

**Every hop of a redirect is checked, not just the URL you named.** The HTTP
client does not follow redirects itself; the policy layer follows them one at a
time so it can ask about each target before requesting it. A feed at an allowed
path that `302`s to a disallowed one used to be fetched, parsed and stored on
every poll, with `respect_robots` on and reporting itself obeyed. Headers a
downloader supplied — `jsonapi`'s API key, for instance — are dropped the moment
a redirect crosses to another origin.

Failure is deliberately permissive. A host with no robots.txt, or one that
cannot be reached or parsed, is treated as allowing everything — that is what
the standard says a missing file means, and refusing to fetch anything because
a side-channel request failed would take the crawler down with it.

Permissive is not the same as durable, though, and the cache keeps the two
apart. An *answer* — the file, or a 404 saying there is none — is trusted for
the full six hours. A host that could not be **reached** at all is retried after
five minutes instead, because "we could not ask" is a guess rather than a
permission: one timeout should not buy six hours of crawling a host whose file
turns out to read `Disallow: /`.

And a failed refresh never discards rules the host already gave us. Permissive
is for a host we have never heard from, not for one that said `Disallow: /` six
hours ago and happened to time out just now; the old rules stay in force and
only the retry clock changes. The refresh comes due exactly when a long-running
daemon has the most work queued against that host, so overwriting them was worth
five minutes of crawling a forbidden site every time the network blipped.

A disallowed URL fails its run with a message that names the override:

```
https://example.com/private/feed.xml is disallowed by that host's robots.txt
(set http.respect_robots = false to override)
```

## Choosing them automatically

`rssa feed create` with no `-d` asks each registered downloader whether it
recognises the URL (`Downloader::accepts`), and falls back to
`scheduler.default_downloaders`. A URL ending `.xml`, `.rss`, `.atom`, or
containing `/feed` or `/rss`, gets the feed parser.

### Headers

`[downloaders.<name>.headers]` entries **replace** what the downloader would
have sent, rather than joining it — setting `Accept` overrides the plugin's own
`Accept` rather than adding a second one, which is what an API expecting a
vendor media type needs.

## The formats, and what is tested against them

[`config/feeds.master.toml`](../config/feeds.master.toml) lists a real feed for
each format rssa reads, with a local fixture in the same shape beside it. The
The fixtures are kept in `crates/rssa/tests/fixtures/`, one per format,
including a genuinely ISO-8859-1 document — a file that is only useful if it is
really in the encoding it claims.

> **The suite that read them was deleted** with the rest of the tests during the
> entity-graph refactor (`da18720`). The fixtures and the feed list were kept
> deliberately, because they are sample input rather than assertions and took
> real effort to assemble. A format suite over them is worth rewriting against
> the new model — including the opt-in live check, which should report per feed
> rather than failing on one, since a publisher having a bad afternoon is not a
> defect in rssa.

## Encodings

A response is decoded with the charset its `Content-Type` declares, falling
back to UTF-8. That matters for the `html` scraper and the `extract` stage,
which read text: a windows-1252 or Shift-JIS page decoded as UTF-8 loses a byte
per accented character, and the damage is permanent — the item's key is
computed from the mojibake, so every later poll recognises the corrupted object
as already stored and never replaces it. The `feed` downloader is unaffected either way, because
feed-rs detects the XML encoding from the raw bytes itself.

## Next

- [Pipeline](pipeline.md) — what turns raw items into objects
- [Plugins](plugins.md) — writing a downloader of your own
