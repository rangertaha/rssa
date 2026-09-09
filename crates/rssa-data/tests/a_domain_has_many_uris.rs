//! The shape a curated site turns into.
//!
//! ```text
//! DOMAIN            URI                    RULES
//! example.com  ──>  /feed.xml         ──>  <rule>…
//!              ──>  /sports/
//!              ──>  /politics/        ──>  <rule>… <rule>…
//! ```
//!
//! Three claims, and each has a way of quietly not being true.
//!
//! **A domain has many URIs.** One `site.toml` is one domain and as many URIs
//! as it lists — feeds and pages together, since a URI is a feed XML or an HTML
//! page and the only difference is the downloader that reads it.
//!
//! **A URI has its own rules.** There is no domain-level rules table, so a
//! site's rules are copied onto each URI. A file that stored them once and
//! expected inheritance would produce rules that never run.
//!
//! **A page is not a feed.** `downloaders` and the `html` options in `config`
//! are what separate them, and `config` is the piece with previous form: a
//! selector dropped on the way to the database leaves the `html` downloader on
//! its default `article` selector, which matches nothing on most news sites and
//! yields an empty batch on every poll without failing.

use rssa_core::portable::Record;

const SITE: &str = r#"
host = "example.com"
name = "The Example"
lang = "en"
country = "USA"

[[rules]]
field = "author"
type = "css"
value = ".byline"
priority = 30

[[feeds]]
url = "https://www.example.com/feed.xml"
schedules = ["*/15 * * * *"]

[[feeds.rules]]
field = "summary"
type = "css"
value = ".standfirst"
priority = 40

[[pages]]
url = "https://www.example.com/sports/"
item_selector = "article.card"

[[pages]]
url = "https://www.example.com/politics/"
item_selector = "li.story"
title_selector = "h3"
link_selector = "a.headline"

[[pages.rules]]
field = "title"
type = "css"
value = "h1.politics-headline"
priority = 40

# Last, deliberately: `[[pages.rules]]` attaches to the page above it, so a
# page added between one and its rules silently steals them.
[[pages]]
url = "https://www.example.com/archive/"
role = "traverse"
link_selector = "a.page"
max_discovered = 40
"#;

fn site() -> rssa_data::Site {
    toml::from_str(SITE).expect("the example site parses")
}

fn records() -> Vec<Record> {
    site().records().expect("it produces records")
}

fn uris() -> Vec<rssa_core::portable::UriRecord> {
    records()
        .into_iter()
        .filter_map(|r| match r {
            Record::Uri(u) => Some(u),
            _ => None,
        })
        .collect()
}

#[test]
fn one_site_is_one_domain_and_many_uris() {
    let records = records();
    let domains: Vec<_> = records
        .iter()
        .filter(|r| matches!(r, Record::Domain(_)))
        .collect();
    assert_eq!(domains.len(), 1, "one site, one domain");
    assert_eq!(uris().len(), 4, "a feed and three pages are four URIs");

    let Some(Record::Domain(domain)) = records.first() else {
        panic!("the domain comes first, so an importer has it before the URIs")
    };
    assert_eq!(domain.host, "example.com");
    assert_eq!(domain.title.as_deref(), Some("The Example"));
    assert_eq!(domain.tags, vec!["country:usa".to_string()]);
}

#[test]
fn a_feed_and_a_page_differ_only_by_downloader_and_options() {
    let uris = uris();
    let feed = uris.iter().find(|u| u.url.ends_with("feed.xml")).unwrap();
    let page = uris.iter().find(|u| u.url.ends_with("/sports/")).unwrap();

    assert_eq!(feed.downloaders, vec!["feed".to_string()]);
    assert_eq!(page.downloaders, vec!["html".to_string()]);
    assert!(feed.config.is_empty(), "a feed needs no selectors");
    assert_eq!(feed.domain, page.domain, "both are on the same domain");
}

#[test]
fn a_pages_selectors_reach_the_downloaders_options() {
    // `uri.config` is a map of plugin name to that plugin's table, which is how
    // the `html` downloader is configured per source. A selector lost here
    // leaves the downloader on its default `article`, which matches nothing on
    // most news sites — and an empty batch is not a failure, so it polls for
    // ever and reports success.
    let uris = uris();
    let politics = uris.iter().find(|u| u.url.ends_with("/politics/")).unwrap();
    let html = politics
        .config
        .get("html")
        .and_then(|v| v.as_table())
        .expect("the html downloader's options");

    assert_eq!(
        html.get("item_selector").and_then(|v| v.as_str()),
        Some("li.story")
    );
    assert_eq!(
        html.get("title_selector").and_then(|v| v.as_str()),
        Some("h3")
    );
    assert_eq!(
        html.get("link_selector").and_then(|v| v.as_str()),
        Some("a.headline")
    );
    assert_eq!(
        html.get("discover_links").and_then(|v| v.as_bool()),
        Some(false),
        "an extract page does not also spider"
    );

    // Absent, not defaulted: an option nobody set must not be written, or the
    // file silently overrides whatever the operator configured globally.
    let sports = uris.iter().find(|u| u.url.ends_with("/sports/")).unwrap();
    let html = sports
        .config
        .get("html")
        .and_then(|v| v.as_table())
        .unwrap();
    assert!(html.get("title_selector").is_none());
}

#[test]
fn a_traverse_page_follows_links_and_extracts_nothing() {
    // The distinction that has nowhere else to live: a URI is either a page to
    // extract from or a path to walk. The `html` downloader has done both jobs
    // since it was written, and every page got the same default whichever it
    // actually was.
    let uris = uris();
    let archive = uris.iter().find(|u| u.url.ends_with("/archive/")).unwrap();
    let html = archive
        .config
        .get("html")
        .and_then(|v| v.as_table())
        .unwrap();

    assert_eq!(
        html.get("discover_links").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        html.get("max_discovered").and_then(|v| v.as_integer()),
        Some(40)
    );
    assert!(
        html.get("item_selector").is_none(),
        "a traverse page has nothing to extract"
    );
    assert_eq!(
        html.get("max_items").and_then(|v| v.as_integer()),
        Some(0),
        "and must say so explicitly — the downloader's default is 200, so a \
         traverse page left on it extracts link text as articles: titles with \
         no bodies, which look like stories"
    );
}

#[test]
fn a_page_must_say_how_it_is_read() {
    // An extract page with no selector falls back to the downloader's
    // `article`, which matches nothing on most news sites — and an empty batch
    // is not a failure, so it polls for ever and reports success.
    let missing: rssa_data::Site = toml::from_str(
        r#"
        host = "example.com"
        name = "The Example"
        [[pages]]
        url = "https://www.example.com/sports/"
        "#,
    )
    .expect("parses");
    let error = missing
        .records()
        .expect_err("an extract page needs a selector");
    assert!(error.contains("item_selector"), "{error}");

    // And the other direction: a selector on a traverse page never runs, and
    // reads as though it does.
    let confused: rssa_data::Site = toml::from_str(
        r#"
        host = "example.com"
        name = "The Example"
        [[pages]]
        url = "https://www.example.com/archive/"
        role = "traverse"
        item_selector = "li.story"
        "#,
    )
    .expect("parses");
    let error = confused.records().expect_err("one or the other");
    assert!(error.contains("traverse"), "{error}");
}

#[test]
fn every_uri_carries_the_sites_rules() {
    // There is no domain-level rules table. `uri.extract_rules` is where a rule
    // lives, so the site's rules are copied onto each URI — including the pages
    // that declare none of their own, which would otherwise be crawled with
    // nothing but the shipped defaults.
    for uri in uris() {
        assert!(
            uri.rules.iter().any(|r| r.value == ".byline"),
            "{} did not inherit the site's rules",
            uri.url
        );
    }
}

#[test]
fn a_uris_own_rule_is_tried_before_the_sites() {
    // At equal priority the earlier rule wins, so a rule written for one
    // section must come first — it exists to refine the site-wide one, and
    // ordering is the only thing that says so.
    let uris = uris();
    let politics = uris.iter().find(|u| u.url.ends_with("/politics/")).unwrap();
    assert_eq!(
        politics.rules.first().map(|r| r.value.as_str()),
        Some("h1.politics-headline")
    );

    let feed = uris.iter().find(|u| u.url.ends_with("feed.xml")).unwrap();
    assert_eq!(
        feed.rules.first().map(|r| r.value.as_str()),
        Some(".standfirst")
    );
    assert!(
        !feed.rules.iter().any(|r| r.value == "h1.politics-headline"),
        "one URI's rules must not leak onto another's"
    );
}

#[test]
fn a_uri_is_filed_under_its_own_host_not_the_sites() {
    // A publication's feed often lives elsewhere — `feeds.<brand>.com`, a CDN
    // split, an aggregator. Filing it under the site's host puts it on a domain
    // it is not on, where per-host politeness then meters the wrong thing.
    let site: rssa_data::Site = toml::from_str(
        r#"
        host = "example.com"
        name = "The Example"
        [[feeds]]
        url = "https://feeds.feedburner.com/example"
        "#,
    )
    .expect("parses");
    let Some(Record::Uri(uri)) = site.records().unwrap().into_iter().nth(1) else {
        panic!("a uri follows the domain")
    };
    assert_eq!(uri.domain, "feeds.feedburner.com");
}

#[test]
fn everything_arrives_disabled() {
    // The bulk list's rule, for the bulk list's reason: nothing starts fetching
    // before somebody has chosen it.
    for uri in uris() {
        assert!(!uri.enabled, "{} is enabled", uri.url);
    }
}

#[test]
fn every_shipped_site_produces_valid_records() {
    // The data-driven half: whatever is in `sites/` must actually convert.
    let records = rssa_data::site_records().expect("the shipped sites convert");
    assert!(!records.is_empty(), "no curated sites at all");
    for record in &records {
        if let Record::Uri(uri) = record {
            assert!(!uri.downloaders.is_empty(), "{} has no downloader", uri.url);
            assert!(
                url::Url::parse(&uri.url).is_ok(),
                "{} is not a URL",
                uri.url
            );
        }
    }
}
