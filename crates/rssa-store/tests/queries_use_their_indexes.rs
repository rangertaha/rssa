//! The queries that were written for an index are actually served by it.
//!
//! # The class this retires
//!
//! An index that is never chosen produces **exactly the right answer**. Nothing
//! errors, nothing looks wrong, and the only symptom is that the query gets
//! slower as the table grows — which is invisible on the twenty rows a test
//! inserts and fatal on the two million a year of crawling produces.
//!
//! It has already happened twice, both times for the same reason. SurrealDB's
//! planner only considers an index when **every conjunct of the WHERE is
//! ANDed** — index selection and the order-backed scan both sit inside
//! `if p.all_and` in `idx/planner/plan.rs`. So the readable way to write an
//! optional filter:
//!
//! ```sql
//! WHERE ($feed = NONE OR uri = $feed) AND ($topic = NONE OR …)
//! ```
//!
//! is an OR, and it silently disables the whole plan. The listing read every
//! row of the table with its article bodies, sorted the lot in memory and
//! returned fifty; the search used its FULLTEXT indexes as a per-row membership
//! test over a full scan rather than letting them drive it.
//!
//! Both were fixed by naming only the conditions the caller gave, and neither
//! fix was observable in a result. `EXPLAIN` is the only thing that can see it,
//! so these assert on the plan.

use rssa_core::entity::PropertyValue;
use rssa_core::model::FetchableUrl;
use rssa_store::repo::Stored;
use rssa_store::Store;
use std::collections::BTreeMap;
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

    // Enough documents that BM25's IDF is not clamped to zero. It floors at
    // `ln((N - n + 0.5) / (n + 0.5))`, so on a corpus of two where one matches,
    // every score is legitimately 0 — which looks exactly like broken scoring
    // and is not.
    let mut titles: Vec<String> = (1..30).map(|n| format!("Weather report {n}")).collect();
    titles.push("Fed holds rates steady".into());

    for (n, title) in titles.into_iter().enumerate() {
        let typed = store
            .types()
            .object(
                "article",
                BTreeMap::from([
                    ("title".to_string(), PropertyValue::Text(title)),
                    (
                        "url".to_string(),
                        PropertyValue::Text(format!("https://example.com/{n}")),
                    ),
                ]),
            )
            .expect("a valid article");
        store
            .objects()
            .insert(
                &typed,
                &Stored {
                    uri: &uri.id,
                    key: &format!("k{n}"),
                    provenance: &[],
                    property_source: &BTreeMap::new(),
                    extra: &BTreeMap::new(),
                },
            )
            .await
            .expect("storing");
    }
    store
}

#[tokio::test]
async fn the_fulltext_index_drives_a_search_rather_than_filtering_a_scan() {
    let plan = populated()
        .await
        .explain("SELECT title FROM object WHERE title @1@ 'rates'")
        .await
        .expect("explaining");

    assert!(
        plan.contains("object_search_title"),
        "the search must be served BY the full-text index, not merely checked \
         against it row by row. A plan that scans the table and tests each row \
         returns the same articles and reads every body in the database to do \
         it.\n\n{plan}"
    );
}

#[tokio::test]
async fn a_feed_scoped_listing_uses_the_found_index() {
    let store = populated().await;
    let uri = store
        .uris()
        .list()
        .await
        .expect("listing")
        .first()
        .expect("the uri")
        .id
        .clone();

    // The shape `Objects::found_by` builds for `?feed=<id>&limit=50` — the
    // TUI's object view, on a timer. Where an object was found is a `found`
    // edge, so the listing walks that edge's `(in, first_seen)` index, with
    // the other filters applied to the object at the far end as it goes.
    let plan = store
        .explain(&format!(
            "SELECT VALUE out FROM found WHERE in = uri:{} AND out.kind = 'article' \
             ORDER BY first_seen DESC, out DESC LIMIT 50 START 0",
            uri.0
        ))
        .await
        .expect("explaining");

    assert!(
        plan.contains("found_seen"),
        "`found_seen` is on (in, first_seen) and exists for exactly this query. \
         Without it the view reads every edge of every feed on every refresh, \
         and a `SELECT … FROM object WHERE id IN (subquery)` is a table scan of \
         `object` with the subquery as a predicate.\n\n{plan}"
    );
    assert!(
        !plan.contains("TableScan"),
        "a filter on the far end must stay a filter over the index scan, not \
         turn the whole thing into a scan.\n\n{plan}"
    );
}

#[tokio::test]
async fn search_ranks_rather_than_returning_a_flat_zero() {
    let store = populated().await;
    let hits = store
        .objects()
        .search("rates", None, &[], 10)
        .await
        .expect("searching");

    let hit = hits.first().expect("the one matching article");
    assert!(
        hit.score > 0.0,
        "BM25 must produce a real score; a flat 0.0 means `ORDER BY score` is \
         ordering nothing and `rssa search` is returning matches in storage \
         order while printing a ranking column. Got {}",
        hit.score
    );
}

#[test]
fn no_query_carries_an_optional_filter_as_an_or() {
    // The class test for the shape the module header describes.
    //
    // The two `EXPLAIN` tests above prove the pattern MATTERS, on the two
    // queries it was caught on. They cannot prove it is absent everywhere, and
    // it was not: after both fixes, and after the comment in `Runs::recent`
    // spelling out the reason, three more live queries still carried the guard
    // — `Runs::since`, `Objects::scan_after` and `Links::scan_after`. One of
    // them sat twenty lines below that comment.
    //
    // An EXPLAIN test per query would need a query per test and would still
    // only cover the ones somebody thought of. The pattern is a string, so
    // reading for it catches every occurrence including the ones nobody has
    // written yet — which is the difference between fixing three instances and
    // retiring the class.
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/repo");

    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&repo).expect("the repo directory is readable") {
        let path = entry.expect("a directory entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();
        let source = std::fs::read_to_string(&path).expect("a readable module");

        for (i, line) in source.lines().enumerate() {
            let trimmed = line.trim();
            // Prose explaining the trap is not the trap. Every occurrence in
            // this crate that is not SQL is a comment saying not to do it.
            if trimmed.starts_with("//") || trimmed.starts_with("///") {
                continue;
            }
            if trimmed.contains("= NONE OR") {
                offenders.push(format!("{name}:{}: {trimmed}", i + 1));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these queries write an optional filter as an OR:\n\n  {}\n\n\
         SurrealDB's planner considers an index only when every conjunct is \
         ANDed, so a `($p = NONE OR …)` guard disables the plan for the WHOLE \
         query — including the order-backed scan that a paged export depends \
         on. Name only the conditions the caller actually gave, the way \
         `Runs::recent` and `Objects::list` build their SQL. The answer is \
         right either way; that is what makes this invisible until the table \
         is large.",
        offenders.join("\n  ")
    );
}
