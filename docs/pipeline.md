# Merge and the pipeline

![Fan-out, merge, and the stage chain](diagrams/pipeline.svg)

## Why merge exists

A source can name several downloaders:

```bash
rssa feed create https://example.com/x -d feed -d html
```

Both fetch the same URI and see the same stories through different windows. The
feed gives clean metadata and a truncated summary; the scraper gives the whole
article body but a messier title. Storing both would be wrong. Picking one would
throw away what the other knew.

So the merge folds them. Items are grouped by the strongest identity available
— URL, else the feed's guid, else the lowercased title — and each group becomes
one item:

| Field | Rule |
|---|---|
| `content`, `summary` | The longest wins — this is the point of running a scraper alongside a feed |
| `author`, `guid` | First non-empty wins |
| `published_at` | The **earliest** — when the story appeared, not when we noticed |
| `categories`, `media` | Unioned, deduplicated |
| `provenance` | Every contributing downloader is recorded |

The result is order-independent: the same inputs produce the same item whichever
downloader reports first.

## The stages

Stages run in the order `[pipeline].stages` lists. The default order is not
arbitrary:

1. **`fields`** — apply the source's own extraction rules, pulling each field's
   real value out of the HTML the feed put it in. Nothing to do for a source
   with no rules, which is most of them.
2. **`normalize`** — canonicalize the URL (strip `utm_*` and friends, lowercase
   the host, drop the fragment and trailing slash), strip markup, decode
   entities, sanity-check dates. Title, summary, author, categories **and the
   body** are all cleaned: a feed's `<content:encoded>` is raw HTML while
   `extract`'s output is plain text, so leaving the body alone made one field
   markup or prose depending on where it came from, and both `extract` and
   `language` then measured the wrong thing. Fingerprints do not include the
   body, so this changes no item's identity.
3. **`fingerprint`** — hash the normalized identity with blake3.
4. **`dedupe`** — drop what is already stored, in one query per batch.
5. **`language`** — detect the language.

`fields` must come **before** `normalize`, because the rules read HTML and
`normalize` is what strips it out; running it after would hand every selector a
document with no tags in it and every rule would quietly match nothing. That is
not left to this paragraph — `engine::preflight` refuses the order at startup.
`fingerprint` must follow `normalize`, or one story reached by two spellings of
its URL would hash to two different values and be stored twice. `dedupe` must
follow `fingerprint`, since that is what it compares. `language`
comes after `dedupe` so its cost is only paid on genuinely new items — which,
on a feed polled hourly, is almost none of them.

## The fingerprint

Stability and discrimination pull against each other, so the inputs are chosen
carefully:

- The **canonical URL** when there is one, because that identifies a document.
- Else the **guid**, which is what the publisher says identifies it.
- Else **title and publication date** together — publishers reuse titles
  ("Morning briefing"), so the date has to be in there.

Deliberately **not** the title on its own: publishers retitle stories after
publishing, and a fingerprint that moved when they did would store the article a
second time.

Two options change the shape:

```toml
[pipeline.options.fingerprint]
per_source = false   # true: the same story in two feeds is stored twice
prefer_guid = false  # true: trust the publisher's guid over the URL
```

A guid is only globally meaningful if it is a **URI**. RSS requires
`<guid>` to be unique within one feed and nothing more —
`isPermaLink="false"` says so outright — so `<guid>1234</guid>` is an ordinary
thing for two unrelated publishers to emit. A guid with no scheme is therefore
scoped to its feed; one with a scheme (`https:`, and equally the `tag:` and
`urn:uuid:` forms an Atom `<id>` takes, which RFC 4287 requires to be
universally unique) identifies the story itself and still merges across feeds.

> **Upgrading.** That scoping changed in `v0.1.2`, so items already stored
> whose identity came from a **bare-token** guid will fingerprint differently
> and be stored a second time on the next poll of their feed. A guid that is a
> URI is unaffected, as is any item identified by its URL.
>
> Which items those are is not only a `prefer_guid` question. The identity is
> the URL *or* the guid, whichever is available, so an entry with **no link at
> all** — a podcast or mailing-list archive that carries only
> `<guid isPermaLink="false">1234</guid>` — took the guid path on the default
> settings too, and is affected the same way. It is a one-off; prune the
> affected feed first if you would rather not have the duplicates.

## `language`: detecting, and filtering on, the language

Detection needs a paragraph to work with — a five-word headline cannot separate
Danish from Norwegian — so a short item is left with no language rather than a
guessed one:

```toml
[pipeline.options.language]
min_confidence = 0.5
min_chars      = 40
only           = ["en", "de"]   # empty keeps everything
```

`only` accepts **either** ISO 639-1 (`"en"`) or the ISO 639-3 codes detection
actually reports (`"eng"`); they are normalised before being compared, so
whichever you reach for is the one that works.

An item whose language could not be determined is **kept**, not dropped.
Filtering it out would silently discard exactly the short headlines that are
most likely to be in the language being asked for.

## `fields`: extraction rules, per source

A feed's `<description>` is often a slab of HTML with the real summary somewhere
inside it, next to a share widget and a tracking pixel; a `<title>` sometimes
carries the site name, the section and the headline joined by pipes. A source
can say where its fields actually are:

```
$ rssa feed rules https://example.com/feed
https://example.com/feed
FIELD     TYPE   VALUE
title     css    article.post h1
·         css    article.post
  author  css    .byline
  summary xpath  //div[@class='body']/p[1]
```

Three columns, which is the whole model: the **field** to assign
(`title`, `summary`, `content`, `author`, `url`, `lang`), the **type** of
expression (`css`, `xpath`, `regex`), and the **value** — the selector, the
XPath expression or the pattern. A regex takes its first capturing group, or
the whole match when the pattern has none.

Rules **nest**. A rule with children assigns nothing itself: it narrows the
document, and its children are asked of what it matched. That is what the `·`
in the field column above means — a rule that both named a field and had
children would be stored looking as though the field were in force and never
write it, so the server refuses that shape outright.

Narrow with a **CSS selector or a regex**. Both hand their children markup: a
CSS match keeps its inner HTML, and a regex match is a slice of the document as
it was written. XPath cannot narrow — it yields a node's *string value*, which
is its text with every tag removed, so its children would be given prose with
no elements left to match. The server refuses an XPath rule with children for
that reason; use XPath for the value itself, at the leaf. Nesting is not decoration — `h1` on its own finds the
site name in the page's nav, and selecting the article first turns each child
rule into a local question that stays right when the page around it changes.

A rule that matches nothing leaves the field as the feed sent it. A selector
written for a layout the publisher has since changed degrades to the feed's own
value rather than blanking the field, and an invalid expression is skipped
rather than failing the batch.

### Priority — which rule wins

Several rules may assign the same field, and they are a **chain**, not a
contest. Rules for one field are sorted by `priority` (highest first, ties in
the order written) and run **in turn until one yields meaningful data**. The
first that does wins; the rest are never evaluated.

The short-circuit is the design rather than an optimisation. It is how "try the
precise selector, fall back to the general one" is said out loud, and it means a
page whose byline is where you expect never pays for the four fallbacks behind
it. Under a crawl, where each rule is a document parse repeated across every
page fetched, that is most of the work.

Priorities are **per property**: `title`'s ordering says nothing about
`author`'s. The default is `0`, which is also the floor, so ordering is a matter
of promoting a rule above the unranked crowd rather than demoting others below
it. A rule set that sets no priorities behaves as a plain ordered list.

### Validation — what counts as meaningful

A selector can be right about *where* a value lives and wrong about *what* it
found. `.byline` on a page that has no byline may return a share prompt, a date,
or the site's name — and without a check, that becomes the article's author.

So a rule may carry a `validation` regex, and a value that fails it is treated
as **no match at all**: the chain continues to the next rule. That is what makes
a fallback chain trustworthy rather than merely ordered.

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

A match is meaningful when it is non-empty after trimming and, if the rule has
one, matches its validation regex. Nothing in the chain matching leaves the
field exactly as the feed sent it — a selector written for a layout the
publisher has since changed degrades to the feed's own value rather than
blanking the field.

The validation pattern is compiled when the rules are stored, so a typo is a
`400` at authoring time. Left unchecked it would fail on every fetch, where a
pattern that cannot build is indistinguishable from a value that simply did not
match, and the rule would silently never win its field.

A rule with children assigns nothing, so it orders nothing and validates
nothing; the server refuses a `priority` or a `validation` there rather than
ignoring it. Put both on the child that names the field. `rssa feed rules`
prints `·` in the priority column for those rows.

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

The server compiles every expression before storing it, so a typo is a `400`
rather than a rule that silently never matches.

### Reading pages, not just feed fields

What a rule sees is the item's own markup: `content` when the feed sent any,
otherwise `summary`. Put `extract` **before** `fields` and the rules run against
the fetched article instead — `extract` puts the page it fetched into `content`
— which is how the same three columns pull structured data out of an HTML page:

```toml
[pipeline]
stages = ["normalize", "fingerprint", "dedupe", "extract", "fields", "language"]
```

That ordering costs the `fields` stage its place ahead of `normalize`, so it is
the one arrangement where `normalize` runs on the feed's HTML rather than on the
extracted values. It is a legitimate configuration and preflight allows it;
`extract` before `fingerprint` is the one it warns about, and `dedupe` before
`fingerprint` the one it refuses.

## `extract`: recovering a truncated body

Most feeds ship a teaser. The `extract` stage visits the article itself and
pulls the readable text out of it, so search has something to match and the
reader pane has something to show.

It is **not in the default chain**, because it turns one request per feed into
one per new item — a decision to make deliberately rather than inherit:

```toml
[pipeline]
stages = ["normalize", "fingerprint", "dedupe", "extract", "language"]

[pipeline.options.extract]
min_content_chars = 600   # only fetch when the stored body is shorter than this
concurrency       = 4
```

Its position matters: **after `dedupe`**, so it never fetches an article already
stored. On a feed polled hourly that is the difference between a handful of
requests a day and one per item per poll.

It fails softly by design. A body that cannot be fetched or found leaves the
item as it was — a poorer item, not a broken run — and a run of consecutive
failures stops the stage early rather than walking a whole feed of dead links.

## Topics are tags you apply

A topic is a name and a description. Nothing derives one: no rule engine, no
matching against an item's fields, no pass over the corpus to catch up. You
create the vocabulary you want and you put labels on things.

```bash
rssa topic create crypto -d 'coins, chains, exchanges'
rssa item tag   <id> crypto
rssa item untag <id> crypto
```

In the TUI, `t` on an item opens a picker over every topic, with the ones the
item already carries marked; Space toggles each. The Topics view (Tab) adds,
describes and deletes them.

There was a rule engine here — substrings and regexes, matched at ingest and
replayable over stored items with `rssa topic apply`. It is gone, along with
`topic.rules`, the `topics` pipeline stage and `POST /items/retag`. What is left
is what the word means.

Search itself is unaffected — `rssa search bitcoin` finds the item either way.
Topics only narrow it.

## Deduplication has two layers

The `dedupe` stage removes what it can see. The **unique index** on
`item.fingerprint` is what actually guarantees it — two runs of the same source
can race, and only the database can settle that. The store exporter therefore
treats a unique violation as a duplicate count, not an error: on an unchanged
feed, that is the expected outcome of every poll.

## Next

- [Downloaders](downloaders.md) — what produces the items in the first place
- [Plugins](plugins.md) — writing a stage of your own
