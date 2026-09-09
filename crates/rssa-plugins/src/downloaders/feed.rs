//! The FEED downloader: RSS 2.0, Atom, RDF and JSON Feed.
//!
//! The `FEED` node of the Downloaders lane, and the `RSS` node of the parser
//! sketch. It is the one downloader almost every source uses.

use async_trait::async_trait;
use rssa_core::model::{Media, MediaKind, RawItem};
use rssa_core::plugin::*;
use rssa_core::{Error, Result};
use serde::Deserialize;
use url::Url;

pub const NAME: &str = "feed";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Downloader,
    version: env!("CARGO_PKG_VERSION"),
    description: "Parses RSS 2.0, Atom, RDF and JSON Feed documents",
};

/// `[downloaders.feed]` options.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedOptions {
    /// Ignore entries published before this many days ago. 0 disables the cut-off.
    pub max_age_days: u32,
    /// Cap on entries taken from one document, so a feed advertising its whole
    /// archive cannot flood a single run.
    pub max_items: usize,
    /// Follow `<link rel="alternate" type="application/rss+xml">` on an HTML
    /// page and report it as a discovered URI.
    pub discover_from_html: bool,
}

impl Default for FeedOptions {
    fn default() -> Self {
        Self {
            max_age_days: 0,
            max_items: 500,
            discover_from_html: true,
        }
    }
}

pub struct FeedDownloader {
    options: FeedOptions,
}

#[async_trait]
impl Downloader for FeedDownloader {
    async fn fetch(&self, ctx: &FetchCtx, target: &Target<'_>) -> Result<Fetched> {
        let request = HttpRequest {
            etag: target.uri.etag.clone(),
            last_modified: target.uri.last_modified.clone(),
            accept: Some(
                "application/rss+xml, application/atom+xml, application/feed+json, \
                 application/xml;q=0.9, */*;q=0.8"
                    .into(),
            ),
            headers: Default::default(),
            no_store: false,
        };

        let response = ctx.http.get(target.url, request).await?;
        // `ctx.run_id` is what ties a downloader's own logging back to the run
        // the engine opened, and it is the reason the field is on `FetchCtx`.
        tracing::debug!(
            run = %ctx.run_id,
            url = %target.url,
            status = response.status,
            "feed fetched"
        );
        if response.is_not_modified() {
            return Ok(Fetched::not_modified());
        }

        let cache = CacheHints {
            etag: response.etag.clone(),
            last_modified: response.last_modified.clone(),
        };

        // The base URI lets feed-rs resolve relative links and generate stable
        // ids for feeds that supply none.
        let parsed = parse(response.body.as_slice(), &response.final_url);

        let feed = match parsed {
            Ok(feed) => feed,
            Err(e) => {
                // A URL that turned out to be an HTML page is a common mistake
                // (`rssa feed create https://example.com`). Rather than just
                // failing, point at the feeds the page advertises.
                if self.options.discover_from_html && looks_like_html(&response) {
                    let discovered = discover_feed_links(&response.text(), &response.final_url);
                    if !discovered.is_empty() {
                        return Ok(Fetched {
                            discovered,
                            cache,
                            ..Default::default()
                        });
                    }
                }
                return Err(Error::plugin(
                    NAME,
                    anyhow::anyhow!("{}: not a parseable feed: {e}", target.url),
                ));
            }
        };

        let cutoff = (self.options.max_age_days > 0)
            .then(|| chrono::Utc::now() - chrono::Duration::days(self.options.max_age_days as i64));

        let mut items = Vec::new();
        for entry in feed.entries {
            if items.len() >= self.options.max_items {
                break;
            }
            let published = entry.published.or(entry.updated);
            if let (Some(cutoff), Some(published)) = (cutoff, published) {
                if published < cutoff {
                    continue;
                }
            }
            items.push(entry_to_raw_item(entry, &response.final_url));
        }

        // Discovery, not subscription: this reports what the feed declares and
        // the websub task decides what to do about it. Reading it here is not an
        // optimisation — the document and the `Link:` headers exist in this
        // function and nowhere else, and re-fetching a feed to look for a hub
        // would double the request volume the feature exists to reduce.
        let push = crate::websub::discover(&response.text(), &response.links, &response.final_url)
            .map(|e| rssa_core::model::PushEndpoints {
                hub: e.hub.to_string(),
                topic: e.topic.to_string(),
            });

        Ok(Fetched {
            items,
            discovered: Vec::new(),
            cache,
            not_modified: false,
            title: feed.title.map(|t| t.content),
            push,
        })
    }

    fn accepts(&self, url: &Url, content_type: Option<&str>) -> bool {
        if let Some(ct) = content_type {
            let ct = ct.to_ascii_lowercase();
            if ct.contains("rss") || ct.contains("atom") || ct.contains("feed+json") {
                return true;
            }
        }
        let path = url.path().to_ascii_lowercase();
        path.ends_with(".xml")
            || path.ends_with(".rss")
            || path.ends_with(".atom")
            || path.contains("/feed")
            || path.contains("/rss")
    }
}

fn looks_like_html(response: &HttpResponse) -> bool {
    response
        .content_type
        .as_deref()
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("html"))
}

/// Pull `<link rel="alternate" type="application/rss+xml" href="...">` out of an
/// HTML page. Also used by `rssa feed scan`.
pub fn discover_feed_links(html: &str, base: &Url) -> Vec<Url> {
    use scraper::Html;

    let document = Html::parse_document(html);
    // The page's own `<base href>` governs its relative links; see
    // `html::base_of`. Without it an advertised feed at `href="feed.xml"` was
    // discovered at the wrong path and failed on every poll.
    let base = crate::downloaders::html::base_of(&document, base);
    links_in(&document, &base)
}

/// The feeds a parsed document advertises, resolved against `base`.
///
/// Split from [`discover_feed_links`] because `html`'s scraper has already
/// resolved the base for its own links and must not have it resolved again: a
/// relative `<base href="blog/">` applied twice discovers
/// `/blog/blog/feed.xml`, which is registered as a child source and 404s on
/// every poll — the harm that honouring `<base>` was meant to remove.
pub(crate) fn links_in(document: &scraper::Html, base: &Url) -> Vec<Url> {
    let Ok(selector) = scraper::Selector::parse("link[rel~=alternate][href]") else {
        return Vec::new();
    };
    // A set for the duplicate check and a cap on the result.
    //
    // This was a `Vec` with a linear `contains`, uncapped. A page can carry as
    // many `<link rel=alternate>` elements as fit under the 16 MiB body limit —
    // hundreds of thousands at about fifty bytes each — and the loop is then
    // quadratic in that. Worse, it is synchronous with no await point, so the
    // fetch timeout wrapping it cannot interrupt it: the tokio worker thread is
    // pinned for minutes, and a handful of such pages starves the runtime and
    // freezes the daemon.
    //
    // The cap is generous. Nothing downstream wants more anyway: `html` keeps
    // 100 and merge registers at most 50 per run.
    const MAX_LINKS: usize = 1_000;

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();

    for element in document.select(&selector) {
        if out.len() >= MAX_LINKS {
            tracing::debug!(%base, "stopping at {MAX_LINKS} advertised feeds");
            break;
        }
        let ty = element
            .value()
            .attr("type")
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_feed = ty.contains("rss") || ty.contains("atom") || ty.contains("feed+json");
        if !is_feed {
            continue;
        }
        if let Some(href) = element.value().attr("href") {
            if let Ok(url) = base.join(href) {
                if is_comment_feed(&url, element.value().attr("title")) {
                    continue;
                }
                if seen.insert(url.clone()) {
                    out.push(url);
                }
            }
        }
    }
    out
}

/// Whether this advertised feed carries comments rather than articles.
///
/// Every WordPress site advertises one beside its article feed, and a great
/// many advertise one **per post**. They are valid feeds, they parse, and they
/// are never news — so without this a scan tracks them, polls them for ever,
/// and fills the object table with readers arguing.
///
/// It matters at scale rather than on one site: the shipped seed carries 15,428
/// sites with no feed, and `rssa domain scan` is meant to be run across them.
///
/// Matched on the URL and the advertised title, both of which publishers spell
/// consistently because the strings come from the platform rather than from an
/// author. A feed that is genuinely about comment as a subject — a column, a
/// section called "Comment" — is a `/comment/` path or a title like "Comment",
/// so the patterns require the words a platform emits: `comments/feed`,
/// `feed=comments-rss2`, "Comments Feed".
fn is_comment_feed(url: &Url, title: Option<&str>) -> bool {
    let path = url.path().to_ascii_lowercase();
    let query = url.query().unwrap_or("").to_ascii_lowercase();

    if path.ends_with("/comments/feed") || path.ends_with("/comments/feed/") {
        return true;
    }
    if query.contains("feed=comments-") {
        return true;
    }
    // `?feed=rss2&p=123` is a post's own feed of comments; the bare
    // `?feed=rss2` on the site root is the article feed and must survive.
    if query.contains("feed=") && (query.contains("&p=") || query.starts_with("p=")) {
        return true;
    }

    title.is_some_and(|t| {
        let t = t.to_ascii_lowercase();
        t.contains("comments feed") || t.contains("comment feed")
    })
}

/// The publisher's own `<guid>`/`<id>`, or `None` when feed-rs made one up.
///
/// `feed_rs` fills `Entry::id` whether or not the entry carried an identifier:
/// with none, `generate_id_from_link_and_title` returns
/// `format!("{:x}{:x}", …)` of a SipHash of the link **and the title**. Passing
/// that on as a guid is worse than passing nothing, because
/// `[stages.fingerprint] prefer_guid` exists precisely for publishers who
/// rewrite URLs and keep guids stable — and this "guid" changes the moment a
/// headline is edited. The item then fingerprints differently, `dedupe` finds
/// no match, and the same article is stored again, on every edit, for ever.
///
/// A synthesized id is 128 bits of hex and nothing else, so that is what is
/// recognised here. The check is deliberately biased: a real guid that happens
/// to be 24+ hex characters (an MD5, say) is treated as absent, which falls
/// back to the URL — the default behaviour, and no worse than `prefer_guid`
/// being off. Trusting a synthesized one duplicates articles silently and
/// without bound, so the two mistakes are not comparable.
fn entry_guid(id: &str) -> Option<String> {
    let synthesized = id.len() >= 24 && id.chars().all(|c| c.is_ascii_hexdigit());
    (!id.is_empty() && !synthesized).then(|| id.to_string())
}

fn entry_to_raw_item(entry: feed_rs::model::Entry, base: &Url) -> RawItem {
    // Prefer the alternate link, then any link, then the entry id if it is a URL.
    let url = entry
        .links
        .iter()
        .find(|l| l.rel.as_deref() == Some("alternate"))
        .or_else(|| entry.links.first())
        .map(|l| l.href.clone())
        .or_else(|| entry.id.starts_with("http").then(|| entry.id.clone()))
        .and_then(|href| base.join(&href).ok().map(|u| u.to_string()));

    let content = entry
        .content
        .as_ref()
        .and_then(|c| c.body.clone())
        .filter(|b| !b.trim().is_empty());

    let mut media: Vec<Media> = entry
        .media
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|c| {
            let url = c.url.as_ref()?.to_string();
            let mime = c.content_type.as_ref().map(|m| m.to_string());
            Some(Media {
                kind: media_kind(mime.as_deref()),
                url,
                mime,
                length: c.size,
            })
        })
        .collect();

    // `media:thumbnail` and `itunes:image`, which feed-rs puts in the same
    // place. Both were parsed and thrown away, which cost every podcast its
    // artwork and every media feed its lead image — the one picture the
    // publisher chose for the item, discarded while the enclosure beside it was
    // kept.
    //
    // `MediaKind::Image` by construction rather than by MIME. A thumbnail
    // carries no content type, so `media_kind(None)` calls it `Other`, and
    // anything looking for the item's picture would skip the one element that
    // is a picture by definition.
    for thumbnail in entry.media.iter().flat_map(|m| m.thumbnails.iter()) {
        let url = thumbnail.image.uri.to_string();
        if url.trim().is_empty() || media.iter().any(|m| m.url == url) {
            continue;
        }
        media.push(Media {
            kind: MediaKind::Image,
            url,
            mime: None,
            length: None,
        });
    }

    RawItem {
        url,
        guid: entry_guid(&entry.id),
        title: entry.title.map(|t| t.content),
        summary: entry.summary.map(|t| t.content),
        content,
        author: entry.authors.first().map(|p| p.name.clone()),
        published: entry.published.or(entry.updated),
        updated: entry.updated,
        categories: entry
            .categories
            .into_iter()
            .map(|c| c.label.unwrap_or(c.term))
            .collect(),
        media,
        extra: Default::default(),
    }
}

fn media_kind(mime: Option<&str>) -> MediaKind {
    match mime.map(|m| m.to_ascii_lowercase()) {
        Some(m) if m.starts_with("image/") => MediaKind::Image,
        Some(m) if m.starts_with("audio/") => MediaKind::Audio,
        Some(m) if m.starts_with("video/") => MediaKind::Video,
        _ => MediaKind::Other,
    }
}

pub struct FeedFactory;

impl DownloaderFactory for FeedFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Downloader>> {
        Ok(std::sync::Arc::new(FeedDownloader {
            options: cfg.get()?,
        }))
    }
}

/// Parse a document as a feed, resolving relative links against `base`.
///
/// The base URI is what lets feed-rs resolve relative `<link>`s and generate
/// stable ids for feeds that supply none, so it is not optional.
///
/// Public so that `rssa seed --verify` can ask **the same question this
/// downloader asks** — "can rssa read this?" — rather than carrying its own
/// parser. A verifier that answered with a different library would bless feeds
/// the daemon then fails on, which is precisely the outcome verification exists
/// to prevent.
pub fn parse(
    body: &[u8],
    base: &Url,
) -> Result<feed_rs::model::Feed, feed_rs::parser::ParseFeedError> {
    feed_rs::parser::Builder::new()
        .base_uri(Some(base.as_str()))
        .build()
        .parse(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("a url")
    }

    /// Parse a feed body and map its first entry, exactly as `fetch` does.
    fn first_item(body: &str) -> RawItem {
        let feed =
            parse(body.as_bytes(), &url("https://example.com/feed.xml")).expect("the feed parses");
        let entry = feed.entries.into_iter().next().expect("one entry");
        entry_to_raw_item(entry, &url("https://example.com/feed.xml"))
    }

    /// The item's picture, as `merge` reads it.
    fn lead_image(item: &RawItem) -> Option<&str> {
        item.media
            .iter()
            .find(|m| m.kind == MediaKind::Image)
            .map(|m| m.url.as_str())
    }

    #[test]
    fn a_media_thumbnail_is_kept() {
        // Parsed by feed-rs all along and dropped on the floor here, so a media
        // feed's lead image — the one picture the publisher chose for the item
        // — was lost while the enclosure beside it was kept.
        let item = first_item(
            r#"<?xml version="1.0"?>
            <rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/">
              <channel><item>
                <title>A story</title>
                <link>https://example.com/a</link>
                <media:thumbnail url="https://cdn.example.com/lead.jpg" />
              </item></channel>
            </rss>"#,
        );
        assert_eq!(lead_image(&item), Some("https://cdn.example.com/lead.jpg"));
    }

    #[test]
    fn an_itunes_image_is_kept_and_is_an_image() {
        // A podcast's artwork. feed-rs files `itunes:image` as a thumbnail, and
        // a thumbnail carries no content type — so deriving the kind from MIME
        // calls the one element that is a picture by definition `Other`.
        let item = first_item(
            r#"<?xml version="1.0"?>
            <rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
              <channel><item>
                <title>Episode 12</title>
                <link>https://example.com/12</link>
                <itunes:image href="https://cdn.example.com/art.png" />
                <enclosure url="https://cdn.example.com/12.mp3" type="audio/mpeg" length="900"/>
              </item></channel>
            </rss>"#,
        );
        assert_eq!(lead_image(&item), Some("https://cdn.example.com/art.png"));
        assert!(
            item.media
                .iter()
                .any(|m| m.kind == MediaKind::Audio && m.url.ends_with(".mp3")),
            "the enclosure must survive alongside the artwork, not be replaced              by it"
        );
    }

    #[test]
    fn an_image_enclosure_is_still_found_when_there_is_no_thumbnail() {
        let item = first_item(
            r#"<?xml version="1.0"?>
            <rss version="2.0"><channel><item>
              <title>A story</title>
              <link>https://example.com/a</link>
              <enclosure url="https://cdn.example.com/photo.jpg" type="image/jpeg" length="1"/>
            </item></channel></rss>"#,
        );
        assert_eq!(lead_image(&item), Some("https://cdn.example.com/photo.jpg"));
    }

    #[test]
    fn a_thumbnail_already_listed_as_content_is_not_doubled() {
        let item = first_item(
            r#"<?xml version="1.0"?>
            <rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/">
              <channel><item>
                <title>A story</title>
                <link>https://example.com/a</link>
                <media:content url="https://cdn.example.com/one.jpg" type="image/jpeg" />
                <media:thumbnail url="https://cdn.example.com/one.jpg" />
              </item></channel>
            </rss>"#,
        );
        assert_eq!(
            item.media.len(),
            1,
            "the same URL under two elements is one picture: {:?}",
            item.media
        );
    }

    #[test]
    fn an_ordinary_feed_with_no_pictures_gains_none() {
        let item = first_item(
            r#"<?xml version="1.0"?>
            <rss version="2.0"><channel><item>
              <title>A story</title><link>https://example.com/a</link>
            </item></channel></rss>"#,
        );
        assert_eq!(lead_image(&item), None);
        assert!(item.media.is_empty());
    }

    #[test]
    fn the_shapes_a_platform_emits_are_comment_feeds() {
        for (u, title) in [
            ("https://example.com/comments/feed/", None),
            ("https://example.com/comments/feed", None),
            ("https://example.com/?feed=comments-rss2", None),
            ("https://example.com/?feed=rss2&p=4471", None),
            (
                "https://example.com/anything",
                Some("Example » Comments Feed"),
            ),
        ] {
            assert!(
                is_comment_feed(&url(u), title),
                "`{u}` / {title:?} is a comments feed"
            );
        }
    }

    #[test]
    fn a_sites_own_feed_survives() {
        // The dangerous direction. `?feed=rss2` on the root is the ARTICLE
        // feed and differs from a post's comments only by `&p=`.
        for (u, title) in [
            ("https://example.com/feed/", Some("Example » Feed")),
            ("https://example.com/?feed=rss2", None),
            ("https://example.com/index.atom", None),
            ("https://example.com/news/rss.xml", None),
        ] {
            assert!(
                !is_comment_feed(&url(u), title),
                "`{u}` / {title:?} is the site's own feed"
            );
        }
    }

    #[test]
    fn a_section_called_comment_is_not_a_comments_feed() {
        // News sites run opinion sections; `/comment/` is one publisher's. A
        // filter matching the WORD rather than what a platform emits would
        // silently drop the feed somebody wanted.
        assert!(!is_comment_feed(
            &url("https://example.com/comment/rss"),
            Some("Comment")
        ));
        assert!(!is_comment_feed(
            &url("https://example.com/commentary/feed"),
            Some("Commentary")
        ));
    }
}
