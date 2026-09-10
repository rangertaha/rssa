# Extending rssa

![The plugin registry](diagrams/plugins.svg)

This page is for someone adding to rssa rather than using it. It says what the
project holds itself to, and where the seams are.

## The standards this project keeps

**Prefer the well-known solution.** A shared helper, a constructor that enforces
an invariant, a newtype that makes the wrong thing unrepresentable. `DomainKey`
is the pattern: its only constructor takes a `&Url`, so a hand-rolled host
string cannot reach the domain table, and the compiler finds every call site if
the rule changes. That is worth more than a clever bespoke check.

**Documentation ships with the change.** A change that leaves `docs/` describing
the old shape is not finished. Stale documentation is worse than none, because a
reader trusts it — and this project has been bitten by exactly that: config
options were documented and unimplemented (`respect_robots`), and a pipeline
stage was listed among the available ones and did not exist (`extract`).
Diagrams count.

**Say why, where the mistake would be made.** A comment on the trait, the
constructor, or the module header — not only in a design document nobody opens
while writing code. If you extract a shared thing, say on it what went wrong
when it did not exist, so the next person does not write copy N+1 in good faith.

**Favour deletion.** Dead fields, unread config and unspawned tasks produced most
of the real defects found in this codebase. A value nothing reads is a feature
that silently does not exist while reporting success.

**Guard it with a test, not a comment.** When correctness depends on someone
remembering, make forgetting fail the build.

## The guards, and what each is for

Some tests exist purely to stop a class of mistake recurring. If you change one,
check it still fails when you reintroduce the thing it guards. That is not a
formality: **two of them shipped passing while the defect they were written for
was present**, and a later audit found a third had a whole struct missing from
its coverage. A guard that covers most of a boundary reads exactly like one that
covers all of it, so audit a guard the way you audit the code it guards.

| Guard | Stops |
|---|---|
| [`derived_columns_are_real.rs`](../crates/rssa-core/tests/derived_columns_are_real.rs) | The four columns the store derives from an object's properties (`name`, `text`, `url`, `published_at`) missing from the schema, or a column of the retired binding spine left in it. |
| [`schemafull_fields_are_defined.rs`](../crates/rssa-store/tests/schemafull_fields_are_defined.rs) | A row field with no `DEFINE FIELD`, **and** a defined column no repository ever writes. Two shapes of the same silent loss. Applies `REMOVE TABLE`/`REMOVE FIELD` in order, so a dropped table stops being demanded; exempts fields a read *projects* (`->tagged->topic AS topics`), read out of the repository's own SQL so deleting the projection un-exempts the field. |
| [`rule_priority.rs`](../crates/rssa-plugins/tests/rule_priority.rs) | A rule chain that stops short-circuiting, or a validation regex that stops being honoured. |
| [`http_cache.rs`](../crates/rssa-plugins/tests/http_cache.rs) | A cache that stores diligently and never serves a hit. Every assertion counts requests reaching the transport, because the returned bytes are identical either way. |
| [`queries_use_their_indexes.rs`](../crates/rssa-store/tests/queries_use_their_indexes.rs) | A query that stopped using the index it was written for. Asserts on `EXPLAIN`, because an unindexed query returns exactly the right answer and only gets slower as the table grows. |
| [`the_catalog_gate_is_the_only_door.rs`](../crates/rssa-store/tests/the_catalog_gate_is_the_only_door.rs) | A second way to write an object or an edge. `TypedObject`/`ValidEdge` make an invalid one unconstructable; a raw `CREATE object` or `->link->` elsewhere reopens the door and looks like ordinary SQL in review. |
| `cascade_behaviour` in [`repo/mod.rs`](../crates/rssa-store/src/repo/mod.rs) | A cascade written against what SurrealDB does rather than what it is believed to do. Measures that a `RELATION` edge is cascaded when its endpoint is deleted, that a `record<T>` link is not, and that `DELETE <edge> WHERE in IN $array` deletes nothing — the form the domain cascade was first written in. `edges_touching_each` renders the `FOR` form so the inert spelling has no producer. |
| [`plugin_methods_have_callers.rs`](../crates/rssa-core/tests/plugin_methods_have_callers.rs) | A plugin trait method nothing invokes. `Exporter::flush` was declared, documented, implemented and never called, so SIGTERM discarded the buffer. |
| [`the_shipped_config_is_usable.rs`](../crates/rssa-core/tests/the_shipped_config_is_usable.rs) | A `config.default.toml` the daemon refuses to start on, disagrees with `Config::default()`, or whose commented examples name keys that no longer exist. It is written verbatim on first run. |
| [`the_agent_surface_is_documented.rs`](../crates/rssa/tests/the_agent_surface_is_documented.rs) | An MCP tool or HTTP route that exists only in the source — and a documented tool that no longer exists, which an agent will call. |
| [`prometheus_exposition.rs`](../crates/rssa-server/tests/prometheus_exposition.rs) | A malformed `/metrics` body. A scraper rejects the WHOLE scrape over one bad line, so every metric leaves the dashboard while the daemon stays healthy and silent. |

> **The earlier guard set was deleted with the rest of the suite** during the
> entity-graph refactor (`da18720`), because it was written against `Item`,
> `ItemField` and the embedded-rules model that the refactor removed. Every one
> of them has now been rewritten against the new model, and the table above has
> grown four more that the refactor itself made necessary.

**Three ways a guard passes without guarding anything**, all found by
reintroducing the defect rather than by reading the test:

- **It matches its own source.** `plugin_methods_have_callers` walks every `.rs`
  file looking for the calls listed in its own table, so it found itself and
  passed for ever. Exclude the guard's own file.
- **It matches the prose.** Every one of these things is *explained* somewhere,
  usually with the offending statement written out, so a scanner that reads
  comments passes on the documentation of the missing feature. Strip comments
  first.
- **It matches something unrelated.** Searching for `.flush(` finds
  `stdout().flush()` and a NATS client's flush, neither of which is an
  `Exporter`. Pin the receiver, not the method name.

Reintroduce the defect, watch the test fail **with the message you wrote**, then
restore from a file copy — never `git checkout <file>`, which silently takes any
other uncommitted work in that file with it.

Rust cannot catch any of them: a `pub` variant, field or default-bodied trait
method in a library crate counts as used by definition.

## Backlog: an end-to-end harness

**Every defect found in the last two sessions came from running rssa against
real feeds, and none of them came from the suite.** The suite was green through
all of them:

| Found by running it | The suite said |
|---|---|
| `object.extra` overwritten with `{}`, discarding every podcast enclosure | green |
| Imported URI titles and domain tags silently dropped | green |
| The import report lost to a client timeout | green |
| Icelandic articles filed as Welsh | green |
| `extract` handing prose to rules that need markup | green |
| `domain scan` writing records before checking the page | green |
| The download lane's backlog sitting in an unmetered pile of tasks | green |

That is not a criticism of the guards — several of those are shapes no unit test
can see, and two were caught *because* a guard existed. It is a statement about
what is missing: the runs that found them were hand-typed shell sessions,
recorded nowhere, and nobody can repeat them.

`crates/rssa/tests/` holds fixtures and no harness. What it needs:

- **A fixture origin** — a local HTTP server serving the files already in
  `crates/rssa/tests/fixtures/`, with the awkward cases the manual runs kept
  hitting: a 404, a redirect chain, a `robots.txt` that forbids, a page whose
  metadata is only in JSON-LD, a feed with no dates.
- **A daemon lifecycle** — start on a free port, wait for `/healthz`, tear down,
  and fail loudly rather than hanging when it does not come up.
- **The whole chain, asserted on the database**: seed, enable, fetch, and check
  the objects that land — properties, language, provenance, dedupe on a second
  fetch, and the counters.
- **The paths that only exist end to end**: `domain scan` creating nothing when
  the page is refused; a WebSub delivery triggering a fetch; an export
  round-tripping through a second daemon; the shipped seed applying on first
  launch.

It is slow by nature, so it belongs behind `--ignored` or a feature, run in CI
and before a release rather than on every `cargo test`. The point is that the
runs which have been finding everything become repeatable, and stay run.

The first three guard **one class**, which recurred four times before it was
cornered:
*a value computed, or a capability declared, that nothing consumes* — so the
feature reports success while silently not existing. It appeared as an event
with no publisher, a struct field with no reader, and a trait method with no
caller. Each time it was fixed instance by instance, and each time it moved to
the neighbouring shape. If you find a fifth form of it, add a guard rather than
only the fix.

## Adding a plugin

Everything in the engine's lanes is a plugin. You should be able to add one
knowing only [`docs/plugins.md`](plugins.md) and the traits in
[`rssa-core/src/plugin.rs`](../crates/rssa-core/src/plugin.rs) — if you find
yourself reading the engine to work out what is expected, that is a
documentation bug worth reporting.

The short version: implement `Downloader`, `Stage` or `Exporter`; pair it with a
factory so one plugin type can back many sources with different options; register
it with `rssa_plugins::builder(store).downloader(MyFactory)`; enable it by name
in `config.toml`. `rssa-core` is the only crate a plugin needs — no database, no
HTTP server, no terminal.

## Before you open a change

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

**`--workspace` does not reach the desktop crate.** `crates/rssa-desktop` is
excluded from the root workspace on purpose — `--workspace` overrides
`default-members`, so without the exclusion GTK and WebKit would be dragged into
every build of the daemon. It therefore has a gate of its own, and forgetting it
is easy:

```bash
cd crates/rssa-desktop
cargo test
cargo clippy --all-targets -- -D warnings
```

All four commands, in both places, must be clean. CI runs the same, plus a check that every diagram is
well-formed XML and every documentation link resolves.

Add a regression test for every fix, and **prove it bites**: reintroduce the
defect, watch the test fail with the message you wrote, then restore it from a
file copy. A test written after the fix passes trivially, and one that would
have passed against the broken code is a comment with a runner.

## Where things live

See [Architecture](architecture.md) for the crate boundaries and why they are
where they are. The two that carry weight: no SurrealDB type escapes
`rssa-store`, and no plugin depends on the server.
