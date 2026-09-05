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
| [`events_have_publishers.rs`](../crates/rssa-core/tests/events_have_publishers.rs) | An `Event` variant with a handler and no publisher. Parses the variants out of the source, so a new one is covered without anyone extending a list. |
| [`handoff_fields_have_consumers.rs`](../crates/rssa-core/tests/handoff_fields_have_consumers.rs) | A field on a cross-crate hand-off struct that nothing reads. Destructures exhaustively, so adding a field forces you to name its consumer. |
| [`plugin_methods_have_callers.rs`](../crates/rssa-core/tests/plugin_methods_have_callers.rs) | A plugin trait method nothing calls — an instruction to plugin authors that the system ignores. A method whose name collides with something common (`get`) is matched against its receiver, because a bare name search passed for `HttpClient::get` by hitting `HashMap::get`. |
| [`workspace_versions_agree.rs`](../crates/rssa-core/tests/workspace_versions_agree.rs) | The five internal `version` requirements drifting from `workspace.package.version`. Cargo cannot inherit a version there, and a caret requirement hides the drift until the first minor bump breaks `cargo publish` on a release tag. |

Rust cannot catch any of them: a `pub` variant, field or default-bodied trait
method in a library crate counts as used by definition.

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

All three must be clean. CI runs the same, plus a check that every diagram is
well-formed XML and every documentation link resolves.

Add a regression test for every fix, and **prove it bites**: reintroduce the
defect, watch the test fail with the message you wrote, then restore it from a
file copy. A test written after the fix passes trivially, and one that would
have passed against the broken code is a comment with a runner.

## Where things live

See [Architecture](architecture.md) for the crate boundaries and why they are
where they are. The two that carry weight: no SurrealDB type escapes
`rssa-store`, and no plugin depends on the server.
