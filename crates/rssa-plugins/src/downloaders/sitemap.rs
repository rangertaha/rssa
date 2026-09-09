//! `sitemap.xml`: the site telling you its URLs, without being crawled.
//!
//! # Why this is worth more than a spider
//!
//! Discovery is the hard half. Extraction is nearly solved by the shipped
//! defaults — measured across a random sample of the shipped feeds, 82% of
//! article pages carry `<meta name="description">` and 70% carry `og:title` —
//! but knowing *which pages exist* meant either a feed or a crawl.
//!
//! A sitemap is the third answer, and it is the cheapest by a wide margin. One
//! request returns every URL the publisher wants found, with the date each
//! changed. Against a spider that is: no frontier, no depth budget, no link
//! extraction, no politeness arithmetic over thousands of pages, and no
//! guessing at which paths matter — and it is what the publisher asked for
//! rather than what we could reach.
//!
//! **A news sitemap is better still.** The Google News extension carries the
//! title and publication date inline, so an index alone yields items with no
//! second fetch at all.
//!
//! # Two shapes, one format
//!
//! A `<sitemapindex>` lists other sitemaps; a `<urlset>` lists pages. Large
//! sites always use the first, because the format caps a file at 50,000 URLs.
//! An index is reported as **discovered URIs** rather than followed here: one
//! fetch per document, decided by the scheduler under the same politeness as
//! everything else. Following them inline would turn one job into fifty
//! sequential fetches inside a 30-second budget, which is exactly the shape
//! `docs/engine.md` says a downloader must not have.
//!
//! # `lastmod` is the point
//!
//! It is what makes a sitemap a *poll* rather than a bulk import. Fetch it
//! hourly, take the entries newer than the last visit, and it behaves like a
//! feed for a site that has none — which is the 15,428 sites in the shipped
//! seed that arrive with `no-feed`.

use async_trait::async_trait;
use rssa_core::model::RawItem;
use rssa_core::plugin::*;
use rssa_core::Result;
use serde::Deserialize;

pub const NAME: &str = "sitemap";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Downloader,
    version: env!("CARGO_PKG_VERSION"),
    description: "Reads sitemap.xml — the site's own list of its URLs",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SitemapOptions {
    /// Entries older than this are ignored.
    ///
    /// A sitemap is a whole site, and a whole site is not news. Without a
    /// window the first fetch of a large publisher yields fifty thousand URLs
    /// of which forty-nine thousand are from 2014.
    pub max_age_days: u32,
    /// Most entries to take from one document.
    pub max_items: usize,
    /// Report the child documents of a `<sitemapindex>` as URIs to fetch.
    pub follow_index: bool,
    /// Most children to report from one index.
    pub max_discovered: usize,
}

impl Default for SitemapOptions {
    fn default() -> Self {
        Self {
            max_age_days: 7,
            max_items: 1_000,
            follow_index: true,
            max_discovered: 50,
        }
    }
}

/// One `<url>` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub loc: String,
    pub lastmod: Option<chrono::DateTime<chrono::Utc>>,
    /// From the Google News extension, when the publisher emits it.
    pub title: Option<String>,
    pub published: Option<chrono::DateTime<chrono::Utc>>,
}

/// What one sitemap document turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum Document {
    /// A `<urlset>`: pages.
    Urls(Vec<Entry>),
    /// A `<sitemapindex>`: other sitemaps.
    Index(Vec<String>),
}

/// Parse a sitemap, whichever of the two shapes it is.
///
/// Hand-rolled over `quick_xml` rather than a sitemap crate, for the reason the
/// rest of this codebase gives for its parsers: the format is small, the
/// namespaces are a nuisance a dependency would also have to guess at, and the
/// Google News extension is the part that matters and is exactly what a generic
/// reader drops.
pub fn parse(xml: &str) -> Document {
    use quick_xml::events::Event;

    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut urls: Vec<Entry> = Vec::new();
    let mut indexes: Vec<String> = Vec::new();
    let mut in_index = false;
    // The open elements, innermost last. Local names, because publishers use
    // every prefix imaginable for the news namespace and matching on the
    // prefix drops the entries that carry the most.
    //
    // A STACK rather than one name, because nesting is what decides meaning
    // here. The Guardian puts `<image:image><image:loc>` inside every `<url>`,
    // and a parser that takes any `loc` takes the photograph's address as the
    // article's — silently, on every entry, for ever. Found by running this
    // against their real news sitemap; no fixture I wrote had an image in it.
    let mut open: Vec<String> = Vec::new();
    // Accumulated, not assigned. An entity reference SPLITS the character data
    // into separate events, so `?x=1&amp;y=2` arrives as "?x=1", a reference,
    // then "y=2" — and taking the last one turns every URL with a query string
    // into a fragment of itself. A sitemap full of `&amp;` is the normal case,
    // not an edge one.
    let mut text = String::new();
    let mut current = Entry {
        loc: String::new(),
        lastmod: None,
        title: None,
        published: None,
    };

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "sitemapindex" => in_index = true,
                    "url" | "sitemap" => {
                        current = Entry {
                            loc: String::new(),
                            lastmod: None,
                            title: None,
                            published: None,
                        }
                    }
                    _ => {}
                }
                open.push(name);
                text.clear();
            }
            Ok(Event::Text(t)) => {
                text.push_str(&t.decode().unwrap_or_default());
            }
            // The other half of the split above: the reference itself.
            Ok(Event::GeneralRef(r)) => {
                let name = String::from_utf8_lossy(r.as_ref()).to_string();
                if let Some(resolved) = entity(&name) {
                    text.push(resolved);
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name(e.name().as_ref());
                let value = std::mem::take(&mut text).trim().to_string();
                let parent = open
                    .iter()
                    .rev()
                    .nth(1)
                    .map(String::as_str)
                    .unwrap_or_default();

                if !value.is_empty() {
                    match (parent, name.as_str()) {
                        // Only a DIRECT child of the entry. See the stack's
                        // comment: `image:loc` is a photograph.
                        ("url" | "sitemap", "loc") => current.loc = value,
                        ("url" | "sitemap", "lastmod") => current.lastmod = parse_date(&value),
                        // The Google News extension, which is what makes an
                        // index alone enough to build an item. Under `news`,
                        // for the same reason — `image:title` is a caption.
                        ("news", "title") => current.title = Some(value),
                        ("news", "publication_date") => current.published = parse_date(&value),
                        _ => {}
                    }
                }

                if name == "url" && !current.loc.is_empty() {
                    urls.push(current.clone());
                } else if name == "sitemap" && !current.loc.is_empty() {
                    indexes.push(current.loc.clone());
                }
                open.pop();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    // A document with both is malformed; the `<sitemapindex>` root settles it.
    if in_index && !indexes.is_empty() {
        Document::Index(indexes)
    } else {
        Document::Urls(urls)
    }
}

/// The five entities XML defines, plus numeric references.
///
/// Not a general entity table: a sitemap is XML, XML has exactly these five
/// named entities, and anything else in a document claiming to be one is
/// either a DTD nobody should be resolving or a mistake.
fn entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let digits = name.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits.parse().ok()?,
            };
            char::from_u32(code)?
        }
    })
}

/// The element name without its namespace prefix.
fn local_name(raw: &[u8]) -> String {
    let name = String::from_utf8_lossy(raw);
    match name.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => name.to_string(),
    }
}

/// W3C datetime, which is what the specification requires — but a date alone
/// is extremely common and is accepted as midnight UTC.
fn parse_date(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    let date = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    Some(date.and_hms_opt(0, 0, 0)?.and_utc())
}

pub struct SitemapDownloader {
    options: SitemapOptions,
}

#[async_trait]
impl Downloader for SitemapDownloader {
    async fn fetch(&self, ctx: &FetchCtx, target: &Target<'_>) -> Result<Fetched> {
        let response = ctx
            .http
            .get(
                target.url,
                HttpRequest {
                    etag: target.uri.etag.clone(),
                    last_modified: target.uri.last_modified.clone(),
                    accept: Some("application/xml, text/xml".into()),
                    ..Default::default()
                },
            )
            .await?;

        if response.is_not_modified() {
            return Ok(Fetched::not_modified());
        }

        let cache = CacheHints {
            etag: response.etag.clone(),
            last_modified: response.last_modified.clone(),
        };

        match parse(&response.text()) {
            Document::Index(children) => {
                if !self.options.follow_index {
                    return Ok(Fetched {
                        cache,
                        ..Default::default()
                    });
                }
                // Reported, not followed. One fetch per document, scheduled
                // under the same politeness as everything else — see the
                // module header.
                let discovered = children
                    .into_iter()
                    .take(self.options.max_discovered)
                    .filter_map(|loc| response.final_url.join(&loc).ok())
                    .collect();
                Ok(Fetched {
                    discovered,
                    cache,
                    ..Default::default()
                })
            }

            Document::Urls(entries) => {
                let cutoff = (self.options.max_age_days > 0).then(|| {
                    chrono::Utc::now() - chrono::Duration::days(self.options.max_age_days as i64)
                });

                let mut items = Vec::new();
                for entry in entries {
                    if items.len() >= self.options.max_items {
                        break;
                    }
                    let when = entry.published.or(entry.lastmod);
                    if let (Some(cutoff), Some(when)) = (cutoff, when) {
                        if when < cutoff {
                            continue;
                        }
                    }
                    let Ok(url) = response.final_url.join(&entry.loc) else {
                        continue;
                    };
                    items.push(RawItem {
                        url: Some(url.to_string()),
                        guid: None,
                        // Present only with the news extension. Without it this
                        // is a URL and a date, and the `extract` stage is what
                        // turns it into an article — which is the honest split:
                        // a sitemap says a page exists, not what is on it.
                        title: entry.title,
                        summary: None,
                        content: None,
                        author: None,
                        published: entry.published,
                        updated: entry.lastmod,
                        categories: Vec::new(),
                        media: Vec::new(),
                        extra: Default::default(),
                    });
                }
                Ok(Fetched {
                    items,
                    cache,
                    ..Default::default()
                })
            }
        }
    }
}

pub struct SitemapFactory;

impl DownloaderFactory for SitemapFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Downloader>> {
        Ok(std::sync::Arc::new(SitemapDownloader {
            options: cfg.get()?,
        }))
    }
}
