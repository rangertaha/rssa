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

1. **`normalize`** — canonicalize the URL (strip `utm_*` and friends, lowercase
   the host, drop the fragment and trailing slash), strip markup, decode
   entities, sanity-check dates. Title, summary, author, categories **and the
   body** are all cleaned: a feed's `<content:encoded>` is raw HTML while
   `extract`'s output is plain text, so leaving the body alone made one field
   markup or prose depending on where it came from, and both `extract` and
   `language` then measured the wrong thing. Fingerprints do not include the
   body, so this changes no item's identity.
2. **`fingerprint`** — hash the normalized identity with blake3.
3. **`dedupe`** — drop what is already stored, in one query per batch.
4. **`language`** — detect the language.
5. **`topics`** — apply topic rules.

`fingerprint` must follow `normalize`, or one story reached by two spellings of
its URL would hash to two different values and be stored twice. `dedupe` must
follow `fingerprint`, since that is what it compares. `language` and `topics`
come after `dedupe` so their cost is only paid on genuinely new items — which,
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

## `extract`: recovering a truncated body

Most feeds ship a teaser. The `extract` stage visits the article itself and
pulls the readable text out of it, so search has something to match and the
reader pane has something to show.

It is **not in the default chain**, because it turns one request per feed into
one per new item — a decision to make deliberately rather than inherit:

```toml
[pipeline]
stages = ["normalize", "fingerprint", "dedupe", "extract", "language", "topics"]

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

## Topic rules apply at ingest, and can be applied afterwards

The `topics` stage tags items as they pass through it, so a rule created today
does not reach yesterday's items. That is the trade for tagging costing no
database round-trip: the stage reads the topic list from its pipeline context,
which the API refreshes whenever topics change.

To apply a rule to what you already have:

```bash
rssa topic create crypto -r bitcoin
rssa topic apply                  # every topic, one pass over the corpus
rssa topic apply crypto sports    # or just these
```

```
applied crypto to 12043 stored item(s); 87 newly tagged
```

Three properties worth knowing:

- It reuses **the same matching code** as the pipeline stage, so a retroactive
  tag and a live one can never disagree about what a rule means.
- It **unions** rather than replaces, so a topic applied by hand — or by a rule
  since edited — is not silently stripped. Running it twice tags nothing the
  second time.
- Every named topic is evaluated in **one pass** over the items, not one pass
  per topic.
- The pass walks the table by **key**, resuming after the last item id it saw,
  so it visits every item exactly once even though the engine is storing new
  ones and retention is deleting old ones the whole time it runs. Paging by
  offset does not survive that: five rows pruned from behind the cursor silently
  skip the next five items, and the report still says it scanned them.

An unknown topic name is an error rather than a silent no-op, so a typo cannot
look like a rule that matched nothing.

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
