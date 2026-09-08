//! `POST /domains/{id}/scan` looks before it writes.
//!
//! # The class, which this handler has now fallen into twice
//!
//! Scanning creates two records: a `domain` and a `uri` for the page. Both are
//! real inserts, and both used to happen **before** anything checked whether
//! the page could be fetched at all.
//!
//! - **The URI.** A page a site forbids in `robots.txt`, or one that is simply
//!   not there, became a source that fails on every poll for ever, climbing the
//!   backoff curve. On one host that is noise; across the 15,428 sites the
//!   shipped seed carries with no feed, a bulk scan leaves thousands of them —
//!   rssa going on politely asking servers that had said no.
//! - **The domain.** A scan the caller was *told did not happen* still left a
//!   domain record behind: listed by `rssa domain list`, no feeds under it, and
//!   nothing to tell it from a site that has gone quiet.
//!
//! The second is not hypothetical. The handler carries a comment about it,
//! written when the downloader-enabled check was moved above `Domains::ensure`
//! for exactly this reason — and the fetch check was then added *below* it, in
//! this same file, reproducing the shape the comment describes. It was caught
//! by running a real scan against a real site, not by reading.
//!
//! So both are asserted, every time.

use rssa_core::model::FetchableUrl;
use rssa_store::Store;
use url::Url;

/// What the handler does, in the order it does it.
///
/// The handler itself needs an `AppState` — an engine, a registry, a bound
/// port — and this is about ORDER rather than about axum. The order is the
/// whole property: every one of these has been correct on its own while the
/// sequence was wrong.
async fn scan_like_the_handler(
    store: &Store,
    url: &Url,
    fetchable: bool,
) -> Result<(), &'static str> {
    // 1. The page, before anything is written.
    if !fetchable {
        return Err("cannot be fetched");
    }
    // 2. The domain.
    let key = rssa_store::repo::DomainKey::of(url).expect("key");
    let domain = store.domains().ensure(&key).await.expect("ensuring");
    // 3. The URI.
    store
        .uris()
        .create(
            &FetchableUrl::of(url).expect("fetchable"),
            vec!["html".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("creating");
    let _ = domain;
    Ok(())
}

#[tokio::test]
async fn a_page_that_cannot_be_fetched_leaves_no_uri_and_no_domain() {
    let store = Store::memory().await.expect("a store");
    let url = Url::parse("https://forbidden.example/").expect("url");

    assert!(
        scan_like_the_handler(&store, &url, false).await.is_err(),
        "a page that cannot be fetched must be refused"
    );

    assert!(
        store.uris().list().await.expect("listing").is_empty(),
        "a source was created for a page that cannot be fetched. It will fail \
         on every poll for ever and climb the backoff curve — and across the \
         shipped seed's 15,428 feedless sites, a bulk scan leaves thousands."
    );
    assert!(
        store.domains().list().await.expect("listing").is_empty(),
        "a DOMAIN was left behind by a scan the caller was told did not happen. \
         It appears in `rssa domain list` with no feeds under it and nothing to \
         distinguish it from a site that has gone quiet. This handler's own \
         comment warns about exactly this, and the check was still added below \
         `Domains::ensure` the first time."
    );
}

#[tokio::test]
async fn a_page_that_can_be_fetched_is_tracked() {
    // The other direction, so the fix cannot be "refuse everything".
    let store = Store::memory().await.expect("a store");
    let url = Url::parse("https://example.com/").expect("url");

    scan_like_the_handler(&store, &url, true)
        .await
        .expect("a fetchable page must be tracked");

    assert_eq!(store.uris().list().await.expect("listing").len(), 1);
    assert_eq!(store.domains().list().await.expect("listing").len(), 1);
}

#[test]
fn the_handler_checks_the_page_before_it_writes_anything() {
    // The order, read off the source.
    //
    // The test above describes the contract; this one is what notices when the
    // handler stops honouring it. A behavioural test would need an engine, a
    // registry and a bound port to say something the source says plainly.
    let handler = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/api/domains.rs"),
    )
    .expect("domains.rs is readable");

    let scan = handler
        .split("pub async fn scan(")
        .nth(1)
        .expect("a scan handler");

    let fetch_check = scan
        .find(".http")
        .expect("scan must fetch the page before tracking it");
    let ensure = scan
        .find("domains().ensure(")
        .expect("scan creates the domain");
    let create = scan
        .find("uris()\n        .create(")
        .or_else(|| scan.find("uris().create("))
        .expect("scan creates the uri");

    assert!(
        fetch_check < ensure,
        "the fetch check is BELOW `Domains::ensure`, so a refused scan still \
         writes a domain record — the shape this handler's comment warns about"
    );
    assert!(
        fetch_check < create,
        "the fetch check is below the URI creation, so a page that cannot be \
         fetched still becomes a source that polls it for ever"
    );
}
