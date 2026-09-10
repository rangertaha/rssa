# Merge and the pipeline

![Fan-out, merge, and the stage chain](diagrams/pipeline.svg)

## Why merge exists

A URI can name several downloaders:

```bash
rssa feed create https://example.com/x -d feed -d html
```

Both fetch the same URI and see the same stories through different windows. The
feed gives clean metadata and a truncated summary; the scraper gives the whole
article body but a messier title. Storing both would be wrong. Picking one would
throw away what the other knew.

So the merge folds them. Raw items are grouped by the strongest identity
available — URL, else the feed's guid, else the lowercased title — and each
group becomes one **object**, of kind `article` unless the URI says otherwise:

| Property | Rule |
|---|---|
| `content`, `summary` | The longest wins — this is the point of running a scraper alongside a feed |
| `author`, `guid` | First non-empty wins |
| `published_at` | The **earliest** — when the story appeared, not when we noticed |
| `categories`, `media` | Unioned, deduplicated |
| `provenance` | Every contributing downloader is recorded |

The result is order-independent: the same inputs produce the same object
whichever downloader reports first.

## A stage processes objects of a given type

Every stage but one acts on **properties**: `normalize` cleans `content`,
`language` writes `lang`, `extract` fetches `url` and fills the body. Those
names are true of an `article` and of nothing else in particular — a `person`
declared through the catalog calls its body something else entirely.

So a stage **declares which object types it processes**, and the pipeline hands
it only those. That is what makes naming a property honest: `normalize` says
`"content"` because it processes articles, and that is its stated contract
rather than an assumption about whatever it happens to be given.

What it changes is the failure. Before, a stage handed a `person` looked for a
property that was not there, did nothing, and said nothing — a type could be
declared, stored and queried while the whole pipeline stepped over it in
silence. Now the objects a stage will not touch are known, and an object that
no stage handles is logged as such and passes through to the exporters
unprocessed, which is a legitimate outcome for a type nobody has written a
stage for.

A stage that names no property at all may declare no scope, and that is the
test for whether one may: it works on a type that does not exist yet. No
shipped stage does — identity and deduplication, which were the one case,
happen on items before the pipeline runs.

Writing a stage for a new type means writing a stage. There is no way to point
`normalize` at a `person` and have it work, and that is the point: it would
have to be told which property is the body, and a stage that has to be told is
a stage that can be told wrong.

## The stages

Stages run in the order `[pipeline].stages` lists. The default chain is short,
because the two things that used to open it — extraction rules and identity —
happen **before** any stage, on the item (see the next two sections):

1. **`normalize`** — strip markup, decode entities, sanity-check dates, and
   check the URL is one a reader can open. Title, summary, author, categories
   **and the body** are all cleaned: a feed's `<content:encoded>` is raw HTML
   while `extract`'s output is plain text, so leaving the body alone made one
   field markup or prose depending on where it came from, and both `extract`
   and `language` then measured the wrong thing. The key does not include the
   body, so this changes no object's identity.
2. **`language`** — detect the language.

`extract` and `fields` are available and not in the default chain: `extract`
fetches each article, and `fields` runs the URI's rules against the page it
fetched. `fields` must come **after** `extract` to have anything to read, and
`extract` must come after `normalize` — `engine::preflight` refuses `fields`
after `normalize` unless `extract` sits between them.

## Extraction rules run at extraction

A URI's rules (see [`fields`](#fields-extraction-rules-per-uri) below) run
against the feed's own document — `<content:encoded>`, else the summary — the
moment the downloader hands an item over, **before it is normalized and before
it is keyed**. That order is the point. A rule reading `link[rel=canonical]` is
what the key should be computed from, and it was not while the rules were a
stage that ran after the key was fixed: the same story reached through an AMP
path and its canonical address was two objects. And a rule matching a relative
`img@src` must resolve against the link as published, before canonicalization
has dropped its trailing slash, or `/blog/post/images/lead.jpg` becomes
`/blog/images/lead.jpg` and a 404.

The URL a rule produces is canonicalized like every other `url`-valued
property (strip `utm_*` and friends, lowercase the host, drop the fragment and
trailing slash), so two spellings of one address have met before the key is
computed from it.

Every stage only ever sees what is **new**. There is no `fingerprint` stage and
no `dedupe` stage: both happen on items, before anything is an object, which is
the next section.

## Identity: items are keyed, and duplicates never become objects

Between a downloader's raw item and the object the pipeline receives there is
an **item** — normalized values under the type's property names — and that is
where identity is settled. Each item is keyed, the store is asked once per run
which of those keys this URI has already stored, and those items are dropped
on the spot. On a feed polled hourly that is almost all of them, and nothing
downstream pays for any of it: no stage runs, no exporter is handed a thing it
has seen, and `extract` can sit anywhere in the chain without fetching an
article that is already stored.

Two things are deliberately NOT the same as "already stored". A second URI
contributing to the same story — the article page a feed linked to keys the
same as the feed's entry, because both key on the URL — goes through, and
`Objects::upsert` folds it into what is there. And two runs of one URI racing
each other are settled by the unique index at the store, which the exporter
counts as a duplicate rather than an error.

The key must be **stable** (the same story keys the same on every poll, for
ever) and **discriminating** (two different stories never collide). Those pull
against each other, so the inputs are chosen carefully:

- The **canonical URL** when there is one, because that identifies a document.
- Else the **guid**, which is what the publisher says identifies it.
- Else **title and publication date** together — publishers reuse titles
  ("Morning briefing"), so the date has to be in there.

Deliberately **not** the title on its own: publishers retitle stories after
publishing, and a key that moved when they did would store the article a
second time.

The URL is the canonical one — the `url` normalizer strips `utm_*` and its
kin, lowercases the host and drops the fragment and trailing slash before the
key is computed — so two spellings of one URL have met before they are hashed.

Two options change the shape:

```toml
[items]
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

> **Upgrading.** That scoping changed in `v0.1.2`, so objects already stored
> whose identity came from a **bare-token** guid will key differently and be
> stored a second time on the next poll of their feed. A guid that is a URI is
> unaffected, as is anything identified by its URL.
>
> Which ones those are is not only a `prefer_guid` question. The identity is
> the URL *or* the guid, whichever is available, so an entry with **no link at
> all** — a podcast or mailing-list archive that carries only
> `<guid isPermaLink="false">1234</guid>` — took the guid path on the default
> settings too, and is affected the same way. It is a one-off; prune the
> affected feed first if you would rather not have the duplicates.

## `language`: detecting, and filtering on, the language

Detection needs a paragraph to work with — a five-word headline cannot separate
Danish from Norwegian — so a short object is left with no language rather than a
guessed one:

```toml
[pipeline.options.language]
min_confidence = 0.9
min_chars      = 40
only           = ["en", "de"]   # empty keeps everything
```

**0.9 is the detector's own bar**, not a taste: `whatlang::Info::is_reliable()`
is exactly `confidence > 0.9`, so anything below it is an answer the library
does not stand behind.

It matters because the detector knows **69 languages** and the world has rather
more. Icelandic is not among them, so Icelandic text does not detect *badly* —
it detects as one of the 69, every time, and the confidence measures which wrong
answer fits best. A real crawl of an Icelandic newspaper filed 48 articles as
Welsh and 19 as Tagalog, one of them scoring 0.751: past the old 0.5 default and
nowhere near reliable.

The higher bar costs recall — 14% of labels on that crawl — and that is the
right trade. A missing language is visibly unknown; a wrong one is what `only`
filters on, so it silently excludes exactly the articles it was set up to
include.

`only` accepts **either** ISO 639-1 (`"en"`) or the ISO 639-3 codes detection
actually reports (`"eng"`); they are normalised before being compared, so
whichever you reach for is the one that works.

An object whose language could not be determined is **kept**, not dropped.
Filtering it out would silently discard exactly the short headlines that are
most likely to be in the language being asked for.

### A site's own language outranks detection

Detection is the *last* resort, not the first. The order of authority is:

1. **What the feed declared** — the publisher saying so, about this feed.
2. **What the site is known to publish in** — `domain.lang`, from a seed
   directory or an operator.
3. **Detection.**

Each is more specific evidence than the next. The first two are applied in the
[merge lane](engine.md), which can read the store; the `language` stage skips
anything that already carries a `lang`, which is what makes the layering work
with no coordination between them.

This is what actually fixes the Icelandic case rather than only reducing it: a
site whose language is outside the detector's set can never be detected
correctly at any threshold, and it does not have to be — the site already said.

## `fields`: extraction rules, per URI

A feed's `<description>` is often a slab of HTML with the real summary somewhere
inside it, next to a share widget and a tracking pixel; a `<title>` sometimes
carries the site name, the section and the headline joined by pipes. A URI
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

A rule may also carry a **`target`** — `{ kind = "person", relation =
"authored_by" }` — saying what the values it extracts *name*. That is a
declaration by the site's author, checked against the catalog when the rules
are written, and the [classifier](classifier.md) that maps values to objects
uses it as a prior. Nothing in the code assumes it.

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

### The five kinds a rule can be

| Kind | Value | Yields |
|---|---|---|
| `css` | a selector | the element's **inner HTML** |
| `xpath` | an expression | the node's string value, tags stripped |
| `regex` | a pattern | the first capture, else the whole match |
| `attr` | `selector@attribute` | the attribute's value |
| `jsonld` | `path` or `Type/path` | a value out of the page's JSON-LD |

`css` and `regex` keep markup, so they can **narrow**: a rule with children
hands them what it matched. The other three yield text, so a child would be
given prose and match nothing — and the validator refuses them, asking
`RuleKind::yields_markup` rather than naming the kinds, so the next kind added
cannot be forgotten.

`attr` exists because **a `css` rule on a `<meta>` returns nothing**. The tag is
void; its value is in an attribute. Before it, a ruleset covering Open Graph
could not be written down.

`jsonld` reaches the other convention. A page routinely carries several
unrelated objects — an `Organization`, a `WebSite`, a `BreadcrumbList` — so a
path may be scoped: `NewsArticle/author.name` finds the journalist where a bare
`name` finds the newspaper. `@graph` and arrays are flattened, because that is
what generators emit, and a block that is not valid JSON is skipped rather than
costing the page its good one.

### The defaults: one ruleset for most of the web

News publishers converged on Open Graph and schema.org years ago, because search
engines and social networks made it worth emitting. So the shipped default is
not a guess about any one site — it is the format the sites already agreed on,
and per-site rules become *exceptions that outrank it*.

Measured against 37 live news sites, one per site, with no per-site rules at
all:

| Property | Extracted |
|---|---|
| `title` | 37/37 |
| `lang` | 36/37 |
| `url` | 36/37 |
| `summary` | 34/37 |
| `published_at` | 28/37 |
| `author` | 27/37 |

**They fill gaps; they never overwrite.** A site's own rules run first and win
outright — that is what a per-site rule is for — and the defaults then fill only
what is still missing. The asymmetry is not politeness: at extraction the rules
run against the feed's `<content:encoded>`, an article fragment with no
`<meta>` in it, and `h1` at priority 1 matches a subheading inside the body
perfectly well. Allowed to overwrite, the defaults would silently replace a good
feed title with that subheading on every feed shipping full content.

Measured over 173 articles from five feeds, with `extract` before `fields`:
**author rose from 35% to 76%**, and everything else sat between 94% and 100%.

The priorities encode how much a source is worth trusting: `og:` at 30, other
`<meta>` at 20, JSON-LD at 10, the page itself at 0. JSON-LD sits *below* the
meta tags on purpose — it carries more and is more often wrong, since a
generator will happily emit a stale copy beside three unrelated objects.

Two rules carry a `validation` pattern, and both exist to make a bad match
**fall through** rather than stop the chain:

- A published date must start like an ISO-8601 one. A template emitting
  `content="unknown"` otherwise costs the page the real date sitting two rules
  below.
- An author must contain no colon. `article:author` is *specified* as a profile
  URL and about half of publishers put a name in it anyway; without this,
  `https://example.com/authors/jsmith` becomes a byline.

  Written as "no colon" rather than "does not start with `https://`" because the
  `regex` crate has no look-around — that is what buys it linear-time matching —
  so the natural spelling does not compile, and the validator says so.

### Reading pages, not just feed fields

At extraction a rule sees the feed's own markup: `content` when the feed sent
any, otherwise `summary`. To run the same rules against the **article page**,
put `extract` in the chain and `fields` after it — `extract` keeps the markup
of the page it fetched for exactly this — which is how the same three columns
pull structured data out of an HTML page:

```toml
[pipeline]
stages = ["normalize", "extract", "fields", "language"]
```

`extract` keeps a copy of the page's markup on the batch for exactly this — it
is not stored, exported or seen by a reader, and it is capped at 64k because
every tag these rules read lives in `<head>`. Without it the arrangement looked
right and did nothing: `extract` keeps only readable TEXT, so a rule placed
after it was handed prose with no `<meta>`, no `link[rel=canonical]` and no
JSON-LD in it, and matched nothing on every article, silently.

The `fields` stage reads ONLY a fetched page. Without `extract` before it, it
has nothing to do: the feed's document was handled at extraction, and by the
time an object reaches a stage its body is prose — `normalize` and `extract`
both keep readable text — so a selector would match nothing and a regex rule
would match the wrong thing. It never changes `url` either: identity was
settled at extraction from the URL the item had then, and a canonical-URL rule
on the fetched page cannot re-key the object, so it must not rewrite what the
key was made from.

## `extract`: recovering a truncated body

Most feeds ship a teaser. The `extract` stage visits the article itself and
pulls the readable text out of it, so search has something to match and the
reader pane has something to show.

It is **not in the default chain**, because it turns one request per feed into
one per new object — a decision to make deliberately rather than inherit:

```toml
[pipeline]
stages = ["normalize", "extract", "language"]

[pipeline.options.extract]
min_content_chars = 600   # only fetch when the stored body is shorter than this
concurrency       = 4
```

It never fetches an article that is already stored, wherever it sits in the
chain: duplicates are dropped before any stage runs. On a feed polled hourly
that is the difference between a handful of requests a day and one per object
per poll.

It fails softly by design. A body that cannot be fetched or found leaves the
object as it was — a poorer object, not a broken run — and a run of consecutive
failures stops the stage early rather than walking a whole feed of dead links.

## Topics are tags you apply

A topic is a name and a description. Nothing derives one: no rule engine, no
matching against an object's properties, no pass over the corpus to catch up.
You create the vocabulary you want and you put labels on things.

```bash
rssa topic create crypto -d 'coins, chains, exchanges'
rssa object tag   <id> crypto
rssa object untag <id> crypto
```

A tag is an **edge** — `object -tagged-> topic` — not a column, so it is a row
of its own and can record who applied it and whether a rule did. It also means a
read has to ask for the traversal; every one of them does, through a single
projection constant, so a query that forgets it fails to decode rather than
returning objects whose tags have quietly vanished.

In the TUI, `t` on an object opens a picker over every topic, with the ones the
object already carries marked; Space toggles each. The Topics view (Tab) adds,
describes and deletes them, and its USED column counts the objects carrying
each — the only way to tell a topic in daily use from one nobody ever applied.

There was a rule engine here — substrings and regexes, matched at ingest and
replayable over stored objects with `rssa topic apply`. It is gone, along with
`topic.rules`, the `topics` pipeline stage and its retag route. What is left is
what the word means.

Search itself is unaffected — `rssa search bitcoin` finds the object either
way. Topics only narrow it.

## Deduplication has two layers

The item check removes what it can see. The **unique index** on `object.key`
is what actually guarantees it — two runs of the same URI can race, and only
the database can settle that. The store exporter therefore treats a unique
violation as a duplicate count, not an error: on an unchanged feed, that is the
expected outcome of every poll.

## Next

- [Downloaders](downloaders.md) — what produces the raw items in the first place
- [Plugins](plugins.md) — writing a stage of your own
