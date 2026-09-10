//! The `normalize` stage: make items comparable.
//!
//! Feeds are inconsistent. The same story arrives with tracking parameters on
//! its URL from one downloader and without them from another, with HTML
//! entities in its title, with a summary that is really truncated body text.
//! Everything downstream — fingerprinting, deduplication, merging — depends on
//! this stage having made those forms identical.

use async_trait::async_trait;
use rssa_core::entity::PropertyValue;
use rssa_core::model::Object;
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

/// Query parameters that identify a campaign, not a document. Stripping them
/// is what stops the same article being stored once per referrer.
const TRACKING_PREFIXES: &[&str] = &["utm_", "mc_", "pk_", "ga_"];
const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "msclkid", "igshid", "mkt_tok", "ref", "referrer", "source",
    "cmpid", "spm", "yclid", "_hsenc", "_hsmi", "vero_id", "wt_zmc",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NormalizeOptions {
    pub strip_tracking_params: bool,
    /// Drop a trailing slash, so `/post/` and `/post` are one document.
    pub strip_trailing_slash: bool,
    /// Lowercase the host. Hosts are case-insensitive; paths are not.
    pub lowercase_host: bool,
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
            strip_tracking_params: true,
            strip_trailing_slash: true,
            lowercase_host: true,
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
    pub fn canonical_url(&self, raw: &str) -> Option<String> {
        // The same judgement `Uris::create` applies, from the same producer:
        // an item whose URL is not http(s) is not one a reader can open, and
        // three hand-written copies of this check had already drifted.
        let mut url = rssa_core::model::FetchableUrl::parse(raw).ok()?.into_url();

        if self.options.lowercase_host {
            if let Some(host) = url.host_str() {
                let lower = host.to_ascii_lowercase();
                if lower != host {
                    url.set_host(Some(&lower)).ok()?;
                }
            }
        }

        if self.options.strip_tracking_params {
            let kept: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(k, _)| !is_tracking_param(k))
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();

            if kept.is_empty() {
                url.set_query(None);
            } else {
                let mut serializer = form_urlencoded::Serializer::new(String::new());
                for (k, v) in &kept {
                    serializer.append_pair(k, v);
                }
                url.set_query(Some(&serializer.finish()));
            }
        }

        // A fragment addresses a place within a document, not a document.
        url.set_fragment(None);

        if self.options.strip_trailing_slash {
            let path = url.path().to_string();
            if path.len() > 1 && path.ends_with('/') {
                url.set_path(path.trim_end_matches('/'));
            }
        }

        Some(url.to_string())
    }
}

/// Make every URL-valued property absolute, against the object's own URL.
///
/// An extraction rule stores what the attribute said, and what the attribute
/// says is very often a path: `href="/favicon.ico"`, `content="/img/lead.jpg"`.
/// That is correct HTML — a browser resolves it against the document — and it
/// is useless once it has been lifted out of the document and stored, because
/// nothing that reads it later knows which document it came from.
///
/// The failure is quiet in the worst way. The property is set, it looks like a
/// URL, and it 404s for whoever finally fetches it — which is a client, long
/// after the crawl that could have said where it came from has finished.
///
/// Only touches properties the article type declares as `url`, and leaves an
/// already-absolute one alone. A property that will not resolve is REMOVED
/// rather than left as a path, on the same reasoning as the date NPR's
/// text-only mirror publishes: an absent value is visibly absent, and a value
/// that looks right and is not costs somebody an afternoon.
fn resolve_relative_urls(object: &mut rssa_core::model::Object) {
    let Some(base) = object.text("url").and_then(|u| url::Url::parse(u).ok()) else {
        // No usable base. Nothing can be resolved against it, and guessing a
        // scheme and host is how a story ends up crediting the wrong site.
        return;
    };

    for name in url_properties(&object.kind) {
        let Some(raw) = object.text(name) else {
            continue;
        };
        match base.join(raw) {
            Ok(absolute) => object.set_text(name, absolute.to_string()),
            Err(_) => {
                object.properties.remove(name);
            }
        }
    }
}

/// Which properties of `kind` hold a URL.
///
/// Asked of the catalog rather than listed by hand, so a URL-valued property
/// added later is covered without anyone remembering this function exists.
/// `url` itself is excluded: it is the base, and it has already been through
/// `canonical_url`.
///
/// Computed once. It is derived from the default catalog, which is a constant,
/// and this runs per object per batch — rebuilding four types' worth of
/// property definitions to discover two names is the kind of thing that does
/// not show up in a test and does show up in a crawl.
fn url_properties(kind: &str) -> &'static [String] {
    use std::collections::HashMap;
    use std::sync::{OnceLock, RwLock};
    static BY_KIND: OnceLock<RwLock<HashMap<String, &'static [String]>>> = OnceLock::new();

    let cache = BY_KIND.get_or_init(Default::default);
    if let Some(found) = cache.read().ok().and_then(|c| c.get(kind).copied()) {
        return found;
    }

    let names: Vec<String> = rssa_core::entity::default_catalog()
        .types()
        .iter()
        .filter(|t| t.name == kind)
        .flat_map(|t| t.properties.iter())
        .filter(|p| p.kind == rssa_core::entity::PropertyKind::Url && p.name != "url")
        .map(|p| p.name.clone())
        .collect();
    let leaked: &'static [String] = Box::leak(names.into_boxed_slice());

    // Leaked, and bounded by the number of entity types in the catalog — a
    // handful, fixed at compile time. An unknown kind caches an empty slice
    // once rather than recomputing nothing on every object.
    if let Ok(mut cache) = cache.write() {
        cache.insert(kind.to_string(), leaked);
    }
    leaked
}

fn is_tracking_param(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    TRACKING_PREFIXES.iter().any(|p| key.starts_with(p)) || TRACKING_PARAMS.contains(&key.as_str())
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

    /// Articles. It canonicalises `url`, clamps `published_at` and cleans
    /// `title`/`summary`/`author`/`content` — every one of those a property
    /// name only `article` is known to use.
    fn types(&self) -> &'static [&'static str] {
        &["article"]
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        let before = batch.objects.len();
        let now = chrono::Utc::now();

        batch.objects.retain_mut(|object| {
            // Cleaning a property in place: read it, clean it, write it back
            // or drop it. `clean` keeps that shape in one helper so a property
            // cannot be cleaned into an empty string and left there.
            clean(object, "title", |t| Some(clean_text(t)));
            clean(object, "summary", |t| {
                Some(truncate_chars(
                    &clean_text(t),
                    self.options.max_summary_chars,
                ))
            });
            clean(object, "author", |t| Some(clean_text(t)));
            // Content is cleaned like everything else, and that is a fix rather
            // than a tidy-up. A feed's `<content:encoded>` is raw HTML, while
            // the `extract` stage's output is plain text — so the same field
            // was markup or prose depending on where it came from, and two
            // stages downstream guessed wrong about which:
            //
            // - `extract`'s `needs_body` measured `chars().count()` to decide
            //   whether a body was truncated. A WordPress teaser is ~120
            //   characters of prose inside ~700 of share buttons and tracking
            //   pixels, so it measured over the threshold and the article was
            //   never fetched — the stage skipped exactly the feeds it exists
            //   to repair.
            // - `language` handed the same markup to `whatlang`, whose trigram
            //   profile then saw `div`, `class`, `href`, `span`. With
            //   `only = ["de"]` set, a German article could be detected as
            //   English and dropped from the batch outright.
            //
            // The TUI's reader also rendered the tags verbatim. Fingerprints do
            // not include content, so this changes no item's identity.
            clean(object, "content", |t| Some(clean_text(t)));

            match self.canonical_url(object.text("url").unwrap_or_default()) {
                Some(url) => object.set_text("url", url),
                None if self.options.require_url => return false,
                None => {}
            }

            resolve_relative_urls(object);

            if self.options.require_title && object.title().is_empty() {
                return false;
            }

            // A feed that dates an item in the future is guessing; treat the
            // moment we saw it as the truth instead, or ordering breaks.
            if let Some(published) = object
                .text("published_at")
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            {
                if published.with_timezone(&chrono::Utc) > now + chrono::Duration::hours(24) {
                    object.set_text("published_at", now.to_rfc3339());
                }
            }

            if let Some(PropertyValue::List(values)) = object.properties.get("categories") {
                let mut cleaned: Vec<String> = values
                    .iter()
                    .filter_map(|v| match v {
                        PropertyValue::Text(t) => Some(clean_text(t)),
                        _ => None,
                    })
                    .filter(|c| !c.trim().is_empty())
                    .collect();
                cleaned.sort();
                cleaned.dedup();
                object.properties.insert(
                    "categories".to_string(),
                    PropertyValue::List(cleaned.into_iter().map(PropertyValue::Text).collect()),
                );
            }

            true
        });

        // One reason for both refusals: they are the same rule — an object
        // this stage cannot make comparable is not carried further — and
        // naming which of the two fired per object would mean two passes.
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

/// Rewrite a text property, dropping it when the result is empty.
///
/// One helper rather than the same five lines per property, and it holds the
/// rule that matters: a property cleaned down to nothing is REMOVED, not stored
/// as an empty string. An empty title that exists is a title, and `require_title`
/// would have kept the item.
fn clean(object: &mut Object, name: &str, f: impl Fn(&str) -> Option<String>) {
    let Some(current) = object.text(name).map(str::to_string) else {
        return;
    };
    match f(&current).filter(|s| !s.trim().is_empty()) {
        Some(cleaned) => object.set_text(name, cleaned),
        None => {
            object.properties.remove(name);
        }
    }
}

#[cfg(test)]
mod relative_urls {
    use super::*;
    use rssa_core::model::Object;

    fn article(url: &str, icon: &str) -> Object {
        let mut object = Object::empty("article");
        object.set_text("url", url);
        object.set_text("icon", icon);
        object
    }

    #[test]
    fn a_root_relative_icon_becomes_absolute() {
        // The common spelling, and the one that made this necessary:
        // `<link rel="icon" href="/favicon.ico">`. Stored as written it names
        // no file anybody can fetch.
        let mut object = article("https://example.com/news/story", "/favicon.ico");
        resolve_relative_urls(&mut object);
        assert_eq!(object.text("icon"), Some("https://example.com/favicon.ico"));
    }

    #[test]
    fn a_path_relative_icon_resolves_against_the_articles_directory() {
        let mut object = article("https://example.com/news/story", "icons/site.png");
        resolve_relative_urls(&mut object);
        assert_eq!(
            object.text("icon"),
            Some("https://example.com/news/icons/site.png")
        );
    }

    #[test]
    fn a_protocol_relative_url_takes_the_articles_scheme() {
        let mut object = article("https://example.com/news/story", "//cdn.example.net/i.png");
        resolve_relative_urls(&mut object);
        assert_eq!(object.text("icon"), Some("https://cdn.example.net/i.png"));
    }

    #[test]
    fn an_absolute_url_is_left_exactly_as_it_was() {
        let mut object = article("https://example.com/news/story", "https://cdn.other/i.png");
        resolve_relative_urls(&mut object);
        assert_eq!(object.text("icon"), Some("https://cdn.other/i.png"));
    }

    #[test]
    fn every_url_property_is_resolved_not_just_the_first() {
        // `image` and `icon` are both declared `url` on the article type, and
        // both arrive relative from the same kinds of template. A loop that
        // stopped at the first would look correct in any test that set one.
        let mut object = article("https://example.com/news/story", "/favicon.ico");
        object.set_text("image", "/img/lead.jpg");
        resolve_relative_urls(&mut object);
        assert_eq!(object.text("icon"), Some("https://example.com/favicon.ico"));
        assert_eq!(
            object.text("image"),
            Some("https://example.com/img/lead.jpg")
        );
    }

    #[test]
    fn nothing_happens_without_a_usable_base() {
        // Guessing a scheme and host for a relative path is how a story ends up
        // crediting the wrong site.
        let mut object = Object::empty("article");
        object.set_text("icon", "/favicon.ico");
        resolve_relative_urls(&mut object);
        assert_eq!(object.text("icon"), Some("/favicon.ico"));
    }

    #[test]
    fn the_articles_own_url_is_never_rewritten_against_itself() {
        let mut object = article("https://example.com/news/story", "/favicon.ico");
        resolve_relative_urls(&mut object);
        assert_eq!(object.text("url"), Some("https://example.com/news/story"));
    }
}
