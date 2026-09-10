# Plugins

![The plugin registry](diagrams/plugins.svg)

Every box in the lanes of the [engine diagram](diagrams/engine.svg) is a plugin. Downloaders,
pipeline stages and exporters are all trait objects registered by name and
selected from `config.toml`. `surrealdb` is an exporter with no special status;
the framework would work identically if you deleted it and wrote your own.

## `enabled` means the plugin does not run

`[downloaders.x] enabled = false` (or `[exporters.x]`) takes the plugin out of
service: a feed cannot be created naming it, discovery will not infer it, and a
URI that already names it is not fetched with it. It used to mean only "drop
this plugin's options" — the disabled plugin still ran, with an empty config —
so `jsonapi`, off in the shipped defaults with its `items_path` and API key
sitting beneath it, ran on `rssa feed create … -d jsonapi` without either, and
the 401 that came back was charged to the publisher on every poll.

Switching one off does not punish the feeds that already use it: the resulting
failure is `Fault::Ours`, so it is reported on the run and left off the URI's
health and backoff. Scanning and discovery are refused outright when the
downloader they pin their sources to is off, rather than creating feeds that
could never be fetched.

A downloader the config does not mention takes the shipped default; one that is
not shipped at all — a plugin you added — is enabled, because a config naming
only `[downloaders.jsonapi]` replaces the whole table and must not thereby
switch off `feed` and `html`.

## The three traits

All three carry `health()`, and all three are asked: `GET /api/v1/plugins`
reports what they answer, and a change is pushed on the event stream. Implement
it if your plugin can be unwell in a way an operator would want to see — a dead
upstream API, a broker that has gone.

```rust
#[async_trait]
pub trait Downloader: Send + Sync {
    async fn fetch(&self, ctx: &FetchCtx, target: &Target<'_>) -> Result<Fetched>;
    async fn health(&self) -> Health { Health::Ok }
    fn accepts(&self, url: &Url, content_type: Option<&str>) -> bool { false }
}

#[async_trait]
pub trait Stage: Send + Sync {
    fn meta(&self) -> &'static PluginMeta;
    async fn process(&self, ctx: &PipeCtx, batch: Batch) -> Result<Batch>;
    async fn health(&self) -> Health { Health::Ok }
}

#[async_trait]
pub trait Exporter: Send + Sync {
    async fn export(&self, batch: &Batch) -> Result<ExportReport>;
    async fn flush(&self) -> Result<()> { Ok(()) }
    async fn health(&self) -> Health { Health::Ok }
}
```

A `Batch` carries `events: Vec<Event>` — everything one run of one URI
produced that the store did not already hold — plus the run's counters. A
stage returning fewer events than it was given *is* filtering; there is no
separate filter concept to learn, but a drop has to say why: call
`batch.record_drops(NAME, reason, before)` with the length before the
removal, and the reason reaches the run's stats and the TUI.

## What a downloader is given, and what it returns

```rust
pub struct FetchCtx {
    pub http: HttpClientRef,   // use THIS, not your own client
    pub run_id: Uuid,
    pub cancel: CancellationToken,
}

pub struct Target<'a> {
    pub uri: &'a Uri,          // carries etag / last_modified to send
    pub url: &'a Url,
}

pub struct Fetched {
    pub items: Vec<RawItem>,
    pub discovered: Vec<Url>,      // becomes child URIs — this is what `feed scan` does
    pub cache: CacheHints,         // ETag / Last-Modified for the next fetch
    pub not_modified: bool,        // set on a 304; the run is recorded as Unchanged
    pub title: Option<String>,     // the feed's own name; adopted if the URI has none
}
```

Use the injected `http` client rather than building your own: it already
enforces `robots.txt` **on every hop of a redirect**, the configured user agent,
timeouts, the body-size cap, and the rule that headers you supply are dropped
when a redirect crosses to another origin. Rolling your own opts out of all of
that silently — and the redirect rules in particular are not the ones an HTTP
library gives you by default. `reqwest` follows redirects internally, which
hides the chain from any policy layer above it, and strips only the
`Authorization` family across origins, so an API key in a header goes wherever
the endpoint points.

Fill in every `Fetched` field you can. Each has a consumer, and leaving one
unset is not neutral — an empty `title` means the feed cannot be found by name
in `rssa feed list -q` or the TUI's filter, and an empty `cache` means every
poll re-downloads the whole body.

## Failing well

Which constructor you use decides how hard a failing URI is retried:

```rust
Err(Error::transient(NAME, e))  // a timeout, a 5xx, a DNS blip — retry soon
Err(Error::plugin(NAME, e))     // a 404, an unparseable document — will not fix itself
```

A permanent failure starts five steps up the backoff curve — roughly half an
hour rather than one minute on the first strike. Marking a transient fault
permanent puts a working feed on a long retry curve; marking a permanent one
transient hammers a publisher who is never going to answer differently.

## Factories

Each trait has a matching factory, because one plugin type backs many sources:
the `html` downloader carries different selectors for every site it scrapes. The
factory receives that URI's options as an opaque `toml::Value` and
deserializes them itself, which is what keeps plugin options out of `rssa-core`.

```rust
pub trait DownloaderFactory: Send + Sync + 'static {
    fn meta(&self) -> &'static PluginMeta;
    fn build(&self, cfg: &PluginConfig) -> Result<Arc<dyn Downloader>>;
}
```

Global options from `[downloaders.html]` are layered under the per-URI ones,
so a site that needs a different selector overrides one key rather than
restating the section.

## Writing one

A complete exporter, start to finish:

```rust
use rssa_core::plugin::*;
use rssa_core::Result;
use std::sync::Arc;

struct Echo;

#[async_trait::async_trait]
impl Exporter for Echo {
    async fn export(&self, batch: &Batch) -> Result<ExportReport> {
        for event in &batch.events {
            println!("{}", event.title);
        }
        Ok(ExportReport::exported(batch.events.len()))
    }
}

pub struct EchoFactory;

static META: PluginMeta = PluginMeta {
    name: "echo",
    kind: PluginKind::Exporter,
    version: env!("CARGO_PKG_VERSION"),
    description: "prints event titles to stdout",
};

impl ExporterFactory for EchoFactory {
    fn meta(&self) -> &'static PluginMeta { &META }
    fn build(&self, _cfg: &PluginConfig) -> Result<Arc<dyn Exporter>> {
        Ok(Arc::new(Echo))
    }
}
```

Register it and it is indistinguishable from a built-in. The builder has one
method per kind:

```rust
let registry = rssa_plugins::builder(store)
    .downloader(MyDownloaderFactory)
    .stage(MyStageFactory)
    .exporter(EchoFactory)
    .build()?;
```

```toml
[exporters.echo]
enabled = true
```

## Why registration is explicit

The registry is built by a `RegistryBuilder`, not by `inventory` or another
link-time collection mechanism. That is a deliberate trade:

- **Deterministic.** What is registered is what the code says is registered, in
  that order.
- **Testable.** An integration test builds a registry holding exactly one stub
  downloader. Link-time collection makes that awkward.
- **Honest about conflicts.** Two plugins claiming one name is an error at
  startup, naming both. A silent override would be near-impossible to debug.

## Options for going further

The traits are already `async` objects over serializable input and output, so
each of these can be added later as *just another factory* — no trait change:

| Mechanism | Trade |
|---|---|
| **Compile-time registry** (what rssa ships) | No unsafe, no ABI risk. Third parties link their own binary. |
| Subprocess, JSON-lines over stdio | Any language, no ABI. Costs a process and a protocol version. |
| `libloading` + a stable C ABI | A real drop-in plugin directory. Costs unsafe and a version handshake. |
| WASM | Best isolation. Heaviest dependency, and awkward for the network I/O downloaders exist to do. |

## Seeing what is installed

```bash
rssa plugin list
```

```
KIND        NAME         VERSION  ENABLED  DESCRIPTION
downloader  feed         0.1.0    yes      Parses RSS 2.0, Atom, RDF and JSON Feed documents
downloader  html         0.1.0    yes      Scrapes articles and discovers feeds and sub-URIs from an HTML page
downloader  jsonapi      0.1.0    no       Reads items from a JSON HTTP endpoint using a configurable field mapping
downloader  sitemap      0.1.0    yes      Reads sitemap.xml — the site's own list of its URLs
stage       normalize    0.1.0    yes      Canonicalizes URLs, cleans text and settles timestamps
stage       language     0.1.0    yes      Detects the language of each item
…
exporter    surrealdb    0.1.0    yes      Stores events in the embedded SurrealDB database
exporter    jsonl        0.1.0    no       Writes one JSON object per event, to a file or stdout
```

Each row carries whether the config enables it and what the running instance
says about its health — for exporters and stages that is the live instance, and
for downloaders, which are built per fetch, one is built and asked. A health
change is also pushed on the [event stream](api.md) as `plugin_health`, so the
TUI shows it without polling.

The TUI has the same list under its Plugins tab, and `GET /api/v1/plugins`
returns it as JSON. A framework you cannot inspect at runtime is a framework you
cannot debug.
