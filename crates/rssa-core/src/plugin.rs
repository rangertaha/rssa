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
//!         for item in &batch.items {
//!             println!("{}", item.title);
//!         }
//!         Ok(ExportReport::exported(batch.items.len()))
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
//!             description: "prints item titles to stdout",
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
use crate::model::{Item, RawItem, Source, SourceId};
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
}

impl PluginKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginKind::Downloader => "downloader",
            PluginKind::Stage => "stage",
            PluginKind::Exporter => "exporter",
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
    /// The name used in config and in `Source::downloaders`. Must be unique per kind.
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

    /// Layer a source's per-source options over the global defaults for this
    /// plugin. Source options win key by key, one level deep.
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
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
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
    /// cleaned, `fingerprint` hashed and every exporter delivered — permanently,
    /// because `dedupe` recognises the corrupted item on the next poll and
    /// never replaces it.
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
            // permanently, because `fingerprint` hashes it and `dedupe` then
            // recognises the corrupted item on every later poll.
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
    pub source: &'a Source,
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

/// A unit of work moving through the pipeline: everything one source produced
/// in one run, after its downloaders have been merged.
#[derive(Debug, Clone)]
pub struct Batch {
    pub run_id: Uuid,
    pub source: SourceId,
    pub items: Vec<Item>,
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
    /// `record_success` then cleared the source's `failure_count` and
    /// `last_error`. A publisher who removed their RSS endpoint while their
    /// HTML page kept working produced a source that looked perfectly healthy
    /// for ever, with half of every fetch failing and nobody told.
    pub partial_error: Option<String>,
}

impl Batch {
    pub fn new(run_id: Uuid, source: SourceId, items: Vec<Item>) -> Self {
        let found = items.len() as u64;
        Self {
            run_id,
            source,
            items,
            stats: BatchStats {
                found,
                ..Default::default()
            },
            partial_error: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Counters accumulated as a batch crosses the pipeline; surfaced in the TUI.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BatchStats {
    /// Items the downloaders produced, before merging.
    pub found: u64,
    /// Items dropped by the merge because two downloaders saw the same story.
    pub merged: u64,
    /// Items dropped because they were already stored.
    pub duplicates: u64,
    /// Items dropped by a filter stage.
    pub filtered: u64,
    /// Items that reached the exporters.
    pub stored: u64,
}

impl BatchStats {
    /// One line accounting for a batch: what the downloaders produced, and
    /// where the items that did not reach the database went.
    ///
    /// This exists because `merged`, `duplicates` and `filtered` were faithfully
    /// maintained by four different stages and read by nothing at all — the
    /// same "computed and never consumed" shape that
    /// `handoff_fields_have_consumers.rs` was written to catch. They are the
    /// answer to the only question anyone asks about a run whose feed had forty
    /// entries and stored three, so the fix was to show them rather than to
    /// delete them.
    ///
    /// Zero counters are left out: a steady-state poll should read
    /// `40 found, 40 duplicate`, not a row of noughts.
    pub fn describe(&self) -> String {
        let mut parts = vec![format!("{} found", self.found)];
        for (n, label) in [
            (self.merged, "merged"),
            (self.duplicates, "duplicate"),
            (self.filtered, "filtered"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {label}"));
            }
        }
        parts.join(", ")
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

/// What an exporter did with a batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportReport {
    /// Items accepted by the destination.
    pub exported: u64,
    /// Items the destination already had. Only the SurrealDB exporter, which
    /// enforces the unique fingerprint index, reports these.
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

#[cfg(test)]
mod text_decoding_tests {
    use super::*;

    fn response(body: Vec<u8>, content_type: Option<&str>) -> HttpResponse {
        HttpResponse {
            status: 200,
            body,
            etag: None,
            last_modified: None,
            content_type: content_type.map(str::to_string),
            final_url: Url::parse("https://example.com/").unwrap(),
        }
    }

    /// A page that says what it is encoded in is read that way.
    ///
    /// `Michèle` in windows-1252 is `Mich\xE8le`, which is not valid UTF-8.
    /// Lossy decoding turned the byte into U+FFFD, and the mojibake was what
    /// the scraper kept, `normalize` cleaned, `fingerprint` hashed and every
    /// exporter delivered — permanently, since `dedupe` recognises the
    /// corrupted item on the next poll.
    #[test]
    fn a_declared_charset_is_honoured() {
        let mut body = b"Mich".to_vec();
        body.push(0xE8);
        body.extend_from_slice(b"le");

        let latin = response(body.clone(), Some("text/html; charset=windows-1252"));
        assert_eq!(latin.text(), "Michèle");

        // And the same bytes with nothing declared still decode as UTF-8,
        // lossily, exactly as before.
        let unknown = response(body, Some("text/html"));
        assert!(unknown.text().contains('\u{FFFD}'));
    }

    /// A charset header is a claim, and a wrong one must not corrupt the page.
    ///
    /// `charset=ISO-8859-1` on a UTF-8 page is one of the commonest server
    /// misconfigurations there is. Believing it turned `Michèle` into
    /// `MichÃ¨le` — the same permanent corruption honouring the charset was
    /// meant to end, in the other direction, and `from_utf8_lossy` got this
    /// case right before the fix.
    #[test]
    fn a_page_that_is_really_utf8_survives_a_wrong_charset() {
        let body = "Michèle".as_bytes().to_vec();
        let mislabelled = response(body.clone(), Some("text/html; charset=ISO-8859-1"));
        assert_eq!(mislabelled.text(), "Michèle");

        // And a genuinely windows-1252 page still decodes by its label, because
        // its bytes are not valid UTF-8.
        let mut latin = b"Mich".to_vec();
        latin.push(0xE8);
        latin.extend_from_slice(b"le");
        assert_eq!(
            response(latin, Some("text/html; charset=windows-1252")).text(),
            "Michèle"
        );
    }

    /// A charset that is not ASCII-compatible is believed, not second-guessed.
    ///
    /// UTF-16 of ASCII text is all bytes below 0x80 — `"ab"` is
    /// `61 00 62 00` — so it is valid UTF-8 and the "valid UTF-8 wins"
    /// heuristic handed it back with a NUL between every character. A
    /// `charset=utf-16` JSON endpoint then failed as "invalid JSON", which is
    /// the failure honouring the charset was added to end.
    #[test]
    fn a_utf16_body_is_decoded_by_its_label() {
        let body: Vec<u8> = "{\"items\":[]}"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert!(
            std::str::from_utf8(&body).is_ok(),
            "the fixture must be valid UTF-8, or it does not exercise the bug"
        );

        let response = response(body, Some("application/json; charset=utf-16"));
        assert_eq!(response.text(), "{\"items\":[]}");
    }

    /// The commonest CJK misconfiguration must not corrupt a UTF-8 page.
    ///
    /// A site migrated to UTF-8 whose server still says `charset=Shift_JIS`.
    /// Shift_JIS is multi-byte but ASCII-compatible, and the first version of
    /// the "believe a non-single-byte label" rule caught it — decoding good
    /// UTF-8 as Shift_JIS into mojibake that `fingerprint` then hashed, so
    /// `dedupe` recognised the corrupted item for ever after.
    #[test]
    fn a_multibyte_label_on_a_utf8_page_does_not_corrupt_it() {
        let text = "日本語のタイトル";
        for label in ["Shift_JIS", "GBK", "Big5", "EUC-JP", "EUC-KR"] {
            let response = response(
                text.as_bytes().to_vec(),
                Some(&format!("text/html; charset={label}")),
            );
            assert_eq!(
                response.text(),
                text,
                "a UTF-8 body labelled {label} must be read as UTF-8"
            );
        }
    }

    /// A label the spec maps to the replacement decoder does not destroy the
    /// body.
    ///
    /// `ISO-2022-KR` and friends decode to exactly one U+FFFD, whatever the
    /// input. Believing that turned a Korean feed into a one-character
    /// document: no items, no error, and the source charged for it.
    #[test]
    fn a_replacement_charset_falls_back_rather_than_erasing_the_document() {
        let body = b"<rss><channel><title>hello</title></channel></rss>".to_vec();
        let response = response(body, Some("application/rss+xml; charset=ISO-2022-KR"));
        assert!(
            response.text().contains("hello"),
            "the document must survive: {:?}",
            response.text()
        );
    }

    /// A UTF-8 BOM does not survive into the text.
    ///
    /// `encoding_rs::decode` strips it, so the valid-UTF-8 fast path had to as
    /// well — `serde_json` refuses a leading U+FEFF, and the fast path was
    /// added after the decoder.
    #[test]
    fn a_byte_order_mark_is_not_part_of_the_body() {
        let mut body = vec![0xEF, 0xBB, 0xBF];
        body.extend_from_slice(b"{}");
        assert_eq!(response(body, Some("application/json")).text(), "{}");
    }

    #[test]
    fn a_quoted_or_odd_charset_parameter_is_still_read() {
        let body = vec![0xE8];
        for header in [
            "text/html;charset=windows-1252",
            "text/html; charset=\"windows-1252\"",
            "text/html; Charset=WINDOWS-1252",
            "text/html; boundary=x; charset=windows-1252",
        ] {
            assert_eq!(
                response(body.clone(), Some(header)).text(),
                "è",
                "failed for {header:?}"
            );
        }

        // Nonsense falls back to UTF-8 rather than failing.
        assert!(response(body, Some("text/html; charset=nonsense"))
            .text()
            .contains('\u{FFFD}'));
    }
}
