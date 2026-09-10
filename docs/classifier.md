# The classifier: values become objects by learning

```text
  item value          candidates              decision               review
  ─────────           ──────────              ────────               ──────
  byline: "J. Smith"  ──vector──>  nearest objects   ──features──>  map?      valid ──> trained
                                   nearest reviewed  ──model────>   create?   invalid──> trained
                                   rows (labelled)                  propose   (queue)
```

An item carries values that name things: a byline, a publisher, a place, a
desk. Some of them name objects already stored; some name objects that should
exist; some name nothing. Deciding which is *entity resolution*, and rssa does
it the way record-linkage tools do — Splink, Zingg, `dedupe`, OpenRefine's
reconciliation all share this shape — with one rule that governs the whole
design:

**Nothing in the code says which values map to which kinds.** There is no
line anywhere that says a byline is a person. That knowledge comes from
reviews, and the classifier learns it.

## The four stages

1. **Candidates.** Every short-string value of a stored object gets a vector
   (see below). The store's vector index answers "which objects are nearest"
   and "which *reviewed* rows are nearest" in two indexed queries. Retrieval
   never decides anything.
2. **Features.** The nearest object becomes a handful of numbers, none of
   which names a kind: cosine similarity; whether a reviewed row with the same
   normalised input already points at it; whether such a row came from the
   same site or URI; the topic overlap with agreeing rows; the
   similarity-weighted vote of nearby reviewed rows; and whether an extraction
   rule declared the property's values to be of that kind.
3. **A learned decision.** A logistic-regression model per decision turns
   the features into a probability, with a threshold learned alongside it.
   Above it: **map** (link to the object). A second model decides **create**
   (make a new object of the kind and relation the reviewed neighbours, or the
   rule, predict). Neither confident: **propose**, which writes nothing to the
   objects. An untrained model proposes everything.
4. **Review is training.** Each proposal sits in a queue until a person
   (`rssa mapping review`) or an agent (the `review_mapping` MCP tool) says
   what the value means. Reviewed rows are the training set;
   `rssa classifier train` refits the models, scores them held-out by
   cross-validation, and promotes a fit only if it is not worse than the live
   model. A promoted model still decides nothing on its own until
   `min_samples` reviewed rows are behind it.

The mechanics live in three places: the pure part — vectors, features,
models, training — in `rssa_core::vector` and `rssa_core::classify`; the
candidates, the memory and the writes in `rssa_store::repo::Mappings`; the
models' storage, training and reindexing in `rssa_store::repo::Classifiers`.

## What a reviewer says

A review carries `valid`, and when valid, what the value means:

| Review | What happens |
|---|---|
| `valid: true, target: <object>` | Every object that carried the value is linked to the target. The relation is the only one from the item's kind to the target's, or the one named. |
| `valid: true, kind: <type>` | An object of that kind is created with the value as its single identity property, then linked. |
| `valid: false` | The value names nothing, or the classifier's answer was wrong. An edge the classifier made is taken back. |

A review the catalog cannot apply — a target whose kind has no relationship
from the item's kind, an ambiguous one with no relation named — is refused
with the reason and **not stored**. A row that could not be applied would only
teach the classifier to propose it again.

Reviewing is deliberately the same call for a person and for an agent. An AI
agent connected over MCP can `list_mappings`, look at each proposal's
candidates and topics, `review_mapping` it, and `train_classifier` — the loop
the user asked for.

## The memory

One row exists per value per URI. A second sighting of `J. Smith` on the same
feed looks the row up and applies its reviewed answer with no model at all —
which is why the queue never shows the same value from the same feed twice,
and why a reviewed row is replayed from the first article after it.

Across feeds the answer is not replayed; it is a *feature*. A reviewed row
with the same normalised input pointing at the same object sets `exact = 1`,
and a trained model learns how much to trust that. This is where domain, URI
and topics come in: `Donald Trump` under a farming desk and `Donald Trump`
under a politics desk are two values whose agreeing rows have different
topics, and the topic-overlap feature is what separates them.

## Scope: what is and is not a value

Every property the catalog declares as a short string (`string`, not `text`)
is a value, each element of a `many` one separately, except:

- the property bound to the title column, and the properties composing the
  type's identity — a thing's own name does not name another thing;
- a property a declared promotion (`reltype.from_property`) resolves — the
  catalog's author said what it means, deterministically. Remove the
  declaration and the classifier learns it instead;
- anything longer than 120 characters, which is prose in a string property.

All of that is read off the catalog. Prose is skipped because a body names
things too, but that is extraction, not resolution.

The topics a value was seen with are every element of every *list* of short
strings on the object, counted, plus the site's tags. A list of short strings
is what a categorisation looks like whatever it is called.

## Vectors

The built-in embedder is the *hashing trick*: every word and every character
trigram of a text is hashed into one of 256 buckets, with a sign from the
hash, and the vector is normalised. It needs no model, no download and no
network; it is deterministic across machines; and it is good at exactly what
names need — two spellings of one name share most of their trigrams. What it
cannot do is meaning: `car` and `automobile` are unrelated to it.

A model does that. `[classifier.embedder] kind = "http"` points at an
OpenAI-compatible `/v1/embeddings` endpoint — what Ollama and most hosted
providers serve — and asks for 256 dimensions (`dimensions = false` for a
model that rejects the parameter); a model that returns another width is
truncated (Matryoshka-trained models put the meaning in the leading
components) or padded, and renormalised. The token is read from the
environment variable `api_key_env` names and never sits in a file.

Every vector records the **space** it was made in, and the nearest-neighbour
queries filter on it, so a hash vector is never measured against a model's.
After changing the embedder, `rssa classifier reindex` re-embeds every object
and mapping not in the current space. Until then those objects are simply not
candidates.

The model call runs on the crawl's path — every classified value asks for a
vector — so the timeout is short (5 s) and a failure stores the object without
a vector and skips the value rather than holding the batch.

## Rules can declare a target

A site's author can put a `target` on an extraction rule: `{ kind = "person",
relation = "authored_by" }` on the rule that fills `author`. That is a
declaration on data attached to a URI, not code that knows what an item is,
and it is checked when the rules are written. The classifier treats it as a
prior: a candidate of the declared kind scores higher, and a value that
matches nothing has a predicted kind and relation before any review exists.
A reviewer can still say the rule is wrong.

## Training, honestly

`rssa classifier train` fits each model by gradient descent on the reviewed
rows' stored features, picks the threshold with the best training accuracy
(ties to the more cautious value), and reports **k-fold cross-validated**
accuracy — the accuracy on rows the model was fitted to says nothing about
the next value. A model replaces the live one only if that held-out number is
not lower, and it decides nothing on its own until `min_samples` reviewed
rows are behind it. Three reviews can be fitted perfectly and mean nothing.

What training cannot do is invent a kind. If every reviewed row has the same
verdict there is nothing to separate, and the report says so.

## Surfaces

| | |
|---|---|
| CLI | `rssa mapping list / show / review`, `rssa classifier show / train / reindex` |
| API | `GET /api/v1/mappings`, `POST /api/v1/mappings/{id}/review`, `GET /api/v1/classifier`, `POST …/train`, `POST …/reindex` — see [api.md](api.md) |
| MCP | `list_mappings`, `get_mapping`, `review_mapping`, `classifier`, `train_classifier` — see [mcp.md](mcp.md) |
| Config | `[classifier]` and `[classifier.embedder]` — see [config.md](config.md) |
| Tables | `mapping` (the queue and the training set) and `classifier` (the models) — see [data-model.md](data-model.md) |

## Not built yet

- **Whole-item duplicates.** The same story from two feeds with different
  URLs is still two objects; the vector that would find the near-duplicate is
  stored, and a proposal-plus-merge on top of it is the natural next step.
- **Reindex as a job.** `POST /classifier/reindex` answers when it is done,
  which with a model over HTTP and a large archive is minutes. It belongs in
  the job runner.
- **Retraining on a schedule.** Training is a call. A timer that trains when
  the reviewed count has grown is straightforward and not written.
