# Plugins

![The plugin registry](diagrams/plugins.svg)

Every box in the [engine diagram](diagrams/engine.svg) is a plugin. Downloaders,
pipeline stages and exporters are all trait objects registered by name and
selected from `config.toml`. `surrealdb` is an exporter with no special status;
the framework would work identically if you deleted it and wrote your own.

## The three traits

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
}

#[async_trait]
pub trait Exporter: Send + Sync {
    async fn export(&self, batch: &Batch) -> Result<ExportReport>;
    async fn flush(&self) -> Result<()> { Ok(()) }
}
```

A stage returning fewer items than it was given *is* filtering — there is no
separate filter concept to learn.

## Factories

Each trait has a matching factory, because one plugin type backs many sources:
the `html` downloader carries different selectors for every site it scrapes. The
factory receives that source's options as an opaque `toml::Value` and
deserializes them itself, which is what keeps plugin options out of `rssa-core`.

```rust
pub trait DownloaderFactory: Send + Sync + 'static {
    fn meta(&self) -> &'static PluginMeta;
    fn build(&self, cfg: &PluginConfig) -> Result<Arc<dyn Downloader>>;
}
```

Global options from `[downloaders.html]` are layered under the per-source ones,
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
        for item in &batch.items {
            println!("{}", item.title);
        }
        Ok(ExportReport::exported(batch.items.len()))
    }
}

pub struct EchoFactory;

static META: PluginMeta = PluginMeta {
    name: "echo",
    kind: PluginKind::Exporter,
    version: env!("CARGO_PKG_VERSION"),
    description: "prints item titles",
};

impl ExporterFactory for EchoFactory {
    fn meta(&self) -> &'static PluginMeta { &META }
    fn build(&self, _cfg: &PluginConfig) -> Result<Arc<dyn Exporter>> {
        Ok(Arc::new(Echo))
    }
}
```

Register it and it is indistinguishable from a built-in:

```rust
let registry = rssa_plugins::builder(store)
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
downloader  html         0.1.0    yes      Scrapes articles and discovers feeds and sub-URIs
downloader  jsonapi      0.1.0    no       Reads items from a JSON HTTP endpoint
stage       normalize    0.1.0    yes      Canonicalizes URLs, cleans text and settles timestamps
…
exporter    surrealdb    0.1.0    yes      Stores items in the embedded SurrealDB database
```

The TUI has the same list under its Plugins tab, and `GET /api/v1/plugins`
returns it as JSON. A framework you cannot inspect at runtime is a framework you
cannot debug.
