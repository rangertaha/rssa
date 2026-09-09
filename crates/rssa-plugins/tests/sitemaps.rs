//! Reading `sitemap.xml` — the site's own list of its URLs.
//!
//! Discovery is the hard half of crawling a site with no feed, and a sitemap is
//! by far the cheapest answer to it: one request for every URL the publisher
//! wants found, with the date each changed. What these pin is the handful of
//! things that make it work on real documents rather than on the specification.

use rssa_plugins::downloaders::sitemap::{parse, Document};

#[test]
fn a_urlset_yields_its_pages() {
    let doc = parse(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
          <url>
            <loc>https://example.com/news/one</loc>
            <lastmod>2026-09-08T09:00:00+00:00</lastmod>
          </url>
          <url>
            <loc>https://example.com/news/two</loc>
            <lastmod>2026-09-07</lastmod>
          </url>
        </urlset>"#,
    );
    let Document::Urls(urls) = doc else {
        panic!("a urlset is pages, not an index")
    };
    assert_eq!(urls.len(), 2);
    assert_eq!(urls[0].loc, "https://example.com/news/one");
    assert!(urls[0].lastmod.is_some());
    // A bare date is extremely common and is not what the specification asks
    // for. Rejecting it would drop most of the web's sitemaps.
    assert!(urls[1].lastmod.is_some(), "a date-only lastmod must parse");
}

#[test]
fn an_index_is_recognised_as_an_index() {
    // Large sites always use one — the format caps a file at 50,000 URLs — so
    // reading an index as a page list is reading nothing at all.
    let doc = parse(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
          <sitemap><loc>https://example.com/sitemap-news.xml</loc></sitemap>
          <sitemap><loc>https://example.com/sitemap-2026.xml</loc></sitemap>
        </sitemapindex>"#,
    );
    let Document::Index(children) = doc else {
        panic!("a sitemapindex is other sitemaps")
    };
    assert_eq!(children.len(), 2);
    assert_eq!(children[0], "https://example.com/sitemap-news.xml");
}

#[test]
fn the_news_extension_gives_a_title_and_a_date() {
    // THE reason a sitemap can beat a crawl outright: with this extension an
    // index alone yields items, with no second fetch per page.
    let doc = parse(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
                xmlns:news="http://www.google.com/schemas/sitemap-news/0.9">
          <url>
            <loc>https://example.com/news/one</loc>
            <news:news>
              <news:publication>
                <news:name>The Example</news:name>
                <news:language>en</news:language>
              </news:publication>
              <news:publication_date>2026-09-08T09:00:00Z</news:publication_date>
              <news:title>A story someone wrote</news:title>
            </news:news>
          </url>
        </urlset>"#,
    );
    let Document::Urls(urls) = doc else {
        panic!("pages")
    };
    assert_eq!(urls[0].title.as_deref(), Some("A story someone wrote"));
    assert!(urls[0].published.is_some());
}

#[test]
fn any_namespace_prefix_is_read() {
    // Publishers use every prefix imaginable. Matching on `news:` rather than
    // on the local name drops exactly the entries that carry the most.
    let doc = parse(
        r#"<urlset xmlns:n="http://www.google.com/schemas/sitemap-news/0.9">
          <url>
            <loc>https://example.com/a</loc>
            <n:news><n:title>Prefixed differently</n:title></n:news>
          </url>
        </urlset>"#,
    );
    let Document::Urls(urls) = doc else {
        panic!("pages")
    };
    assert_eq!(urls[0].title.as_deref(), Some("Prefixed differently"));
}

#[test]
fn a_urlset_with_no_namespace_at_all_still_reads() {
    let doc = parse("<urlset><url><loc>https://example.com/a</loc></url></urlset>");
    let Document::Urls(urls) = doc else {
        panic!("pages")
    };
    assert_eq!(urls.len(), 1);
}

#[test]
fn an_entry_with_no_loc_is_dropped_rather_than_kept_empty() {
    // An empty `loc` would become a URL joined against the sitemap's own
    // address — that is, the sitemap itself, fetched once per malformed entry.
    let doc = parse(
        r#"<urlset>
          <url><lastmod>2026-09-08</lastmod></url>
          <url><loc>https://example.com/a</loc></url>
        </urlset>"#,
    );
    let Document::Urls(urls) = doc else {
        panic!("pages")
    };
    assert_eq!(urls.len(), 1);
    assert_eq!(urls[0].loc, "https://example.com/a");
}

#[test]
fn garbage_is_empty_rather_than_an_error() {
    // A 404 page served as XML, a truncated download, an HTML error page. None
    // of those is worth failing a run over: the source produced no URLs, which
    // is what "empty" means.
    for junk in [
        "",
        "not xml at all",
        "<html><body>404</body></html>",
        "<urlset><url><loc>https://example.com/a</loc>",
    ] {
        match parse(junk) {
            Document::Urls(urls) => assert!(urls.len() <= 1, "{junk}"),
            Document::Index(children) => assert!(children.is_empty(), "{junk}"),
        }
    }
}

#[test]
fn entities_in_a_loc_are_decoded() {
    // `&amp;` in a query string is required by XML and is very common.
    let doc = parse(r#"<urlset><url><loc>https://example.com/a?x=1&amp;y=2</loc></url></urlset>"#);
    let Document::Urls(urls) = doc else {
        panic!("pages")
    };
    assert_eq!(urls[0].loc, "https://example.com/a?x=1&y=2");
}

#[test]
fn an_images_loc_is_not_mistaken_for_the_articles() {
    // THE bug real data found. The Guardian nests `<image:image><image:loc>`
    // inside every `<url>`, and a parser that takes any `loc` takes the
    // photograph's address as the article's — silently, on every entry. No
    // fixture written from the specification has an image in it; their news
    // sitemap has one on all 450.
    let doc = parse(
        r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
                   xmlns:news="http://www.google.com/schemas/sitemap-news/0.9"
                   xmlns:image="http://www.google.com/schemas/sitemap-image/1.1">
          <url>
            <loc>https://example.com/news/the-article</loc>
            <lastmod>2026-09-08T23:38:00Z</lastmod>
            <news:news>
              <news:publication_date>2026-09-08T23:35:41Z</news:publication_date>
              <news:title>The headline</news:title>
            </news:news>
            <image:image>
              <image:loc>https://i.example.com/photo.jpg?width=1200</image:loc>
              <image:caption>A caption</image:caption>
            </image:image>
          </url>
        </urlset>"#,
    );
    let Document::Urls(urls) = doc else {
        panic!("pages")
    };
    assert_eq!(urls.len(), 1);
    assert_eq!(
        urls[0].loc, "https://example.com/news/the-article",
        "the article's URL, not the photograph's"
    );
    assert_eq!(urls[0].title.as_deref(), Some("The headline"));
    assert!(urls[0].published.is_some());
}

#[test]
fn a_video_or_image_title_is_not_the_articles_title() {
    // The same shape one field over: `image:caption` and `video:title` sit
    // beside the news extension and mean something else entirely.
    let doc = parse(
        r#"<urlset>
          <url>
            <loc>https://example.com/a</loc>
            <video:video xmlns:video="http://www.google.com/schemas/sitemap-video/1.1">
              <video:title>A video clip</video:title>
            </video:video>
          </url>
        </urlset>"#,
    );
    let Document::Urls(urls) = doc else {
        panic!("pages")
    };
    assert_eq!(urls[0].title, None, "a video's title is not the article's");
}
