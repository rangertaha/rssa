//! Finding one site among sixteen thousand.
//!
//! # Why this exists at all
//!
//! A shipped installation knows about **sixteen thousand sites**, most of them
//! carrying no feed yet — they are the queue `rssa domain scan` works through.
//! An unfiltered list of those is not something anybody can read, and fetching
//! all of them so a client can throw most away is not something to do on every
//! invocation of `rssa domain list`.
//!
//! So the narrowing happens in the query. Each condition is a separate conjunct
//! rather than a `($p = NONE OR …)` guard, because SurrealDB only considers an
//! index when the whole WHERE is a conjunction — the same trap set out in
//! `docs/data-model.md` and guarded by `queries_use_their_indexes.rs`.

use rssa_store::repo::{DomainFilter, DomainKey};
use rssa_store::Store;
use url::Url;

/// A store holding a handful of sites, some tagged, some off.
async fn populated() -> Store {
    let store = Store::memory().await.expect("an in-memory store");

    for (host, tags, enabled) in [
        ("bbc.co.uk", vec!["country:gbr".to_string()], true),
        ("guardian.co.uk", vec!["country:gbr".to_string()], true),
        ("lemonde.fr", vec!["country:fra".to_string()], true),
        ("unknown-a.example", vec!["no-feed".to_string()], true),
        ("unknown-b.example", vec!["no-feed".to_string()], true),
        ("switched-off.example", vec!["no-feed".to_string()], false),
    ] {
        let url = Url::parse(&format!("https://{host}/")).expect("url");
        let key = DomainKey::of(&url).expect("key");
        store
            .domains()
            .create_full(&key, None, None, &tags, enabled)
            .await
            .expect("creating")
            .expect("a new host must create");
    }
    store
}

async fn hosts(store: &Store, filter: DomainFilter) -> Vec<String> {
    store
        .domains()
        .list_filtered(&filter)
        .await
        .expect("listing")
        .into_iter()
        .map(|d| d.host)
        .collect()
}

#[tokio::test]
async fn an_unfiltered_list_still_returns_everything() {
    // The default must not silently truncate: `Domains::list` is what every
    // existing caller uses, and a limit sneaking into it would drop domains
    // from the TUI and from the export.
    assert_eq!(
        populated()
            .await
            .domains()
            .list()
            .await
            .expect("listing")
            .len(),
        6,
        "a zero limit means every match, not no rows — the two are opposite \
         answers to the same number"
    );
}

#[tokio::test]
async fn a_tag_narrows_to_the_sites_carrying_it() {
    let store = populated().await;
    let mut found = hosts(
        &store,
        DomainFilter {
            tag: Some("no-feed".into()),
            ..Default::default()
        },
    )
    .await;
    found.sort();
    assert_eq!(
        found,
        vec![
            "switched-off.example".to_string(),
            "unknown-a.example".to_string(),
            "unknown-b.example".to_string()
        ],
        "`no-feed` is the queue worth scanning; without a way to ask for it, \
         those sites are indistinguishable from a site whose feeds were deleted"
    );
}

#[tokio::test]
async fn a_country_tag_works_the_same_way() {
    // Same mechanism, and the reason tags are a list rather than a flag: a site
    // can be a British publisher AND have no feed.
    let store = populated().await;
    let mut found = hosts(
        &store,
        DomainFilter {
            tag: Some("country:gbr".into()),
            ..Default::default()
        },
    )
    .await;
    found.sort();
    assert_eq!(
        found,
        vec!["bbc.co.uk".to_string(), "guardian.co.uk".to_string()]
    );
}

#[tokio::test]
async fn a_substring_finds_a_host_by_part_of_its_name() {
    let store = populated().await;
    let found = hosts(
        &store,
        DomainFilter {
            query: Some("guardian".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(found, vec!["guardian.co.uk".to_string()]);
}

#[tokio::test]
async fn a_substring_search_is_case_insensitive() {
    // Hosts are stored lowercased and people do not type them that way.
    let store = populated().await;
    let found = hosts(
        &store,
        DomainFilter {
            query: Some("LeMonde".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(found, vec!["lemonde.fr".to_string()]);
}

#[tokio::test]
async fn conditions_combine_rather_than_replace_each_other() {
    // Three filters at once, all ANDed. If one silently replaced another the
    // result would still look plausible — a shorter list is what a filter is
    // supposed to produce.
    let store = populated().await;
    let found = hosts(
        &store,
        DomainFilter {
            tag: Some("no-feed".into()),
            query: Some("unknown".into()),
            enabled: Some(true),
            ..Default::default()
        },
    )
    .await;
    let mut found = found;
    found.sort();
    assert_eq!(
        found,
        vec![
            "unknown-a.example".to_string(),
            "unknown-b.example".to_string()
        ],
        "the tag admits three, the substring admits two of those, and `enabled` \
         keeps both"
    );
}

#[tokio::test]
async fn the_disabled_ones_can_be_asked_for_on_their_own() {
    let store = populated().await;
    let found = hosts(
        &store,
        DomainFilter {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(found, vec!["switched-off.example".to_string()]);
}

#[tokio::test]
async fn paging_walks_the_whole_list_without_repeating_or_skipping() {
    // `ORDER BY host` is unique, so offset paging is total here — unlike the
    // object listing, where ties are the normal case and the order needs `id`
    // appended to be a sequence at all.
    let store = populated().await;
    let mut seen = Vec::new();
    for page in 0..3 {
        seen.extend(
            hosts(
                &store,
                DomainFilter {
                    limit: 2,
                    offset: page * 2,
                    ..Default::default()
                },
            )
            .await,
        );
    }
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(seen.len(), 6);
    assert_eq!(unique.len(), 6, "a page repeated a host: {seen:?}");
}

#[tokio::test]
async fn the_count_ignores_paging() {
    // "showing 2 of 3" is the only thing that tells a reader their filter did
    // something. Counting the page instead would always say "showing 2 of 2".
    let store = populated().await;
    let filter = DomainFilter {
        tag: Some("no-feed".into()),
        limit: 2,
        ..Default::default()
    };
    assert_eq!(
        store
            .domains()
            .list_filtered(&filter)
            .await
            .expect("listing")
            .len(),
        2
    );
    assert_eq!(
        store.domains().count(&filter).await.expect("counting"),
        3,
        "the count must describe the FILTER, not the page"
    );
}

#[tokio::test]
async fn creating_a_site_that_is_already_there_reports_it_rather_than_failing() {
    // `create_full` returns `None` for an existing host, decided by the unique
    // index rather than by a read beforehand — two importers, or an import
    // racing the crawl, would both see it missing.
    let store = populated().await;
    let url = Url::parse("https://bbc.co.uk/").expect("url");
    let key = DomainKey::of(&url).expect("key");
    assert!(
        store
            .domains()
            .create_full(&key, None, None, &[], true)
            .await
            .expect("creating")
            .is_none(),
        "a duplicate host is the expected case on a re-import, not a fault"
    );
    assert_eq!(store.domains().list().await.expect("listing").len(), 6);
}
