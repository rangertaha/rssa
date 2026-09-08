//! A recorded page, through the rules, into the database, and out as a graph.
//!
//! `curated_sites.rs` asserts what the rules extract; `promotion.rs` in
//! `rssa-store` asserts what promotion does with properties handed to it. This
//! is the join between them, and it is the only test that runs the whole way on
//! a page a publisher really served.
//!
//! It is worth having separately because the two halves agree on names that
//! nothing else checks together. The rules write `author` and `publisher`; the
//! catalog promotes from properties called `author` and `publisher`. Rename one
//! and both existing suites stay green: the rules still extract, promotion
//! still promotes what it is given, and the edge simply never appears.

use rssa_core::model::{FetchableUrl, Object};
use rssa_store::repo::Stored;
use rssa_store::Store;
use std::collections::BTreeMap;

/// Every site with a fixture, extracted and stored, with its edges.
async fn graph_for(host: &str, file: &str) -> Vec<(String, String, String)> {
    let site = rssa_data::sites()
        .into_iter()
        .find(|s| s.host == host)
        .unwrap_or_else(|| panic!("`{host}` is not a curated site"));

    let document = rssa_data::sites_dir()
        .join(host)
        .join("fixtures")
        .join(file);
    let document = std::fs::read_to_string(&document)
        .unwrap_or_else(|e| panic!("{}: {e}", document.display()));

    let mut object = Object::empty("article");
    // The URL the feed gave, before any rule runs. In a crawl this comes from
    // `RawItem.url` — the feed item's link — and the rules only ever REPLACE it
    // with a canonical one. Starting from nothing was a mistake the first
    // version of this test made and NPR's text-only mirror caught: that page
    // has no `rel="canonical"`, no `og:url` and no JSON-LD, so `url` was never
    // set and the catalog refused an article without one. Correctly — but the
    // absence was the test's, not the crawl's.
    object.set_text(
        "url",
        &site
            .fixtures
            .iter()
            .find(|f| f.file == file)
            .expect("the fixture is declared")
            .url,
    );
    rssa_plugins::stages::fields::apply_rules(
        &site.all_rules().expect("the site's rules resolve"),
        &document,
        &mut object,
    );

    let store = Store::memory().await.expect("an in-memory store");
    let feed = url::Url::parse("https://example.com/feed.xml").expect("a url");
    let uri = store
        .uris()
        .create(
            &FetchableUrl::of(&feed).expect("fetchable"),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");

    let catalog = store.types();
    let typed = catalog
        .object("article", object.properties.clone())
        .unwrap_or_else(|e| panic!("{host} produced an object the catalog refuses: {e}"));
    let about = Stored {
        uri: &uri.id,
        domain: &uri.domain,
        key: host,
        provenance: &[],
        property_source: &BTreeMap::new(),
        extra: &BTreeMap::new(),
    };
    let id = store
        .objects()
        .insert(&typed, &about)
        .await
        .expect("storing")
        .expect("a new object");

    let report = store
        .promotions()
        .apply(&id, "article", &object.properties, &about)
        .await;
    assert!(
        report.refused.is_empty(),
        "{host}: promotion refused something: {:?}",
        report.refused
    );

    let mut edges = Vec::new();
    for link in store.links().out_of(&id).await.expect("listing edges") {
        let to = store
            .objects()
            .get(&link.to)
            .await
            .expect("reading")
            .expect("the far end exists");
        edges.push((link.kind.clone(), to.kind.clone(), to.title().to_string()));
    }
    edges.sort();
    edges
}

#[tokio::test]
async fn a_bbc_article_arrives_with_its_writer_and_its_publisher() {
    // Both halves of the byline problem in one page. BBC's `article:author` is
    // a Facebook URL, so the person here can only have come from the site rule
    // that reads the byline out of the page body — and the organization can
    // only have come from `og:site_name`, since BBC's JSON-LD publisher is
    // "BBC News" too but sits below it.
    assert_eq!(
        graph_for("bbc.co.uk", "article.html").await,
        vec![
            (
                "authored_by".to_string(),
                "person".to_string(),
                "Paul Adams".to_string()
            ),
            (
                "published_by".to_string(),
                "organization".to_string(),
                "BBC News".to_string()
            ),
        ]
    );
}

#[tokio::test]
async fn a_page_with_no_publisher_still_gets_its_writer() {
    // NPR's text-only mirror carries no `og:site_name` and no JSON-LD at all,
    // so there is nothing to publish it BY — and the byline, which exists only
    // as a bare `<p>By …</p>`, still becomes a person. A page that yields one
    // edge and not two is the normal case on the open web, and promotion has to
    // do the half it can.
    assert_eq!(
        graph_for("text.npr.org", "article.html").await,
        vec![(
            "authored_by".to_string(),
            "person".to_string(),
            "Josh Baker, Sara Obeidat".to_string()
        )]
    );
}
