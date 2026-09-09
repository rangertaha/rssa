//! The `normalize` stage: make items comparable.
//!
//! Feeds are inconsistent. The same story arrives with tracking parameters on
//! its URL from one downloader and without them from another, with HTML
//! entities in its title, with a summary that is really truncated body text.
//! Everything downstream — fingerprinting, deduplication, merging — depends on
//! this stage having made those forms identical.

use async_trait::async_trait;
use rssa_core::entity::{Catalog, Column, PropertyKind, PropertyValue};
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
fn resolve_relative_urls(object: &mut rssa_core::model::Object, catalog: &Catalog) {
    let kind = object.kind.clone();
    // The base is the property playing the address role — `url` on an article,
    // `homepage` on a person — and the targets are every OTHER URL-valued
    // property the type declares. Both come from the declaration, so a
    // URL-valued property added to any type is covered without anyone
    // remembering this function exists.
    let Some(address) = catalog.role(&kind, Column::Url) else {
        return;
    };
    let Some(base) = object.text(address).and_then(|u| url::Url::parse(u).ok()) else {
        // No usable base. Nothing can be resolved against it, and guessing a
        // scheme and host is how a story ends up crediting the wrong site.
        return;
    };

    let targets: Vec<String> = catalog
        .properties_of(&kind, PropertyKind::Url)
        .into_iter()
        .filter(|name| *name != address)
        .map(str::to_string)
        .collect();

    for name in targets {
        let Some(raw) = object.text(&name) else {
            continue;
        };
        match base.join(raw) {
            Ok(absolute) => object.set_text(&name, absolute.to_string()),
            Err(_) => {
                object.properties.remove(&name);
            }
        }
    }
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

fn truncate_chars(s: &str, max: usize) -> String {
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

    async fn process(&self, ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        let before = batch.objects.len();
        let now = chrono::Utc::now();
        let catalog = &ctx.catalog;

        batch.objects.retain_mut(|object| {
            let kind = object.kind.clone();

            // WHAT to clean comes from the type, not from a list of names.
            //
            // These four calls used to name `title`, `summary`, `author` and
            // `content` literally, which made the stage silently article-only:
            // a `person` declared at runtime had its `bio` left with the
            // markup in it, and nothing said so. Every question here is one the
            // declaration already answers.
            //
            // Prose is `PropertyKind::Text`. `String` is deliberately NOT
            // cleaned wholesale — `guid` is the publisher's own identifier and
            // altering it changes identity, and a language tag is not prose —
            // so the one String property that IS a human sentence is reached by
            // its role instead.
            let summary = catalog.role(&kind, Column::Summary).map(str::to_string);
            for name in catalog
                .properties_of(&kind, PropertyKind::Text)
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
            {
                // The summary is a teaser and has a length budget; the body is
                // the body. Both are prose and both get the same cleaning.
                let truncate = Some(&name) == summary.as_ref();
                let max = self.options.max_summary_chars;
                clean(object, &name, |t| {
                    let text = clean_text(t);
                    Some(if truncate {
                        truncate_chars(&text, max)
                    } else {
                        text
                    })
                });
            }
            if let Some(author) = catalog.role(&kind, Column::Author).map(str::to_string) {
                clean(object, &author, |t| Some(clean_text(t)));
            }

            // The object's own address, whatever the type calls it: `url` on an
            // article, `homepage` on a person. Both bind `Column::Url`.
            let address = catalog.role(&kind, Column::Url).map(str::to_string);
            if let Some(address) = &address {
                match self.canonical_url(object.text(address).unwrap_or_default()) {
                    Some(url) => object.set_text(address, url),
                    None if self.options.require_url => return false,
                    None => {}
                }
            } else if self.options.require_url {
                // A type with no address cannot satisfy `require_url`, and
                // saying so is better than passing everything through.
                return false;
            }

            resolve_relative_urls(object, catalog);

            if self.options.require_title {
                let named = catalog
                    .role(&kind, Column::Title)
                    .and_then(|n| object.text(n))
                    .is_some_and(|t| !t.trim().is_empty());
                if !named {
                    return false;
                }
            }

            // A feed that dates an item in the future is guessing; treat the
            // moment we saw it as the truth instead, or ordering breaks.
            //
            // The property bound to `Column::PublishedAt` — not every
            // `Datetime`. `modified_at` is legitimately later than publication
            // and clamping it would erase the only signal a developing story
            // gives.
            if let Some(published) = catalog.role(&kind, Column::PublishedAt).map(str::to_string) {
                if let Some(at) = object
                    .text(&published)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                {
                    if at.with_timezone(&chrono::Utc) > now + chrono::Duration::hours(24) {
                        object.set_text(&published, now.to_rfc3339());
                    }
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

        batch.stats.filtered += (before - batch.objects.len()) as u64;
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

    /// The catalog these tests resolve against.
    ///
    /// The shipped default, because that is what declares `article` — the
    /// point of the tests is the RESOLUTION, and a hand-built catalog would
    /// only restate the declaration they are checking is honoured.
    fn catalog() -> Catalog {
        rssa_core::entity::default_catalog()
    }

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
        resolve_relative_urls(&mut object, &catalog());
        assert_eq!(object.text("icon"), Some("https://example.com/favicon.ico"));
    }

    #[test]
    fn a_path_relative_icon_resolves_against_the_articles_directory() {
        let mut object = article("https://example.com/news/story", "icons/site.png");
        resolve_relative_urls(&mut object, &catalog());
        assert_eq!(
            object.text("icon"),
            Some("https://example.com/news/icons/site.png")
        );
    }

    #[test]
    fn a_protocol_relative_url_takes_the_articles_scheme() {
        let mut object = article("https://example.com/news/story", "//cdn.example.net/i.png");
        resolve_relative_urls(&mut object, &catalog());
        assert_eq!(object.text("icon"), Some("https://cdn.example.net/i.png"));
    }

    #[test]
    fn an_absolute_url_is_left_exactly_as_it_was() {
        let mut object = article("https://example.com/news/story", "https://cdn.other/i.png");
        resolve_relative_urls(&mut object, &catalog());
        assert_eq!(object.text("icon"), Some("https://cdn.other/i.png"));
    }

    #[test]
    fn every_url_property_is_resolved_not_just_the_first() {
        // `image` and `icon` are both declared `url` on the article type, and
        // both arrive relative from the same kinds of template. A loop that
        // stopped at the first would look correct in any test that set one.
        let mut object = article("https://example.com/news/story", "/favicon.ico");
        object.set_text("image", "/img/lead.jpg");
        resolve_relative_urls(&mut object, &catalog());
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
        resolve_relative_urls(&mut object, &catalog());
        assert_eq!(object.text("icon"), Some("/favicon.ico"));
    }

    #[test]
    fn the_articles_own_url_is_never_rewritten_against_itself() {
        let mut object = article("https://example.com/news/story", "/favicon.ico");
        resolve_relative_urls(&mut object, &catalog());
        assert_eq!(object.text("url"), Some("https://example.com/news/story"));
    }
}
