//! The plugin contract.
//!
//! Every lane in the engine is pluggable. A plugin is a *factory* registered
//! under a name, which builds configured instances:
//!
//! ```text
//! Downloaders   DownloaderFactory -> dyn Downloader   fetch a URI, produce RawItems
//! Pipelines     StageFactory      -> dyn Stage        transform/filter a Batch
//! Exporters     ExporterFactory   -> dyn Exporter     send a Batch somewhere
//! ```
//!
//! Factories are separate from instances because one plugin type backs many
//! sources, each with its own options — the `html` downloader has different
//! selectors per site.
//!
//! # Writing a plugin
//!
//! ```no_run
//! use rssa_core::plugin::*;
//! use rssa_core::Result;
//!
//! struct EchoExporter;
//!
//! #[async_trait::async_trait]
//! impl Exporter for EchoExporter {
//!     async fn export(&self, batch: &Batch) -> Result<ExportReport> {
//!         for object in &batch.objects {
//!             println!("{}", object.title());
//!         }
//!         Ok(ExportReport::exported(batch.objects.len()))
//!     }
//! }
//!
//! pub struct EchoFactory;
//!
//! impl ExporterFactory for EchoFactory {
//!     fn meta(&self) -> &'static PluginMeta {
//!         &PluginMeta {
//!             name: "echo",
//!             kind: PluginKind::Exporter,
//!             version: env!("CARGO_PKG_VERSION"),
//!             description: "prints object titles to stdout",
//!         }
//!     }
//!
//!     fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Exporter>> {
//!         Ok(std::sync::Arc::new(EchoExporter))
//!     }
//! }
//! ```
//!
//! Register it with `Registry::builder().exporter(EchoFactory)` and select it
//! from `config.toml` as `[exporters.echo] enabled = true`.

use crate::error::{Error, Result};
use crate::model::{DomainId, Object, PushEndpoints, RawItem, Uri, UriId};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use url::Url;
use uuid::Uuid;

/// Which lane a plugin belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginKind {
    Downloader,
    Stage,
    Exporter,
    Job,
}

impl PluginKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginKind::Downloader => "downloader",
            PluginKind::Stage => "stage",
            PluginKind::Exporter => "exporter",
            PluginKind::Job => "job",
        }
    }
}

/// Identity of a plugin, surfaced by `GET /api/v1/plugins` and the TUI.
///
/// The fields are `&'static str` so a plugin can define its metadata as a
/// `const` with no allocation. That means this type serializes but cannot
/// deserialize; a client wanting to read it back defines its own owned mirror.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PluginMeta {
    /// The name used in config and in `Uri::downloaders`. Must be unique per kind.
    pub name: &'static str,
    pub kind: PluginKind,
    pub version: &'static str,
    pub description: &'static str,
}

/// Whether a plugin instance is presently working.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Health {
    Ok,
    Degraded { reason: String },
    Down { reason: String },
}

/// A plugin's own configuration, still opaque to the framework.
///
/// The plugin deserializes it into whatever type it likes, so plugin options
/// never have to be declared in `rssa-core`.
#[derive(Debug, Clone)]
pub struct PluginConfig {
    value: toml::Value,
}

impl PluginConfig {
    pub fn new(value: toml::Value) -> Self {
        Self { value }
    }

    /// An empty table — used when a source names a plugin but configures nothing.
    pub fn empty() -> Self {
        Self {
            value: toml::Value::Table(Default::default()),
        }
    }

    pub fn raw(&self) -> &toml::Value {
        &self.value
    }

    /// Deserialize into the plugin's own options type.
    ///
    /// Make that type `#[derive(Default, Deserialize)]` with `#[serde(default)]`
    /// so an absent config section still yields working defaults.
    pub fn get<T: DeserializeOwned>(&self) -> Result<T> {
        self.value
            .clone()
            .try_into()
            .map_err(|e| Error::config(format!("invalid plugin config: {e}")))
    }

    /// Layer a URI's per-URI options over the global defaults for this
    /// plugin. Uri options win key by key, one level deep.
    pub fn merged_with(&self, overlay: &toml::Value) -> PluginConfig {
        let mut base = self.value.clone();
        if let (Some(base_tbl), Some(over_tbl)) = (base.as_table_mut(), overlay.as_table()) {
            for (k, v) in over_tbl {
                base_tbl.insert(k.clone(), v.clone());
            }
        }
        PluginConfig::new(base)
    }
}

impl Default for PluginConfig {
    fn default() -> Self {
        PluginConfig::empty()
    }
}

/// The HTTP client plugins receive. An alias rather than a concrete type so a
/// plugin crate never has to depend on `reqwest`, and so tests can substitute a
/// fake without touching the network.
pub type HttpClientRef = Arc<dyn HttpClient>;

/// Shared services handed to every downloader call.
pub struct FetchCtx {
    /// A pooled HTTP client carrying the configured user agent and timeouts.
    /// Plugins should use this rather than building their own.
    pub http: HttpClientRef,
    pub run_id: Uuid,
    /// Cancelled when the engine is shutting down; long fetches should honour it.
    pub cancel: tokio_util::sync::CancellationToken,
}

/// A minimal HTTP surface, so downloaders can be tested against a fake client
/// and so the engine can centralise retries, robots.txt and rate limiting.
#[async_trait]
pub trait HttpClient: Send + Sync {
    async fn get(&self, url: &Url, req: HttpRequest) -> Result<HttpResponse>;
}

/// Conditional-request headers and other per-call options.
#[derive(Debug, Clone, Default)]
pub struct HttpRequest {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub accept: Option<String>,
    /// Extra request headers, applied on top of the three above. This is how a
    /// downloader passes an endpoint's API key: without it a configured key is
    /// accepted, validated and then dropped on the floor, and the user sees a
    /// 401 reported as a plugin error rather than as the missing header it is.
    ///
    /// Values are credentials as often as not, so they are never logged.
    pub headers: std::collections::BTreeMap<String, String>,
    /// Keep this request out of the response cache entirely — neither read from
    /// it nor written to it. RFC 9111 `no-store`, and meant literally.
    ///
    /// The caller this exists for is a job that walks a site once and keeps the
    /// bytes itself. Every page it fetches is fetched exactly once, so a cache
    /// entry for it can never be hit; storing them anyway writes the whole
    /// archive a second time and evicts the entries the engine's polls would
    /// actually have reused. A caller that owns its own copy of the bytes wants
    /// the transport, not the cache.
    pub no_store: bool,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    /// Every `Link:` header, verbatim, one per entry.
    ///
    /// Carried because a `Link:` header **outranks** the same relation declared
    /// in the document: a publisher moving hubs updates the header long before a
    /// cached document catches up, and WebSub discovery reads both. Kept raw
    /// rather than parsed here, so `rssa-core` does not grow a link-header
    /// parser for one consumer.
    pub links: Vec<String>,
    /// The URL actually fetched, after redirects.
    ///
    /// For a **3xx** response this is where the redirect points, already
    /// resolved against the request URL. A client that follows redirects itself
    /// never returns one of these; `ReqwestClient` does, because following them
    /// blindly is what let a request skip the robots.txt check and carry an API
    /// key to a host the operator never named. See `PolicedClient`.
    pub final_url: Url,
}

impl HttpResponse {
    /// Server said nothing changed since our validators.
    pub fn is_not_modified(&self) -> bool {
        self.status == 304
    }

    /// The body as text, decoded with the charset the server declared.
    ///
    /// Not `from_utf8_lossy`. A windows-1252 or Shift-JIS page — still ordinary
    /// on older European and Japanese sites — has bytes that are not valid
    /// UTF-8, and lossy decoding replaces each of them with U+FFFD. `Michèle`
    /// became `Mich?le`, and that is what the scraper kept, `normalize`
    /// cleaned and every exporter delivered — permanently, because the next
    /// poll recognises the corrupted item as already stored and never replaces
    /// it.
    ///
    /// The feed downloader is unaffected (feed-rs does its own XML encoding
    /// detection on the raw bytes) but the HTML scraper and the `extract` stage
    /// both read text, so the decoding belongs here, where they share it,
    /// rather than in whichever of them someone remembers.
    ///
    /// An unknown or absent charset falls back to UTF-8, which is right for the
    /// overwhelming majority and identical to the old behaviour.
    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        // A charset that is not ASCII-compatible is believed outright.
        //
        // UTF-16 of ASCII text is all bytes below 0x80 — `"ab"` is
        // `61 00 62 00` — so it passes the valid-UTF-8 test below and would be
        // handed back with a NUL between every character: a `charset=utf-16`
        // JSON endpoint failing as "invalid JSON", a `charset=utf-16` page
        // matching no selector. The heuristic below is about single-byte
        // legacy labels, where a wrong one is common and harmless to override;
        // for these it would be wrong every time.
        let declared = self
            .content_type
            .as_deref()
            .and_then(charset_of)
            .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()));

        if let Some(encoding) = declared {
            // `is_ascii_compatible` is the predicate this wanted all along:
            // UTF-16LE/BE and ISO-2022-JP, and nothing else. It was written as
            // `!is_single_byte()`, which is a different question — Shift_JIS,
            // GBK, Big5, EUC-JP and EUC-KR are multi-byte AND ASCII-compatible,
            // so the commonest CJK misconfiguration there is (a site migrated
            // to UTF-8 whose server still says `charset=Shift_JIS`) had its
            // perfectly good UTF-8 decoded as Shift_JIS into mojibake —
            // permanently, because the key is computed from it and every
            // later poll then recognises the corrupted item as stored.
            //
            // `REPLACEMENT` is excluded on purpose. The spec maps a handful of
            // labels (`ISO-2022-KR`, `hz-gb-2312`, …) to a decoder that emits
            // ONE U+FFFD for the whole input; believing that would reduce a
            // Korean feed to a single character. Falling through to UTF-8 is
            // the useful answer.
            if !encoding.is_ascii_compatible() && encoding != encoding_rs::REPLACEMENT {
                let (text, _, _) = encoding.decode(&self.body);
                return text;
            }
        }

        // Valid UTF-8 is UTF-8, whatever the header says.
        //
        // A declared charset is a claim, not a fact, and `charset=ISO-8859-1`
        // on a UTF-8 page is one of the most common misconfigurations there is.
        // Trusting it absolutely turned `Michèle` into `MichÃ¨le` — the same
        // permanent corruption, in the other direction, that honouring the
        // charset was meant to end. Bytes that decode as UTF-8 were almost
        // certainly written as UTF-8: a real windows-1252 page with an accented
        // character is not valid UTF-8, and a pure-ASCII one decodes the same
        // either way. This is also the cheap path, which matters because the
        // body can be megabytes.
        if let Ok(text) = std::str::from_utf8(&self.body) {
            // Without the trim, a UTF-8 BOM survives into the text — which
            // `encoding_rs::decode` strips, so taking the fast path would
            // otherwise change behaviour for BOM'd bodies. `serde_json` refuses
            // a leading U+FEFF.
            return std::borrow::Cow::Borrowed(text.strip_prefix('\u{feff}').unwrap_or(text));
        }

        let encoding = declared
            .filter(|e| *e != encoding_rs::REPLACEMENT)
            .unwrap_or(encoding_rs::UTF_8);
        let (text, _, _) = encoding.decode(&self.body);
        text
    }
}

/// The `charset=` parameter of a Content-Type, if it has one.
fn charset_of(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (key, value) = param.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let value = value.trim().trim_matches('"');
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// What a downloader is pointed at.
pub struct Target<'a> {
    pub uri: &'a Uri,
    pub url: &'a Url,
}

/// Cache validators to store on the source for the next run.
#[derive(Debug, Clone, Default)]
pub struct CacheHints {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// A downloader's output.
#[derive(Debug, Default)]
pub struct Fetched {
    pub items: Vec<RawItem>,
    /// URIs found while fetching — sub-feeds, paginated pages, articles linked
    /// from an index. These become child sources, extending the `URI -> URI`
    /// chain, when discovery is enabled.
    pub discovered: Vec<Url>,
    pub cache: CacheHints,
    /// Set when the server answered 304 and there is nothing to process.
    pub not_modified: bool,
    /// A better title for the source, when the feed supplies one.
    pub title: Option<String>,
    /// The WebSub hub this feed declares, if it declares one.
    ///
    /// Reported rather than acted on. A downloader has the document and the
    /// response headers, so it is the only thing that can see this — but the
    /// download lane runs on the path between a schedule firing and an article
    /// being stored, and a subscribe request to a third party's hub does not
    /// belong there. It is written down and the websub task acts on it later.
    pub push: Option<PushEndpoints>,
}

impl Fetched {
    pub fn not_modified() -> Self {
        Self {
            not_modified: true,
            ..Default::default()
        }
    }

    pub fn items(items: Vec<RawItem>) -> Self {
        Self {
            items,
            ..Default::default()
        }
    }
}

/// Fetches a URI and produces items — the `FEED`, `API News` and `Other` nodes
/// in the Downloaders lane.
#[async_trait]
pub trait Downloader: Send + Sync {
    async fn fetch(&self, ctx: &FetchCtx, target: &Target<'_>) -> Result<Fetched>;

    /// Cheap check for `GET /api/v1/plugins` and the TUI's plugin view.
    async fn health(&self) -> Health {
        Health::Ok
    }

    /// Whether this downloader thinks it can handle a URL, used by
    /// `rssa feed create` to pick sensible downloaders when none are given.
    fn accepts(&self, _url: &Url, _content_type: Option<&str>) -> bool {
        false
    }
}

/// Builds configured [`Downloader`] instances.
pub trait DownloaderFactory: Send + Sync + 'static {
    fn meta(&self) -> &'static PluginMeta;
    fn build(&self, cfg: &PluginConfig) -> Result<Arc<dyn Downloader>>;
}

/// A unit of work moving through the pipeline: everything one URI produced
/// in one run, after its downloaders have been merged.
#[derive(Debug, Clone)]
pub struct Batch {
    pub run_id: Uuid,
    /// The URI this run fetched — where every object in the batch was found.
    ///
    /// On the batch and not on each object: an object carries no URI of its
    /// own, because it is not specific to one. The store exporter records the
    /// sighting as a `found` edge from this URI, and a second run on another
    /// URI producing the same object adds a second edge rather than a second
    /// object.
    pub uri: UriId,
    /// The site `uri` is on, for exporters that route by publisher.
    pub domain: DomainId,
    /// What this run produced.
    ///
    /// Objects rather than a fixed item struct: a stage reads and writes the
    /// properties a type declares, so adding one is a write to the catalog
    /// rather than a change to this file and every stage below it.
    pub objects: Vec<Object>,
    pub stats: BatchStats,
    /// What went wrong for *some* of the downloaders on this run, when others
    /// still produced items.
    ///
    /// A run with two downloaders where one fails permanently and the other
    /// works is not a failed run — the items are real and must be stored — but
    /// it is not a clean one either. This used to be dropped on the floor:
    /// merge collected the errors and read them only on the empty-batch path,
    /// so a partial failure reached the exporters as an unqualified success.
    /// The run was recorded `ok` with no error, and the bookkeeper's
    /// `record_success` then cleared the URI's `failure_count` and
    /// `last_error`. A publisher who removed their RSS endpoint while their
    /// HTML page kept working produced a source that looked perfectly healthy
    /// for ever, with half of every fetch failing and nobody told.
    pub partial_error: Option<String>,
    /// The **markup** a stage fetched, by the URL it came from, for later
    /// stages to read.
    ///
    /// Keyed by URL and not by `Object::key`, which is what it used to be.
    /// `key` was then written by ONE stage — `fingerprint` — so keying by it
    /// made this side channel depend on stage order in a way nothing checked:
    /// with `extract` before `fingerprint`, every key was empty, `extract` dropped
    /// the markup without a word, and `fields` fell back to reading the
    /// tag-free prose `extract` had just produced. Every `<meta>`, canonical
    /// link and JSON-LD rule then matched nothing, on every article, for ever —
    /// which is precisely the failure this field was added to prevent, so it
    /// would have failed at its own job.
    ///
    /// A URL is present for every object `extract` will fetch — it skips the
    /// ones without — and it is what the markup actually identifies.
    ///
    /// A side channel within one batch, and deliberately not part of any
    /// object: it is never stored, never exported and never seen by a reader.
    ///
    /// It exists because `extract` fetches an article and keeps only its
    /// readable TEXT — which is what a reader wants and what search indexes,
    /// and which has no tags left in it. Every rule that reads a page needs the
    /// tags: `meta[property="og:title"]`, `link[rel="canonical"]`, the JSON-LD
    /// in a `<script>`. So running `extract` before `fields` looked like it let
    /// rules read the fetched page, and handed them prose instead. Nothing
    /// failed; the rules simply matched nothing, on every article, for ever.
    ///
    /// Not `Object::extra`, which is persisted: an article's HTML is two orders
    /// of magnitude larger than the object it describes, and storing it would
    /// multiply the database by the thing the extractor exists to throw away.
    pub markup: std::collections::BTreeMap<String, String>,
}

impl Batch {
    /// The [`Self::markup`] key for an object: the URL it was fetched from.
    ///
    /// One function, used by the stage that writes and the stage that reads, so
    /// the two cannot disagree about what the key is — which is exactly how the
    /// side channel silently emptied itself before.
    pub fn markup_key(object: &crate::model::Object) -> &str {
        object.text("url").unwrap_or_default()
    }
}

impl Batch {
    pub fn new(run_id: Uuid, uri: UriId, domain: DomainId, objects: Vec<Object>) -> Self {
        let found = objects.len() as u64;
        Self {
            run_id,
            uri,
            domain,
            objects,
            stats: BatchStats {
                found,
                ..Default::default()
            },
            partial_error: None,
            markup: Default::default(),
        }
    }

    /// Record that a stage removed objects, and why.
    ///
    /// Takes the length BEFORE the removal so a caller cannot get the count
    /// and the removal out of step — the shape that let a filter report a
    /// number it had not actually dropped.
    ///
    /// A stage that removed nothing records nothing: "0 dropped" is noise on
    /// every poll of every healthy feed.
    pub fn record_drops(&mut self, stage: &str, reason: impl Into<String>, before: usize) {
        let count = before.saturating_sub(self.objects.len()) as u64;
        if count == 0 {
            return;
        }
        self.stats.filtered += count;
        self.stats.dropped.push(Dropped {
            stage: stage.to_string(),
            reason: reason.into(),
            count,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
}

/// Counters accumulated as a batch crosses the pipeline; surfaced in the TUI.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BatchStats {
    /// Items the downloaders produced.
    pub found: u64,
    /// Items dropped because this URI had already stored them.
    pub duplicates: u64,
    /// Items dropped by a filter stage.
    ///
    /// The COUNT. Why they were dropped is in [`BatchStats::dropped`], because a
    /// count on its own is what made the worst filter bug of this project
    /// invisible: `only = ["en"]` compared against `"en-GB"` and dropped every
    /// article from every BBC feed, and the run reported "40 found, 40
    /// filtered" — which reads as a filter doing its job.
    pub filtered: u64,
    /// Items that reached the exporters.
    pub stored: u64,
    /// Why the filtered ones were dropped. See [`Dropped`].
    ///
    /// On the STATS rather than the batch, and that is the whole reason this
    /// reaches anyone: `stats` is already carried by `RunFinished` and already
    /// rendered by the TUI, so a reason recorded here arrives at the operator
    /// without a single publish site changing. On the batch it would have been
    /// one more field faithfully maintained and read by nothing — the shape
    /// these counters were themselves guilty of until `describe` was written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<Dropped>,
}

impl BatchStats {
    /// One line accounting for a batch: what the downloaders produced, and
    /// where the items that did not reach the database went.
    ///
    /// This exists because `duplicates` and `filtered` were faithfully
    /// maintained by four different stages and read by nothing at all — the
    /// same "computed and never consumed" shape that
    /// the deleted `handoff_fields_have_consumers.rs` was written to catch, and
    /// which no guard currently covers. They are the
    /// answer to the only question anyone asks about a run whose feed had forty
    /// entries and stored three, so the fix was to show them rather than to
    /// delete them.
    ///
    /// Zero counters are left out: a steady-state poll should read
    /// `40 found, 40 duplicate`, not a row of noughts.
    pub fn describe(&self) -> String {
        let mut parts = vec![format!("{} found", self.found)];
        for (n, label) in [(self.duplicates, "duplicate"), (self.filtered, "filtered")] {
            if n > 0 {
                parts.push(format!("{n} {label}"));
            }
        }
        // The reasons, after the counts. "40 found, 40 filtered" reads as a
        // filter working; "40 filtered (language: language not in [\"eng\"])"
        // is a sentence the bug is visible in.
        if !self.dropped.is_empty() {
            let why: Vec<String> = self
                .dropped
                .iter()
                .map(|d| format!("{}: {}", d.stage, d.reason))
                .collect();
            parts.push(format!("({})", why.join("; ")));
        }
        parts.join(", ")
    }
}

impl Dropped {
    /// `language dropped 40: not in ["eng"]` — one line an operator can act on.
    pub fn describe(&self) -> String {
        format!("{} dropped {}: {}", self.stage, self.count, self.reason)
    }
}

/// Context available to a pipeline stage.
pub struct PipeCtx {
    pub http: HttpClientRef,
    /// The **drain budget**, not the engine's shutdown token.
    ///
    /// It stays live for a few seconds *after* shutdown begins, so a stage
    /// chain finishes the batch it is holding rather than returning it
    /// half-processed. A stage doing something long — `extract` fetches an
    /// article per item — should check it and give up; a stage that returns
    /// promptly can ignore it.
    ///
    /// This has the same name and type as [`FetchCtx::cancel`] and means
    /// something different, which is worth knowing before you copy code from a
    /// downloader into a stage: a downloader's token fires the instant shutdown
    /// starts, and this one does not.
    pub cancel: tokio_util::sync::CancellationToken,
}

/// One step of the Pipelines lane. Stages run in the order named by
/// `[pipeline].stages` in the config.
///
/// A stage may enrich items, drop them (returning fewer is how filtering
/// works), or reorder them. It must not panic; return an error instead, and the
/// engine will record it against the run.
#[async_trait]
pub trait Stage: Send + Sync {
    fn meta(&self) -> &'static PluginMeta;

    /// The object types this stage processes. Empty means every type.
    ///
    /// # Why a stage is scoped to a type
    ///
    /// A stage acts on properties — cleans the body, resolves a relative image
    /// URL, detects a language and stores it — and it can only do that if it
    /// knows what the body is called. `article` calls it `content`; a `person`
    /// an agent declares calls it something else.
    ///
    /// Declaring the scope is what makes naming those properties HONEST.
    /// `normalize` says `"content"` because it processes articles, and that is
    /// its stated contract rather than an assumption about every object it
    /// happens to be handed. The alternative — one stage polymorphic over every
    /// type, asking each object what its body is called — was tried and is
    /// worse: it needs a vocabulary of property meanings compiled in
    /// somewhere, which is the same hardcoding with more machinery.
    ///
    /// What this changes in practice is the FAILURE. Before, a stage was handed
    /// a `person`, found no property called `content`, did nothing, and said
    /// nothing — a type could be declared, stored and queried while every stage
    /// silently stepped over it. Now the pipeline knows which objects a stage
    /// will not touch, and can say so.
    ///
    /// Empty is for the stages that genuinely do not care: `dedupe` compares
    /// `key`, which every object has whatever its type.
    fn types(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether this stage handles objects of `kind`.
    fn handles(&self, kind: &str) -> bool {
        self.types().is_empty() || self.types().contains(&kind)
    }

    async fn process(&self, ctx: &PipeCtx, batch: Batch) -> Result<Batch>;

    async fn health(&self) -> Health {
        Health::Ok
    }
}

/// Builds configured [`Stage`] instances.
pub trait StageFactory: Send + Sync + 'static {
    fn meta(&self) -> &'static PluginMeta;
    fn build(&self, cfg: &PluginConfig) -> Result<Arc<dyn Stage>>;
}

/// Why a stage removed objects from a batch, and how many.
///
/// # A drop has to say why
///
/// A stage removing objects is ordinary — `language` filters by an allow-list,
/// `normalize` refuses an item with no URL — and each one used to do it by
/// `retain`, add to `stats.filtered`, and say nothing further. The run then
/// reported "40 found, 40 filtered", which reads as a filter working.
///
/// It is also exactly what the worst filter bug in this project looked like
/// while it was happening: `only = ["en"]` normalised to `["eng"]` and was
/// compared against `"en-GB"`, so every article from every BBC feed was
/// dropped, for as long as nobody thought to check. A reason attached to the
/// count would have said `not in ["eng"]` next to a language of `en-GB`, and
/// the bug is visible in that sentence.
///
/// So a stage that drops says which stage and why, aggregated per batch rather
/// than per object: `language` legitimately drops most of a batch on a site
/// outside the configured languages, and an event per object would drown the
/// one that matters.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Dropped {
    /// The stage that removed them.
    pub stage: String,
    /// Why, in a form an operator can act on. Name the CONFIGURED value, not
    /// just the rule: "not in `[eng]`" tells someone what to change.
    pub reason: String,
    pub count: u64,
}

/// What an exporter did with a batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportReport {
    /// Items accepted by the destination.
    ///
    /// For the store: objects the run's URI had not found before — including
    /// one another URI created, reached by this one for the first time. It
    /// is what the URI's `object_count` is raised by, and retention lowers
    /// that by the objects the URI found, so the two must count the same set.
    pub exported: u64,
    /// Items the destination already had from this URI. Only the SurrealDB
    /// exporter, which records where an object was found, reports these.
    pub duplicates: u64,
    /// Items the destination refused, with the first reason.
    ///
    /// A batch is not all-or-nothing: an exporter that stores most of a batch
    /// and fails on the rest has done something, and saying so is the only way
    /// the run can be both honest about what landed and honest about what did
    /// not. Without this the choice was between throwing the batch away over
    /// one item and reporting a clean success — and the second is how one
    /// duplicate could hide forty-nine write conflicts, leaving the feed
    /// reading as perfectly healthy.
    pub failed: Option<Failures>,
}

/// What an exporter could not deliver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failures {
    pub count: u64,
    /// The first one, for the operator to act on.
    pub first: String,
}

impl ExportReport {
    pub fn exported(n: usize) -> Self {
        Self {
            exported: n as u64,
            duplicates: 0,
            failed: None,
        }
    }
}

/// Sends items somewhere — the `SurrealDB`, `NATS` and `Other` nodes in the
/// Exporters lane. SurrealDB is just the default one; it has no special status.
#[async_trait]
pub trait Exporter: Send + Sync {
    async fn export(&self, batch: &Batch) -> Result<ExportReport>;

    /// Called on graceful shutdown. Buffering exporters must flush here.
    async fn flush(&self) -> Result<()> {
        Ok(())
    }

    async fn health(&self) -> Health {
        Health::Ok
    }
}

/// Builds configured [`Exporter`] instances.
pub trait ExporterFactory: Send + Sync + 'static {
    fn meta(&self) -> &'static PluginMeta;
    fn build(&self, cfg: &PluginConfig) -> Result<Arc<dyn Exporter>>;
}

// ─────────────────────────────────────────────────────────────────────── jobs

/// Work that runs OUTSIDE the crawl, on its own budget.
///
/// # Why this is a separate kind and not a lane
///
/// The engine is built for time-to-first-item: a 30 second job timeout,
/// bounded channels, per-host politeness, and a rule that a pipeline stage may
/// only do work whose worst-case latency can be stated. A job is the opposite
/// of that in every respect — it may take an hour, it may call a model, it may
/// sweep the whole graph — and the boundary that makes both safe is that **the
/// engine never waits on a job**. A lane would share the crawl's lifecycle;
/// this does not.
///
/// So the deferred half of the entity work lives here: named-entity extraction
/// over article text, embedding and `same_as` resolution, folding runs into
/// observations, recomputing incomplete-object counts.
///
/// # Invoked by name, never by command line
///
/// A client asks for a job by NAME. The set of runnable things is the set of
/// registered implementations, fixed at build time — an API that took a command
/// line would be remote code execution with extra steps, however well
/// authenticated. Arguments are a validated map, not a shell string, and a job
/// that needs none should accept none.
#[async_trait]
pub trait Job: Send + Sync {
    /// Do the work.
    ///
    /// `ctx` carries cancellation and the progress channel. A job that runs
    /// longer than a few seconds should report progress and check `cancel`,
    /// because the only other way to stop it is to end the process.
    async fn run(&self, ctx: &JobCtx) -> Result<JobOutcome>;
}

/// What a job is given.
pub struct JobCtx {
    /// Arguments the caller supplied, already validated against the job's
    /// declared parameters. Never interpolated into anything executable.
    pub args: std::collections::BTreeMap<String, String>,
    /// The shared HTTP stack, for a job that fetches.
    ///
    /// The same client every downloader uses, so a job inherits robots.txt,
    /// per-host politeness, the redirect policy, body caps and the response
    /// cache rather than reimplementing any of them. A job may take an hour; it
    /// may not be rude, and the way that guarantee is kept is by there being
    /// one client rather than a promise each job remembers.
    pub http: HttpClientRef,
    /// Fires when the daemon is shutting down or a client cancelled the job.
    ///
    /// Unlike a stage's, this is not a drain budget with seconds left on it —
    /// a job may take an hour, so this is the only thing that stops one.
    pub cancel: tokio_util::sync::CancellationToken,
    /// Where to report progress. See [`JobCtx::progress`].
    pub reporter: ProgressSink,
}

impl JobCtx {
    /// Report how far along the job is.
    ///
    /// `done` of `total`, plus a line saying what it is doing. Cheap and
    /// fire-and-forget: a job that reports every item must not be slowed by a
    /// client that has stopped listening, so a full channel drops the update
    /// rather than blocking. The final outcome is recorded regardless.
    pub fn progress(&self, done: u64, total: u64, note: impl Into<String>) {
        self.reporter.send(Progress {
            done,
            total,
            note: note.into(),
            at: chrono::Utc::now(),
        });
    }
}

/// How far a job has got.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Progress {
    pub done: u64,
    /// Zero when the job cannot say how much there is — which is honest, and
    /// better than a percentage invented from nothing.
    pub total: u64,
    pub note: String,
    pub at: chrono::DateTime<chrono::Utc>,
}

/// Where progress goes. Dropping updates is deliberate — see
/// [`JobCtx::progress`].
#[derive(Clone)]
pub struct ProgressSink(Option<tokio::sync::mpsc::Sender<Progress>>);

impl ProgressSink {
    pub fn new(tx: tokio::sync::mpsc::Sender<Progress>) -> Self {
        Self(Some(tx))
    }

    /// A sink that discards everything, for a job run with nobody watching.
    pub fn none() -> Self {
        Self(None)
    }

    pub fn send(&self, progress: Progress) {
        if let Some(tx) = &self.0 {
            let _ = tx.try_send(progress);
        }
    }
}

/// What a job produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct JobOutcome {
    /// One line for a person reading `rssa job runs`.
    pub summary: String,
    /// Whatever the job wants to report, for a client that understands it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub detail: std::collections::BTreeMap<String, serde_json::Value>,
}

/// One argument a job accepts.
///
/// Declared rather than free-form, so an argument that does not match is
/// refused before the job starts rather than reaching it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobParam {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
    /// A regex the value must match in full. `None` accepts any string, which
    /// should be rare — a job taking an unconstrained string is a job whose
    /// author has not decided what it takes.
    pub pattern: Option<&'static str>,
}

pub trait JobFactory: Send + Sync + 'static {
    fn meta(&self) -> &'static PluginMeta;

    /// What this job accepts. Empty is the common and preferred case.
    fn params(&self) -> &'static [JobParam] {
        &[]
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Job>>;
}
