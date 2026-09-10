//! The `normalize` stage: make items comparable.
//!
//! Feeds are inconsistent. The same story arrives with tracking parameters on
//! its URL from one downloader and without them from another, with HTML
//! entities in its title, with a summary that is really truncated body text.
//! Everything downstream — search, merging, the reader — depends on
//! this stage having made those forms identical.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use serde::Deserialize;

pub const NAME: &str = "normalize";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Canonicalizes URLs, cleans text and settles timestamps",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NormalizeOptions {
    /// Truncate summaries to this many characters. 0 disables.
    pub max_summary_chars: usize,
    /// Drop items with no usable title.
    pub require_title: bool,
    /// Drop items with no usable URL.
    pub require_url: bool,
}

impl Default for NormalizeOptions {
    fn default() -> Self {
        Self {
            max_summary_chars: 2000,
            require_title: true,
            require_url: true,
        }
    }
}

pub struct Normalize {
    options: NormalizeOptions,
}

impl Normalize {
    pub fn new(options: NormalizeOptions) -> Self {
        Self { options }
    }

    /// Canonicalize a URL so two spellings of one document agree.
    ///
    /// The work is `normalizers::canonical`, which the `url` normalizer has
    /// already applied to every URL-valued field at extraction — so by the
    /// time an event is here this is a no-op on the URL and a check that it
    /// is one a reader can open. There are no options: the canonical form is
    /// the event's IDENTITY, computed before this stage runs, and an option
    /// here that the key had not honoured was an option that did nothing.
    pub fn canonical_url(&self, raw: &str) -> Option<String> {
        // The same judgement `Uris::create` applies, from the same producer:
        // an item whose URL is not http(s) is not one a reader can open, and
        // three hand-written copies of this check had already drifted.
        let url = rssa_core::model::FetchableUrl::parse(raw).ok()?.into_url();
        Some(
            crate::normalizers::canonical(url, &crate::normalizers::Canonical::default())
                .to_string(),
        )
    }
}

/// Strip tags and collapse whitespace, leaving readable plain text.
///
/// Bare `<` and `>` are prose, not markup, and are kept as written. That
/// matters more than it sounds: feed-rs decodes entities before rssa sees them,
/// so a title of `&lt;3 the new Rust release` arrives here as `<3 the new Rust
/// release`. Treating that `<` as an unclosed tag emptied the title, and
/// `require_title` then dropped the item from the batch — losing the story
/// outright, where leaving a stray `<` in it costs nothing.
///
/// Entities are decoded **after** the tags come out, and deliberately: in an
/// HTML document `&lt;b&gt;` is text meaning the literal characters `<b>`, not
/// markup, and that is exactly how a browser renders it. So a post titled
/// "How to use `&lt;div&gt;`" keeps its `<div>`. Decoding first, or stripping a
/// second time afterwards, would delete the subject of that title — and it is
/// worth saying so here, because "entity-encoded markup survives" reads like a
/// bug until you notice that removing it is a bug too.
pub fn clean_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match tag_end(after) {
            // Markup: drop it, `>` included.
            Tag::Closed(close) => rest = &after[close + 1..],
            // Not markup: keep the `<` and carry on from just after it.
            Tag::Literal => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);

    let decoded = decode_entities(&out);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Offset of the `>` that closes a tag opening just after a `<`, or `None` when
/// what follows is not a tag at all.
///
/// Stopping at a second `<` is what keeps this linear: a `<` inside a tag is not
/// valid markup, so meeting one proves the first `<` was literal text, and the
/// next iteration resumes scanning from there rather than re-reading the run.
/// What the text just after a `<` turns out to be.
enum Tag {
    /// A tag closing at this offset.
    Closed(usize),
    /// Not a tag: a bare `<` in prose, like `<3`.
    Literal,
}

fn tag_end(after: &str) -> Tag {
    let Some(first) = after.chars().next() else {
        return Tag::Literal;
    };
    if !(first.is_ascii_alphabetic() || matches!(first, '/' | '!' | '?')) {
        return Tag::Literal;
    }

    // Scanned to the end rather than within a window, and that stays linear:
    // the scan stops at the next `<`, which is exactly where the next scan
    // begins, so the scans partition the input rather than overlapping. (This
    // is what makes it unlike `decode_entities`, whose scans restarted one byte
    // along and re-covered the same ground — the quadratic case.)
    //
    // A bounded window was tried and was worse: a `data:` URI longer than the
    // window left the remainder of the base64 to be emitted as prose.
    let bytes = after.as_bytes();
    match bytes.iter().position(|&b| b == b'>' || b == b'<') {
        Some(at) if bytes[at] == b'>' => Tag::Closed(at),
        // Another `<` first: this one was prose after all.
        Some(_) => Tag::Literal,
        // No `>` anywhere after it: not a tag, just prose that happens to
        // start with a letter. `a<b and c` keeps its text.
        None => Tag::Literal,
    }
}

/// The furthest a `;` can be from its `&` and still terminate an entity we
/// recognise — `&#x2014;` is the longest at 7. A `;` beyond that is ordinary
/// punctuation, so the search window is bounded rather than the found index.
///
/// The distinction is the whole point. Searching the entire remainder and then
/// discarding a match that turned out to be too far away made this quadratic: a
/// summary of 8 MiB of bare `&` — well inside the 16 MiB body cap, and cleaned
/// before it is truncated — rescanned megabytes per byte and stalled the
/// pipeline task for hours on a single item.
const MAX_ENTITY_SPAN: usize = 11;

/// Decode the handful of entities that actually appear in feed titles.
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        // `;` is ASCII, so a hit in the byte window is always a char boundary.
        let window = MAX_ENTITY_SPAN.min(tail.len());
        let Some(end) = tail.as_bytes()[..window].iter().position(|&b| b == b';') else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let replacement = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" | "#39" => Some("'".to_string()),
            "nbsp" => Some(" ".to_string()),
            "hellip" => Some("…".to_string()),
            "mdash" => Some("—".to_string()),
            "ndash" => Some("–".to_string()),
            other => other.strip_prefix('#').and_then(|n| {
                let code = if let Some(hex) = n.strip_prefix(['x', 'X']) {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    n.parse::<u32>().ok()
                }?;
                char::from_u32(code).map(|c| c.to_string())
            }),
        };
        match replacement {
            Some(r) => {
                out.push_str(&r);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 || s.chars().count() <= max {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max).collect();

    // Prefer to cut at a word boundary — but only if that does not throw away
    // most of what we kept.
    //
    // `rfind` returns a BYTE offset and `max` is a CHARACTER count, and the
    // guard used to compare them directly. On ASCII they agree; on anything
    // else they do not. A Japanese summary at the default 2000-character cap is
    // about 6000 bytes, so an English term sitting at character 400 — byte 1200
    // — satisfied `1200 > 1000` and the summary was cut there: four hundred
    // characters kept out of two thousand, silently, with the guard that exists
    // to prevent exactly that vote in favour. The test for this was ASCII-only,
    // where the bug cannot appear.
    match truncated.rfind(' ') {
        Some(byte) => {
            let chars_kept = truncated[..byte].chars().count();
            if chars_kept > max / 2 {
                format!("{}…", &truncated[..byte])
            } else {
                format!("{truncated}…")
            }
        }
        None => format!("{truncated}…"),
    }
}

#[async_trait]
impl Stage for Normalize {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        let before = batch.events.len();
        let now = chrono::Utc::now();

        batch.events.retain_mut(|event| {
            // The text arrives cleaned — at extraction for a feed's item, and
            // by the rule that wrote it on a fetched page — so this stage
            // does not strip and decode a second time: `clean_text` is
            // deliberately not idempotent, and a headline about `&lt;div&gt;`
            // keeps its `<div>` on the first pass and lost it on the second.
            if self.options.max_summary_chars > 0 {
                if let Some(summary) = &event.summary {
                    let cut = truncate_chars(summary, self.options.max_summary_chars);
                    event.summary = (!cut.trim().is_empty()).then_some(cut);
                }
            }

            match self.canonical_url(&event.url) {
                Some(url) => event.url = url,
                None if self.options.require_url => return false,
                None => {}
            }

            if self.options.require_title && event.title.trim().is_empty() {
                return false;
            }

            // A feed that dates an item in the future is guessing; treat the
            // moment we saw it as the truth instead, or ordering breaks.
            if let Some(published) = event.published {
                if published > now + chrono::Duration::hours(24) {
                    event.published = Some(now);
                }
            }

            // Categories: trimmed, deduplicated, in order.
            if let Some(serde_json::Value::Array(values)) = event.extra.get("categories") {
                let mut cleaned: Vec<String> = values
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect();
                cleaned.sort();
                cleaned.dedup();
                event.extra.insert(
                    "categories".into(),
                    serde_json::Value::Array(
                        cleaned.into_iter().map(serde_json::Value::String).collect(),
                    ),
                );
            }

            true
        });

        // One reason for both refusals: they are the same rule — an event
        // this stage cannot make comparable is not carried further.
        batch.record_drops(
            NAME,
            match (self.options.require_url, self.options.require_title) {
                (true, true) => "no usable url, or no title",
                (true, false) => "no usable url",
                (false, true) => "no title",
                (false, false) => "refused by normalize",
            },
            before,
        );
        Ok(batch)
    }
}

pub struct NormalizeFactory;

impl StageFactory for NormalizeFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Stage>> {
        Ok(std::sync::Arc::new(Normalize::new(cfg.get()?)))
    }
}
