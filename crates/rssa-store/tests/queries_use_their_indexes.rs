//! The queries that matter are served by an index, not checked against one.
//!
//! A statement that fell back to a table scan returns exactly the same rows
//! and only gets slower as the table grows, so nothing about a correct result
//! says whether the index was used. `EXPLAIN` does.

use rssa_core::model::{Event, FetchableUrl};
use rssa_store::Store;
use url::Url;

async fn populated() -> Store {
    let store = Store::memory().await.expect("an in-memory store");
    let url = Url::parse("https://example.com/feed.xml").expect("url");
    let uri = store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");
    let now = chrono::Utc::now();
    // Enough documents that BM25's IDF is not clamped to zero.
    let mut titles: Vec<String> = (1..30).map(|n| format!("Weather report {n}")).collect();
    titles.push("Fed holds rates steady".into());
    for (n, title) in titles.into_iter().enumerate() {
        let mut e = Event::new(uri.id.clone(), uri.domain.clone(), now);
        e.url = format!("https://example.com/{n}");
        e.title = title;
        store.events().store(&e).await.expect("storing");
    }
    store
}

#[tokio::test]
async fn the_fulltext_index_drives_a_search_rather_than_filtering_a_scan() {
    let plan = populated()
        .await
        .explain("SELECT title FROM event WHERE title @1@ 'rates'")
        .await
        .expect("explaining");
    assert!(
        plan.contains("event_search_title"),
        "the search must be served BY the full-text index, not merely checked \
         against it row by row.\n\n{plan}"
    );
}

#[tokio::test]
async fn a_feed_scoped_listing_uses_the_uri_index() {
    let store = populated().await;
    let plan = store
        .explain(
            "SELECT * FROM event WHERE uri = type::record('uri', 'x')
             ORDER BY collected DESC, id DESC LIMIT 50 START 0",
        )
        .await
        .expect("explaining");
    assert!(
        plan.contains("event_uri"),
        "a per-feed listing must walk the (uri, collected) index:\n\n{plan}"
    );
    assert!(!plan.contains("TableScan"), "{plan}");
}

#[tokio::test]
async fn search_ranks_rather_than_returning_a_flat_zero() {
    let store = populated().await;
    let hits = store.events().search("rates", 10).await.expect("searching");
    let hit = hits.first().expect("the one matching story");
    assert!(
        hit.score > 0.0,
        "BM25 must produce a real score; got {}",
        hit.score
    );
}

#[test]
fn no_query_carries_an_optional_filter_as_an_or() {
    // `($p = NONE OR field = $p)` reads as an optional filter and defeats every
    // index: the planner cannot serve a disjunction with a bound-parameter test
    // from an index, so the whole table is scanned.
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/repo");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&repo).expect("the repo directory is readable") {
        let path = entry.expect("entry").path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let source = std::fs::read_to_string(&path).expect("readable");
        for (i, line) in source.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains("= NONE OR") {
                offenders.push(format!("{name}:{}: {trimmed}", i + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "optional filters folded into an OR:\n{}",
        offenders.join("\n")
    );
}
