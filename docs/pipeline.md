# Assembly and the pipeline

![Fan-out, assembly, and the stage chain](diagrams/pipeline.svg)

A run turns what a URI's downloaders fetched into **events** — one per story,
keyed by its URL — and hands the new ones to the stages and then to the
exporters. This page follows one run through, in order: assembly, the parse
step, identity, the stages, the exporters.

## Why assembly exists

A URI can name several downloaders:

```bash
rssa feed create https://example.com/x -d feed -d html
```

Both fetch the same URI and see the same stories through different windows:
the feed gives clean metadata and a truncated summary, the page gives the
whole body. Each downloader reports on its own, and the run is not finished
until every one of them has — its status depends on all of them. One
downloader failing while another produced items is not a failed run (the
items are real and are stored, and the failure is carried as a note on the
run); every downloader failing is the URI's failure. A 304 has reported and
contributed nothing, which is the steady state of a polled feed.

That is what `runs::Assembly` does, in the download lane, for one job. It
gathers every downloader's report, turns each raw item into an event, drops
the stories the store already holds, and emits **one batch** for the run.
Contributions are not folded here: two downloaders' views of one story go
through as two events and meet at the store, which merges by URL (see
[Deduplication has two layers](#deduplication-has-two-layers)). Doing it in
memory as well would mean one article merged differently depending on whether
its two sources arrived in the same run.

## The parse step: `to_event`

Every downloader produces the same thing, a `RawItem` — a feed entry, a
scraped page and a JSON record all arrive shaped alike, because a parser has to
target something fixed. `to_event` turns one into an `Event`:

- The **fixed fields** take what maps to them: `url`, `title`, `summary`,
  `published` (the feed's date, or its `updated` when there is no publication
  date), `modified` (only when the site gives an update time that differs from
  `published`), and `collected`, which is our clock.
- **Everything else goes to `extra`**, nested JSON under a conventional name:
  `content`, `author`, `guid`, `image` (the first image among the item's
  media), `categories` (an array), `media` (an array of `{url, mime, length,
  kind}`), and whatever else the downloader kept. Nothing a downloader learned
  is lost, and nothing has to be declared anywhere first.
- `provenance` records which downloader produced it: `["feed"]`, `["html"]`.

Text is cleaned on the way in — tags out, entities decoded, whitespace
collapsed — so a feed's `<content:encoded>` arrives as prose.

**The URI's extraction rules run here**, against the feed's own markup
(`content` when the feed sent any, otherwise `summary`), and they run
**before the URL is canonicalized**. That order is the point. A rule reading
`link[rel=canonical]` is what the identity should be made from — the same
story reached through an AMP path and its canonical address must be one event,
not two — and a rule matching a relative `img@src` must resolve against the
link as published, before canonicalization drops its trailing slash.

The URL is settled last: canonicalized (tracking parameters off, host
lowercased, fragment and trailing slash dropped, `http(s)` only). **An item
with no usable URL after that is not an event**, because the URL is the
identity.

## Identity is the URL, and duplicates never reach the pipeline

An event's `url` is its identity: the record id in the `event` table *is* the
URL, and the column is unique. So the assembly asks the store **once per run**
which of the batch's URLs it already holds (`drop_stored`, one `stored_by`
query for the whole batch). Those stories are `touch`ed — `collected` moves
on and the URI that saw them is recorded — and dropped, counted in the run's
`duplicates`. Only new events go on. On a feed polled hourly that is almost all
of them, and nothing downstream pays for any of it: no stage runs, no exporter
is handed a thing it has seen, and `extract` can sit anywhere in the chain
without fetching an article that is already stored.

A second URI reaching the same URL is the same story. The article page a
feed linked to keys the same as the feed's entry, because both key on the URL,
so it is touched and dropped like any other re-sighting rather than stored
twice.

Two spellings of one URL have met before the check: the canonical form is
computed at parse time, so `?utm_source=` and a trailing slash cannot make one
story into two.

## The stages

Stages run in the order `[pipeline].stages` lists, each handed the batch the
previous one returned. A stage that returns fewer events than it was given is
filtering — there is no separate filter concept — and **every drop says why**:
the stage and the reason are recorded on the run's stats, so a run reads
`40 found, 40 filtered (language: language not in ["eng"])` rather than a
count that looks like a filter working. A stage that fails aborts the batch
rather than passing half-processed events downstream.

The default chain is short, because extraction rules and identity both happen
before any stage:

```toml
[pipeline]
stages = ["normalize", "language"]
```

`extract`, `fields` and `validate` are available and not in the default
chain. `engine::preflight` refuses `fields` after `normalize` unless
`extract` sits between them; the arrangement that works is
`["normalize", "extract", "fields", "language"]`.

### `normalize`: make events comparable

Feeds are inconsistent. The same story arrives with tracking parameters on its
URL from one downloader and without them from another, with a summary that is
really truncated body text. Search and the reader depend on this stage having
made those forms identical.

- The URL is checked to be one a reader can open and canonicalized again — a
  no-op on anything the parse step produced, since the canonical form is the
  identity and was computed before this stage ran.
- The summary is truncated at a word boundary.
- A `published` more than a day in the future is a publisher guessing; it is
  clamped to now, or it would sort above everything real for as long as the
  guess is wrong.
- `categories` are trimmed and deduplicated.
- An event with no usable URL or no title is dropped, with the reason
  `no usable url, or no title`.

```toml
[pipeline.options.normalize]
max_summary_chars = 2000   # 0 disables
require_title     = true
require_url       = true
```

### `language`: detecting, and filtering on, the language

Detection needs a paragraph to work with — a five-word headline cannot
separate Danish from Norwegian — so a short event is left with no `lang`
rather than a guessed one:

```toml
[pipeline.options.language]
min_confidence = 0.9        # the detector's own bar for a reliable answer
min_chars = 40
only = ["en", "de"]         # empty keeps everything
```

**0.9 is the detector's own bar**, not a taste: `whatlang::Info::is_reliable()`
is exactly `confidence > 0.9`. It matters because the detector knows 69
languages and the world has rather more. Icelandic is not among them, so
Icelandic text does not detect *badly* — it detects as one of the 69, every
time, and the confidence measures which wrong answer fits best. A real crawl
of an Icelandic newspaper filed 48 articles as Welsh and 19 as Tagalog at the
old 0.5 default. A missing language is visibly unknown; a wrong one is what
`only` filters on.

The detected code is stored in `extra.lang` as BCP-47 (`en`), like every other
language in the system. `only` accepts either ISO 639-1 (`"en"`) or the ISO
639-3 the detector reports (`"eng"`), and a region subtag is ignored when
comparing, so `only = ["en"]` keeps `en-GB`. An event whose language could
not be determined is **kept**: dropping it would silently discard exactly the
short headlines most likely to be in the language asked for. What is dropped
is dropped with the configured value in the reason —
`language not in ["eng"]` — because that is the sentence a misconfiguration
is visible in.

#### A site's own language outranks detection

Detection is the *last* resort. The order of authority is:

1. **What the feed declared** — the publisher saying so, about this feed.
2. **What the site is known to publish in** — `domain.lang`, from the seed
   directory or an operator.
3. **Detection.**

Each is more specific evidence than the next. The second is stamped on the
batch by the assembly, which can read the store; the `language` stage skips
any event that already carries a `lang`, which is what makes the layering work
with no coordination between them. This is what actually fixes the Icelandic
case: a site whose language is outside the detector's set can never be
detected correctly at any threshold, and it does not have to be — the site
already said.

### `extract`: recovering a truncated body

Most feeds ship a teaser. `extract` visits the article itself and pulls the
readable text out of it into `extra.content`, so search has something to
match and the reader pane has something to show.

It is **not in the default chain**, because it turns one request per feed into
one per new event — a decision to make deliberately rather than inherit:

```toml
[pipeline]
stages = ["normalize", "extract", "language"]

[pipeline.options.extract]
min_content_chars = 600     # only fetch when the stored body is shorter
concurrency = 4
```

It fetches concurrently under that limit, skips events that already have a
real body, and replaces the body only when the page yielded *more* than the
feed did — a paywall interstitial's "Subscribe to continue" must not overwrite
590 characters of real article. A body that cannot be fetched or found leaves
the event as it was — a poorer event, not a broken run — and ten consecutive
failures stop the stage early for that batch rather than walking a whole
feed of dead links.

It also keeps the page's **markup** on the batch, keyed by the event's URL,
for the `fields` stage to read. That copy is capped at 64k, because every tag
the shipped rules read lives in `<head>`, and it is never stored, exported or
seen by a reader.

### `fields`: extraction rules, per URI

A feed's `<description>` is often a slab of HTML with the real summary
somewhere inside it, next to a share widget and a tracking pixel; a `<title>`
sometimes carries the site name, the section and the headline joined by pipes.
A URI can say where its fields actually are:

```
$ rssa feed rules https://example.com/feed
PRIO  FIELD     TYPE   VALUE                    VALIDATION
0     title     css    article.post h1
·     ·         css    article.post
0       author  css    .byline                  ^[A-Z][a-z]+ [A-Z]
0       summary xpath  //div[@class='body']/p[1]
```

The model is three columns and two optional ones. The **field** to assign,
the **type** of expression, and the **value** — the selector, the XPath
expression, the pattern, the `selector@attribute`, or the JSON-LD path. Then,
optionally, a **priority** and a **validation** regex.

#### Field names

`title`, `summary`, `url`, `published` and `modified` are the event's own
fields, and a match is normalized by the field's kind — `text` for the first
two, `url`, and `datetime` for the dates. **Any other name lands in `extra`
under that name**: `author`, `lang`, `image`, `icon`, `publisher`, or
something nobody has thought of yet. A rule can extract whatever a site has
without anything being declared first.

A value bound for `extra` is normalized by the rule's `normalizer` when it
names one, and whitespace-trimmed otherwise. The normalizers are `text`
(strip markup, decode entities), `string` (collapse whitespace, keep angle
brackets — a name is not a tag), `url` (absolute, canonical, resolved against
the page), `datetime` (one format, future dates clamped), `int`, `float` and
`bool`. The name is checked when the rule is saved, so a typo is a `400`
rather than a rule that looks configured and is not. A value that normalizes
to nothing — a date that will not parse, a path with no base to resolve
against — is treated as no match, and the next rule in the chain is tried.

A name that already holds a **list** in `extra` collects rather than
replaces: `categories` arrives from the feed as an array, so an
`article:section` rule and an `article:tag` rule both contribute rather than
competing. The first-match short-circuit below does not apply to a list.

#### Priority — which rule wins

Several rules may assign one field, and they are a **chain**, not a contest.
Rules for a field are sorted by `priority` (highest first, ties in the order
written) and run **in turn until one yields meaningful data**. The first that
does wins; the rest are never evaluated.

The short-circuit is the design rather than an optimisation. It is how "try
the precise selector, fall back to the general one" is said out loud, and it
means a page whose byline is where you expect never pays for the four
fallbacks behind it. Priorities are per field: `title`'s ordering says nothing
about `author`'s. The default is `0`, which is also the floor, so a rule set
that sets none behaves as a plain ordered list.

#### Validation — what counts as meaningful

A selector can be right about *where* a value lives and wrong about *what* it
found. `.byline` on a page that has no byline may return a share prompt, a
date, or the site's name — and without a check, that becomes the byline.

So a rule may carry a `validation` regex, and a value that fails it is treated
as **no match at all**: the chain continues to the next rule. That is what
makes a fallback chain trustworthy rather than merely ordered.

```toml rules
# The real byline, but only if it looks like a name.
[[rules]]
field      = "author"
type       = "css"
value      = ".article .byline .author"
priority   = 10
validation = "^[A-Z][a-z]+ [A-Z]"

# Anything is better than nothing, but only once the precise one has failed.
[[rules]]
field    = "author"
type     = "attr"
value    = "meta[name=author]@content"
priority = 0
```

A match is meaningful when it is non-empty after trimming, matches the
rule's validation if it has one, and survives normalization. Nothing in the
chain matching leaves the field exactly as the feed sent it — a selector
written for a layout the publisher has since changed degrades to the feed's
own value rather than blanking the field. An invalid expression is skipped
rather than failing the batch.

The pattern is compiled when the rules are stored, through the same builder a
`regex` rule uses, so "will it compile?" and "will it fire?" are one question:
a typo is a `400` at authoring time rather than a rule that silently never
wins its field.

#### The five kinds a rule can be

| Kind | Value | Yields |
|---|---|---|
| `css` | a selector | the element's **inner HTML** |
| `xpath` | an expression | the node's string value, tags stripped |
| `regex` | a pattern | the first capture, else the whole match |
| `attr` | `selector@attribute` | the attribute's value |
| `jsonld` | `path` or `Type/path` | a value out of the page's JSON-LD |

`attr` exists because **a `css` rule on a `<meta>` returns nothing**. The tag
is void; its value is in an attribute. The `@` is split on the *last* one, so
`meta[content="a@b"]@content` still reads as one selector.

`jsonld` reaches the other convention. A page routinely carries several
unrelated objects — an `Organization`, a `WebSite`, a `BreadcrumbList` — so
a path may be scoped: `NewsArticle/author.name` finds the journalist where a
bare `name` finds the newspaper. A leading `*` matches any type *ending* in
the name (`*NewsArticle` catches the `ReportageNewsArticle` the BBC emits on
every story), and only a suffix, so a rule cannot widen into the objects
beside the article. `@graph` and arrays are flattened, because that is what
generators emit; a dotted path steps into the first element of a list; and a
block that is not valid JSON is skipped rather than costing the page its good
one.

`css` and `attr` both take the **first match with something in it**, not the
first match: templates emit `<meta name="author" content="">` above the real
byline.

#### Rules nest, and only markup can narrow

A rule with children assigns nothing itself: it narrows the document, and its
children are asked of what it matched. That is what the `·` in the field
column above means. `h1` on its own finds the site name in the page's nav;
selecting the article first turns each child rule into a local question that
stays right when the page around it changes.

Narrow with `css` or `regex`. Both hand their children markup — a CSS match
keeps its inner HTML, a regex match is a slice of the document as written.
`xpath`, `attr` and `jsonld` yield text, so a child would be given prose and
match nothing; the server refuses children on those kinds, asking the kind
whether it yields markup rather than naming the three, so the next kind added
cannot be forgotten.

A rule with children carries no field, no priority and no validation — each
would look as though it applied to the children and silently would not, so
the server refuses all three there rather than ignoring them. Put them on the
child that names the field.

Rules are set from a TOML file, and replaced as a set:

```toml rules
[[rules]]
field = "title"
type  = "css"
value = "article.post h1"

# A rule with children narrows and assigns nothing itself.
[[rules]]
type  = "css"
value = "article.post"

  [[rules.rules]]
  field = "author"
  type  = "css"
  value = ".byline"
```

```bash
rssa feed rules https://example.com/feed --from rules.toml
rssa feed rules https://example.com/feed --clear
```

Every expression is compiled before anything is stored, so a typo is a `400`
rather than a rule that silently never matches.

#### The defaults: one ruleset for most of the web

News publishers converged on Open Graph and schema.org years ago, because
search engines and social networks made it worth emitting. So the shipped
default is not a guess about any one site — it is the format the sites already
agreed on, and per-site rules become *exceptions that outrank it*.

The defaults live in `crates/rssa-data/rulesets/`, one file per
specification, composed by `microdata.toml`:

| Ruleset | Reads |
|---|---|
| `open-graph` | `og:title`, `og:description`, `og:url`, `og:image`, `og:site_name`, and the `article:` object type — published, modified, author, section and tags |
| `twitter-cards` | `twitter:title`, `twitter:description`, `twitter:image`, `twitter:url` — the overrides a publisher writes when the card should differ from Open Graph |
| `schema-org` | `Article` / `NewsArticle` / `BlogPosting` in JSON-LD — headline, description, author, url, dates, image, language, body, sections, publisher — plus the older `itemprop` microdata |
| `html` | `<title>`, `<h1>`, `<link rel="canonical">`, `<html lang>`, `<meta name="description">`, `<meta name="author">`, `<meta name="date">`, `<time datetime>`, and the page icon |

**They fill gaps; they never overwrite.** A site's own rules run first and win
outright — that is what a per-site rule is for — and the defaults then fill
only what is still missing. The asymmetry is not politeness: at parse time
the rules run against the feed's `<content:encoded>`, an article fragment
with no `<meta>` in it, and `h1` at priority 1 matches a subheading inside the
body perfectly well. Allowed to overwrite, the defaults would replace a good
feed title with that subheading on every feed shipping full content.

The priorities encode how much a source is worth trusting *for that field*:
Open Graph and the two plain-HTML tags publishers verify
(`link[rel=canonical]`, `meta[name=author]`, `html@lang`) at 30, other
`<meta>` at 20, JSON-LD at 10, `itemprop` at 5, the page itself at 1 and 0.
JSON-LD sits *below* the meta tags on purpose — it carries more and is more
often wrong, since a generator will happily emit a stale copy beside three
unrelated objects.

Two validations in the defaults exist to make a bad match **fall through**
rather than stop the chain: a date must start like an ISO-8601 one, or a
template emitting `content="unknown"` costs the page the real date two rules
below; and an author must contain no colon, because `article:author` is
*specified* as a profile URL and about half of publishers put a name in it
anyway — without the check every BBC article would be written by
`https://www.facebook.com/bbcnews`. "No colon" rather than "does not start
with `https://`" because the `regex` crate has no look-around, and the
validator says so.

Each file's comments carry the measured coverage of its tags across the
shipped feeds, and the reasoning behind every priority that departs from the
bands above.

#### Reading pages, not just feeds

At parse time a rule sees the feed's own markup. To run the same rules against
the **article page**, put `extract` in the chain and `fields` after it —
`extract` keeps the markup of the page it fetched for exactly this:

```toml
[pipeline]
stages = ["normalize", "extract", "fields", "language"]
```

The `fields` stage reads **only** a fetched page. Without `extract` before it
there is nothing for it to do: the feed's document was handled at parse time,
and an event's `content` is prose by the time it reaches a stage, so a
selector would match nothing. It never changes `url` either: identity was
settled at parse time from the URL the item had then, and a canonical-URL rule
on the fetched page cannot re-key the event, so it must not rewrite what the
key was made from.

### `validate`: doubting what does not look like a story

A crawl of a news site collects the odd thing that is not a story: the terms
page, the cookie notice, a section index. Every one has a URL and a title.
What it lacks is what nearly every real story from the same source has — a
byline, a date, a summary — and that is the only signal there is.

`validate` profiles the source from the events already stored for it — which
fields and `extra` entries nearly every one carries — and an event missing
more of those than a source's stories plausibly do is marked **`valid =
false`**. Nothing is dropped: a wrong doubt costs a flag a person can flip
(`rssa event valid <url>`), a wrong drop costs the story.

```toml
[pipeline.options.validate]
min_sample        = 20    # events a source needs before its profile means anything
expected_fraction = 0.9   # how much of the sample must carry a field for it to be expected
allowed_missing   = 1     # a single missing byline is ordinary
sample            = 200   # stored events to profile from
```

Not in the default chain: a source needs a sample before its profile means
anything, and until then every event passes.

## Exporters export events

Every batch the stages return goes to every enabled exporter, concurrently,
with their failures isolated: a NATS broker being down must not stop events
reaching the database.

| Exporter | Does |
|---|---|
| `surrealdb` | Stores events in the embedded SurrealDB database. The primary store: its outcome is the run's outcome. |
| `jsonl` | Writes one JSON object per event, to a file or stdout. `include_content = false` by default, because bodies dominate the file. |
| `webhook` | POSTs events to an HTTP endpoint, as one array per batch or one request per event. |
| `nats` | Publishes events to a NATS subject; `{domain}` and `{source}` in the subject are substituted per batch. |

Only the primary store decides whether the run counts as successful, because
that is the one whose failure means the event is genuinely lost. Once it has
succeeded the engine publishes `EventsStored { run_id, uri, events, at }` on
the bus, carrying the stored URLs so the TUI can prepend what just landed
without refetching. A partial failure elsewhere — a webhook refusing half a
batch — is reported on the run rather than dropped, or a dead endpoint would
look like a healthy feed for a week.

## Deduplication has two layers

`drop_stored` removes what it can see. The **store** is what actually
guarantees it: the record id of an event *is* its URL, so `Events::store` is
an upsert by identity, and two runs of the same URI racing each other, or two
downloaders of one URI in the same batch, are settled there rather than in
memory.

A second arrival is **merged**, not overwritten: a fixed field is replaced
only by a non-empty value, `published` and `modified` fill in if absent,
`extra` is joined key by key with the newcomer winning, `provenance` is
unioned, and `read` and `starred` are the reader's and are never touched.
Nothing is emptied by an arrival that simply did not know it — which is how
the feed's date and the page's body end up on one event.

The `surrealdb` exporter counts `Created` as exported and anything else as a
duplicate, not an error: on an unchanged feed, that is the expected outcome of
every poll.

## Next

- [Downloaders](downloaders.md) — what produces the raw items in the first place
- [Plugins](plugins.md) — writing a stage of your own
- [Engine](engine.md) — the lanes the batch travels through
