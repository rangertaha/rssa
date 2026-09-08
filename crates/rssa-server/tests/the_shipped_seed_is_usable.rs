//! The list of news sites the binary carries must be one it can actually apply.
//!
//! # The class this retires
//!
//! `crates/rssa-data/data/news-sites.jsonl` is `include_str!`d into the binary and applied on a
//! user's very first launch. **Nothing else compiles it.** So a typo, a stale
//! field name, or a format bump leaves a data file that is fine in review, fine
//! in CI, and fails on somebody's machine the one time it ever runs — logged as
//! a warning, on the one launch nobody is watching a log.
//!
//! It is the same shape as the config template: a checked-in file that only the
//! user's first run exercises. `the_shipped_config_is_usable.rs` guards that
//! one; this guards this one.

use rssa_core::portable::Record;
use rssa_server::seed;

#[test]
fn the_shipped_list_parses() {
    let records = seed::parse(seed::shipped()).unwrap_or_else(|e| {
        panic!(
            "the shipped seed does not parse: {e}\n\n\
             It is `include_str!`d and applied on a user's first launch, where \
             the failure is a log line nobody reads. Regenerate it with \
             `rssa seed --from <directory> --verify -o crates/rssa-data/data/news-sites.jsonl`."
        )
    });

    assert!(
        records.len() > 100,
        "only {} records — a seed this small is not the shipped list, and this \
         test would pass against an empty file",
        records.len()
    );
}

#[test]
fn it_starts_with_a_header_this_build_can_read() {
    let records = seed::parse(seed::shipped()).expect("parsed above");
    let Some(Record::Header(header)) = records.first() else {
        panic!("the seed must start with a header; a reader checks the format version first");
    };
    assert_eq!(
        header.rssa,
        rssa_core::portable::FORMAT,
        "the shipped seed was written for format {} and this build reads {}. An \
         import refuses a version it does not know — correctly — so the seed \
         would be silently skipped on every fresh install.",
        header.rssa,
        rssa_core::portable::FORMAT
    );
}

#[test]
fn every_feed_is_disabled_and_every_url_is_fetchable() {
    let records = seed::parse(seed::shipped()).expect("parsed above");

    let mut enabled = Vec::new();
    let mut unfetchable = Vec::new();
    let mut uris = 0usize;

    for record in &records {
        let Record::Uri(uri) = record else { continue };
        uris += 1;
        if uri.enabled {
            enabled.push(uri.url.clone());
        }
        // The same judgement the importer will make. A URL it refuses is a line
        // that would be reported as skipped on every fresh install — noise in
        // the one log a new user might read.
        match url::Url::parse(&uri.url)
            .ok()
            .and_then(|u| rssa_core::model::FetchableUrl::of(&u).ok())
        {
            Some(_) => {}
            None => unfetchable.push(uri.url.clone()),
        }
    }

    assert!(uris > 100, "only {uris} feeds in the shipped seed");
    assert!(
        enabled.is_empty(),
        "{} shipped feeds are ENABLED:\n\n  {}\n\n\
         Every one would be scheduled at first launch, firing that many requests \
         before the user had chosen anything — and the per-host limiter does not \
         help when every host is different.",
        enabled.len(),
        enabled
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n  ")
    );
    assert!(
        unfetchable.is_empty(),
        "these shipped URLs are not fetchable:\n\n  {}",
        unfetchable
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

#[test]
fn every_feed_names_a_domain_the_seed_also_carries() {
    // The format's ordering contract, checked against the actual file: a URI
    // whose domain is not in the stream imports into a site nobody declared, or
    // is skipped. Either way the count in the log is not the count on disk.
    let records = seed::parse(seed::shipped()).expect("parsed above");

    let hosts: std::collections::HashSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Domain(d) => Some(d.host.as_str()),
            _ => None,
        })
        .collect();

    let orphans: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Uri(u) if !hosts.contains(u.domain.as_str()) => Some(u.url.as_str()),
            _ => None,
        })
        .collect();

    assert!(!hosts.is_empty(), "no domains in the seed at all");
    assert!(
        orphans.is_empty(),
        "these feeds name a domain the seed does not declare:\n\n  {}",
        orphans
            .iter()
            .take(10)
            .copied()
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

/// A coherent slice of the shipped list: the header, and enough of it to
/// exercise the import.
///
/// The whole file is eighteen thousand records and importing it takes minutes,
/// so a test that applied all of it would be one nobody runs. A slice keeps
/// this exercising the SHIPPED data rather than a fixture the test invented,
/// which is the property worth having — a fixture proves the importer works and
/// says nothing about the file that ships.
fn a_slice_of_the_shipped_list(uris: usize) -> Vec<Record> {
    let all = seed::parse(seed::shipped()).expect("the shipped seed parses");
    let mut out = Vec::new();
    let mut taken = 0;
    for record in all {
        match &record {
            Record::Uri(_) if taken >= uris => continue,
            Record::Uri(_) => taken += 1,
            _ => {}
        }
        out.push(record);
    }
    out
}

#[tokio::test]
async fn it_applies_to_an_empty_store() {
    let store = rssa_store::Store::memory().await.expect("a store");
    // Domains and feeds both, so the ordering contract is exercised: a URI
    // whose domain has not been written yet is skipped.
    let slice = a_slice_of_the_shipped_list(25);

    seed::apply_records(&store, slice).await;

    let uris = store.uris().list().await.expect("listing");
    assert_eq!(uris.len(), 25);
    assert!(
        uris.iter().all(|u| !u.enabled),
        "every seeded feed must arrive disabled — thousands scheduled at first \
         launch would fire thousands of requests before the user had chosen \
         anything"
    );
    assert!(
        uris.iter().all(|u| u.title.is_some()),
        "and named: a list of hostnames is not a list of publications"
    );
}

#[tokio::test]
async fn it_runs_only_into_an_empty_database() {
    // The gate is "no URIs at all", not "this feed is missing". An
    // "is it missing?" check would re-add anything the user deleted, on every
    // restart, for ever.
    let store = rssa_store::Store::memory().await.expect("a store");
    seed::apply_records(&store, a_slice_of_the_shipped_list(5)).await;
    assert_eq!(store.uris().list().await.expect("listing").len(), 5);

    // Now `apply` — the gated entry point — must decline, because the database
    // is no longer empty. If it did not, it would apply all eighteen thousand
    // records here, which is also how this test would notice.
    seed::apply(&store, &rssa_core::config::SeedConfig::default()).await;
    assert_eq!(
        store.uris().list().await.expect("listing").len(),
        5,
        "seeding ran into a database somebody had already curated"
    );
}

#[tokio::test]
async fn switching_it_off_means_off() {
    let store = rssa_store::Store::memory().await.expect("a store");
    seed::apply(&store, &rssa_core::config::SeedConfig { enabled: false }).await;
    assert!(
        store.uris().list().await.expect("listing").is_empty(),
        "an operator who turned the seed off must get an empty database"
    );
}
