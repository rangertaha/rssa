//! The HTML downloader: scrape a page for articles and links.
//!
//! The `HTML` node of the parser sketch. Two jobs:
//!
//! * **Items** — pull articles out of an index or article page with CSS
//!   selectors, for sites that publish no feed, or a feed that truncates.
//! * **Discovery** — report the feeds and sub-URIs a page links to, which is
//!   what extends the `DOMAIN -> URI -> URI` chain and backs `rssa feed scan`.

use async_trait::async_trait;
use rssa_core::model::RawItem;
use rssa_core::plugin::*;
use rssa_core::Result;
use scraper::{Html, Selector};
use serde::Deserialize;
use url::Url;

pub const NAME: &str = "html";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Downloader,
    version: env!("CARGO_PKG_VERSION"),
    description: "Scrapes articles and discovers feeds and sub-URIs from an HTML page",
};

/// `[downloaders.html]` options, overridable per source so each site can carry
/// its own selectors.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HtmlOptions {
    /// Selector matching one article block on the page.
    pub item_selector: String,
    /// Selector for the title within an article block.
    pub title_selector: String,
    /// Selector for the link within an article block.
    pub link_selector: String,
    /// Selector for the summary or body within an article block.
    pub summary_selector: Option<String>,
    /// Report feeds advertised by `<link rel="alternate">`.
    pub discover_feeds: bool,
    /// Report same-host links as candidate URIs. Off by default: on a large
    /// site this discovers thousands of pages.
    pub discover_links: bool,
    /// Cap on discovered links per fetch.
    pub max_discovered: usize,
    pub max_items: usize,
}

impl Default for HtmlOptions {
    fn default() -> Self {
        Self {
            item_selector: "article".into(),
            title_selector: "h1, h2, h3, .title".into(),
            link_selector: "a[href]".into(),
            summary_selector: Some("p".into()),
            discover_feeds: true,
            discover_links: false,
            max_discovered: 100,
            max_items: 200,
        }
    }
}

pub struct HtmlDownloader {
    options: HtmlOptions,
}

impl HtmlDownloader {
    pub fn new(options: HtmlOptions) -> Self {
        Self { options }
    }

    /// Extract items and discovered URIs from a document. Separated from the
    /// fetch so it can be tested against fixture HTML with no network.
    pub fn scrape(&self, html: &str, requested: &Url) -> (Vec<RawItem>, Vec<Url>) {
        let document = Html::parse_document(html);
        // `<base href>` if the document declares one, which is what every
        // relative URL on the page is relative to. Resolving against the
        // request URL instead sent every scraped link to the wrong path — and
        // those links are then fingerprinted and stored as real articles, and
        // with discovery on, registered as child sources that 404 on every
        // poll.
        //
        // `requested` is kept separately, because two decisions want it rather
        // than the base: whether a discovered link is on this host (a
        // page-chosen base must not be able to point discovery at another
        // machine), and re-resolution — passing the resolved base back into
        // `discover_feed_links`, which resolves again, applied a relative
        // `<base href="blog/">` twice and registered `/blog/blog/feed.xml`.
        let base = &base_of(&document, requested);
        let mut items = Vec::new();

        if let Ok(item_sel) = Selector::parse(&self.options.item_selector) {
            let title_sel = Selector::parse(&self.options.title_selector).ok();
            let link_sel = Selector::parse(&self.options.link_selector).ok();
            let summary_sel = self
                .options
                .summary_selector
                .as_deref()
                .and_then(|s| Selector::parse(s).ok());

            for block in document.select(&item_sel).take(self.options.max_items) {
                let title = title_sel
                    .as_ref()
                    .and_then(|s| block.select(s).next())
                    .map(|e| collapse_whitespace(&e.text().collect::<String>()));

                let url = link_sel
                    .as_ref()
                    .and_then(|s| block.select(s).next())
                    .and_then(|e| e.value().attr("href"))
                    .and_then(|href| base.join(href).ok())
                    .map(|u| u.to_string());

                let summary = summary_sel
                    .as_ref()
                    .and_then(|s| block.select(s).next())
                    .map(|e| collapse_whitespace(&e.text().collect::<String>()))
                    .filter(|s| !s.is_empty());

                // A block with neither a title nor a link is not an article.
                if title.is_none() && url.is_none() {
                    continue;
                }

                items.push(RawItem {
                    url,
                    title,
                    summary,
                    content: Some(collapse_whitespace(&block.text().collect::<String>()))
                        .filter(|s| !s.is_empty()),
                    ..Default::default()
                });
            }
        }

        let mut discovered = Vec::new();
        if self.options.discover_feeds {
            // The already-resolved base, and `discover_feed_links` does not
            // resolve again.
            discovered.extend(super::feed::links_in(&document, base));
        }
        if self.options.discover_links {
            discovered.extend(same_host_links(
                &document,
                base,
                requested,
                self.options.max_discovered,
            ));
        }
        discovered.truncate(self.options.max_discovered);
        discovered.dedup();

        (items, discovered)
    }
}

#[async_trait]
impl Downloader for HtmlDownloader {
    async fn fetch(&self, ctx: &FetchCtx, target: &Target<'_>) -> Result<Fetched> {
        let request = HttpRequest {
            etag: target.uri.etag.clone(),
            last_modified: target.uri.last_modified.clone(),
            accept: Some("text/html,application/xhtml+xml;q=0.9,*/*;q=0.8".into()),
            headers: Default::default(),
            no_store: false,
        };

        let response = ctx.http.get(target.url, request).await?;
        if response.is_not_modified() {
            return Ok(Fetched::not_modified());
        }

        let cache = CacheHints {
            etag: response.etag.clone(),
            last_modified: response.last_modified.clone(),
        };
        let (items, discovered) = self.scrape(&response.text(), &response.final_url);
        let title = page_title(&response.text());

        // An HTML page can carry `<link rel="hub">` in its head, and some
        // publishers put it there rather than in the feed. Costs one parse of a
        // document already in memory.
        let push = crate::websub::discover(&response.text(), &response.links, &response.final_url)
            .map(|e| rssa_core::model::PushEndpoints {
                hub: e.hub.to_string(),
                topic: e.topic.to_string(),
            });

        Ok(Fetched {
            items,
            discovered,
            cache,
            not_modified: false,
            title,
            push,
        })
    }

    fn accepts(&self, _url: &Url, content_type: Option<&str>) -> bool {
        content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("html"))
    }
}

fn page_title(html: &str) -> Option<String> {
    let selector = Selector::parse("title").ok()?;
    let document = Html::parse_document(html);
    let title = document.select(&selector).next()?;
    let text = collapse_whitespace(&title.text().collect::<String>());
    (!text.is_empty()).then_some(text)
}

fn same_host_links(document: &Html, base: &Url, requested: &Url, limit: usize) -> Vec<Url> {
    let Ok(selector) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for element in document.select(&selector) {
        if out.len() >= limit {
            break;
        }
        let Some(href) = element.value().attr("href") else {
            continue;
        };
        let Ok(mut url) = base.join(href) else {
            continue;
        };
        // Against the URL we asked for, not the base the page chose. A
        // `<base href="http://10.0.0.5:8080/">` would otherwise make every
        // relative link on the page pass this check and be registered as a
        // child source polled for ever — the page deciding which host rssa
        // talks to.
        if url.host_str() != requested.host_str() {
            continue;
        }
        url.set_fragment(None);
        if !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

/// The URL relative links on this page resolve against.
///
/// A document's own `<base href>` when it declares one, and the URL it was
/// fetched from otherwise. HTML has had this element since 1993 and CMSs emit
/// it; ignoring it meant `<a href="story-1">` on a page fetched at
/// `/news/index.html` resolved to `/news/story-1` when the page said the base
/// was `/`.
///
/// A relative `<base href>` is itself resolved against the request URL, which
/// is what the HTML standard says.
pub(crate) fn base_of(document: &Html, requested: &Url) -> Url {
    Selector::parse("base[href]")
        .ok()
        .and_then(|sel| document.select(&sel).next())
        .and_then(|e| e.value().attr("href"))
        .and_then(|href| requested.join(href).ok())
        .unwrap_or_else(|| requested.clone())
}

/// Collapse the runs of whitespace that HTML extraction always produces.
pub fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub struct HtmlFactory;

impl DownloaderFactory for HtmlFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Downloader>> {
        Ok(std::sync::Arc::new(HtmlDownloader::new(cfg.get()?)))
    }
}
