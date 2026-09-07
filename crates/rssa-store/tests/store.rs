//! Integration tests for the store, against an in-memory SurrealDB.
//!
//! These run the real schema and the real queries, so they catch SurrealQL
//! mistakes that unit tests cannot.

use rssa_core::model::*;
use rssa_store::repo::{DomainKey, ItemFilter, SourceUpdate};
use rssa_store::Store;
use std::collections::BTreeMap;
use url::Url;

async fn store() -> Store {
    Store::memory().await.expect("in-memory store")
}

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

/// A URL the scheduler could actually poll — what `Sources::create` takes.
fn fetchable(s: &str) -> FetchableUrl {
    FetchableUrl::parse(s).expect("a fetchable URL")
}

/// The domain key for a bare host, which is all these tests need.
fn key(host: &str) -> DomainKey {
    DomainKey::of(&url(&format!("https://{host}/"))).unwrap()
}

fn item(source: &Source, fingerprint: &str, title: &str) -> Item {
    Item {
        id: None,
        source: source.id.clone(),
        domain: source.domain.clone(),
        url: format!("https://example.com/{fingerprint}"),
        guid: None,
        fingerprint: fingerprint.to_string(),
        title: title.to_string(),
        summary: Some(format!("summary of {title}")),
        content: None,
        author: None,
        lang: None,
        published_at: Some(chrono::Utc::now()),
        fetched_at: chrono::Utc::now(),
        categories: vec![],
        topics: vec![],
        media: vec![],
        provenance: vec!["feed".into()],
        read: false,
        starred: false,
        extra: BTreeMap::new(),
    }
}

async fn a_source(store: &Store, url_str: &str) -> Source {
    store.domains().ensure(&key("example.com")).await.unwrap();
    store
        .sources()
        .create(
            &fetchable(url_str),
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            BTreeMap::new(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_domain_is_created_once_and_reused() {
    let store = store().await;
    let a = store.domains().ensure(&key("example.com")).await.unwrap();
    let b = store.domains().ensure(&key("example.com")).await.unwrap();
    assert_eq!(a.id, b.id, "ensure must not create a second domain");
    assert_eq!(store.domains().list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_source_round_trips_with_its_schedules_and_downloaders() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    assert_eq!(source.schedules, vec!["@hourly"]);
    assert_eq!(source.downloaders, vec!["feed"]);
    assert_eq!(source.status(), SourceStatus::New);
    assert!(source.enabled);

    let fetched = store
        .sources()
        .by_url(&url("https://example.com/feed.xml"))
        .await
        .unwrap();
    assert_eq!(fetched.unwrap().id, source.id);
}

#[tokio::test]
async fn multiple_schedules_and_downloaders_survive_a_round_trip() {
    let store = store().await;
    store.domains().ensure(&key("example.com")).await.unwrap();
    let source = store
        .sources()
        .create(
            &fetchable("https://example.com/feed.xml"),
            vec!["feed".into(), "html".into()],
            vec!["@hourly".into(), "@daily".into()],
            None,
            BTreeMap::new(),
        )
        .await
        .unwrap();

    // This is the `-s '@hourly' -s '@daily'` case from the README, and the
    // two-downloader fan-out from the architecture diagram.
    assert_eq!(source.schedules, vec!["@hourly", "@daily"]);
    assert_eq!(source.downloaders, vec!["feed", "html"]);
}

#[tokio::test]
async fn tracking_the_same_url_twice_is_refused() {
    let store = store().await;
    a_source(&store, "https://example.com/feed.xml").await;

    store.domains().ensure(&key("example.com")).await.unwrap();
    let err = store
        .sources()
        .create(
            &fetchable("https://example.com/feed.xml"),
            vec![],
            vec![],
            None,
            BTreeMap::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already tracked"), "{err}");
}

#[tokio::test]
async fn update_replaces_schedules_but_leaves_untouched_fields_alone() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    let updated = store
        .sources()
        .update(
            &source.id,
            SourceUpdate {
                schedules: Some(vec!["@daily".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // `feed update <url> -s '@daily'` means "this feed is now daily".
    assert_eq!(updated.schedules, vec!["@daily"]);
    // Everything not named is preserved.
    assert_eq!(updated.downloaders, vec!["feed"]);
    assert!(updated.enabled);
    assert_eq!(updated.url, source.url);
}

#[tokio::test]
async fn per_source_plugin_config_round_trips_through_toml() {
    let store = store().await;
    store.domains().ensure(&key("example.com")).await.unwrap();

    let mut config = BTreeMap::new();
    config.insert(
        "html".to_string(),
        toml::Value::Table(toml::map::Map::from_iter([(
            "article_selector".to_string(),
            toml::Value::String("article.post".into()),
        )])),
    );

    let source = store
        .sources()
        .create(
            &fetchable("https://example.com/blog"),
            vec!["html".into()],
            vec![],
            None,
            config,
        )
        .await
        .unwrap();

    let selector = source.config["html"]["article_selector"].as_str();
    assert_eq!(selector, Some("article.post"));
}

#[tokio::test]
async fn a_duplicate_fingerprint_is_reported_as_a_duplicate_not_an_error() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;
    let it = item(&source, "fp-1", "First post");

    let first = store.items().insert(&it).await.unwrap();
    assert!(first.is_some(), "the first insert stores the item");

    // Polling an unchanged feed re-offers the same item every time; that must
    // not look like a failure.
    let second = store.items().insert(&it).await.unwrap();
    assert!(
        second.is_none(),
        "a repeat insert is a duplicate, not an error"
    );

    assert_eq!(store.items().count().await.unwrap(), 1);
}

#[tokio::test]
async fn existing_fingerprints_answers_a_whole_batch_in_one_query() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;
    store
        .items()
        .insert(&item(&source, "fp-1", "One"))
        .await
        .unwrap();
    store
        .items()
        .insert(&item(&source, "fp-3", "Three"))
        .await
        .unwrap();

    let mut found = store
        .items()
        .existing_fingerprints(&["fp-1".into(), "fp-2".into(), "fp-3".into()])
        .await
        .unwrap();
    found.sort();
    assert_eq!(found, vec!["fp-1", "fp-3"]);

    assert!(store
        .items()
        .existing_fingerprints(&[])
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn items_can_be_listed_and_filtered_by_source() {
    let store = store().await;
    let a = a_source(&store, "https://example.com/a.xml").await;
    let b = a_source(&store, "https://example.com/b.xml").await;
    store
        .items()
        .insert(&item(&a, "fp-a", "From A"))
        .await
        .unwrap();
    store
        .items()
        .insert(&item(&b, "fp-b", "From B"))
        .await
        .unwrap();

    let all = store.items().list(&ItemFilter::default()).await.unwrap();
    assert_eq!(all.len(), 2);

    let only_a = store
        .items()
        .list(&ItemFilter {
            source: Some(a.id.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(only_a.len(), 1);
    assert_eq!(only_a[0].title, "From A");
}

#[tokio::test]
async fn full_text_search_ranks_and_filters_by_topic() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    let crypto = store.topics().create("crypto", None).await.unwrap();

    let mut btc = item(&source, "fp-btc", "Bitcoin surges past its record high");
    btc.topics = vec![crypto.id.clone()];
    store.items().insert(&btc).await.unwrap();
    store
        .items()
        .insert(&item(&source, "fp-sport", "Local team wins the final"))
        .await
        .unwrap();

    let hits = store.items().search("bitcoin", &[], 10).await.unwrap();
    assert_eq!(hits.len(), 1, "search must match only the bitcoin item");
    assert_eq!(hits[0].item.title, "Bitcoin surges past its record high");

    // `rssa search 'bitcoin' --topic crypto`
    let scoped = store
        .items()
        .search("bitcoin", std::slice::from_ref(&crypto.id), 10)
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);

    // A topic the item does not carry excludes it.
    let other = store.topics().create("sports", None).await.unwrap();
    let none = store
        .items()
        .search("bitcoin", &[other.id], 10)
        .await
        .unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn topics_are_addressed_by_name_or_slug_and_rename_keeps_their_id() {
    let store = store().await;
    let sports = store.topics().create("Sports", None).await.unwrap();
    assert_eq!(sports.slug, "sports");

    assert_eq!(
        store.topics().by_name("Sports").await.unwrap().unwrap().id,
        sports.id
    );
    assert_eq!(
        store.topics().by_name("sports").await.unwrap().unwrap().id,
        sports.id
    );

    // `rssa topic rename 'sports' 'politics'` must keep every tagged item.
    let renamed = store.topics().rename(&sports.id, "politics").await.unwrap();
    assert_eq!(renamed.id, sports.id, "rename must not create a new topic");
    assert_eq!(renamed.name, "politics");
    assert_eq!(renamed.slug, "politics");
    assert!(store.topics().by_name("sports").await.unwrap().is_none());
}

#[tokio::test]
async fn a_duplicate_topic_name_is_refused() {
    let store = store().await;
    store.topics().create("sports", None).await.unwrap();
    let err = store.topics().create("sports", None).await.unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
}

#[tokio::test]
async fn resolving_an_unknown_topic_name_reports_it() {
    let store = store().await;
    store.topics().create("sports", None).await.unwrap();

    let ok = store
        .topics()
        .resolve_all(&["sports".into()])
        .await
        .unwrap();
    assert_eq!(ok.len(), 1);

    // A typo must not silently widen the search to everything.
    let err = store
        .topics()
        .resolve_all(&["sports".into(), "spurts".into()])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("spurts"), "{err}");
}

#[tokio::test]
async fn deleting_a_topic_detaches_it_from_its_items() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;
    let topic = store.topics().create("sports", None).await.unwrap();

    let mut it = item(&source, "fp-1", "A match report");
    it.topics = vec![topic.id.clone()];
    let id = store.items().insert(&it).await.unwrap().unwrap();

    store.topics().delete(&topic.id).await.unwrap();

    let stored = store.items().get(&id).await.unwrap().unwrap();
    assert!(
        stored.topics.is_empty(),
        "the item must not point at a deleted topic"
    );
}

#[tokio::test]
async fn a_further_failure_does_not_leave_a_source_unprotected() {
    // The backoff is written in two steps, because the delay is a function of
    // the failure count that only exists after the first write. That is fine;
    // what was not fine is that the first write also set `backoff_until` to
    // NONE, so a source eleven failures deep and six hours into a backoff spent
    // a round-trip with no deadline at all — and if the second write did not
    // land (the caller only logs a warning), it never got one back. Every
    // subsequent timer then fetched a feed that had failed twelve times.
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    let deep = chrono::Utc::now() + chrono::Duration::hours(6);
    store
        .sources()
        .record_failure(&source.id, "first")
        .await
        .unwrap();
    store
        .sources()
        .record_failure_backoff(&source.id, deep)
        .await
        .unwrap();

    // It fails again. Between the two writes the OLD deadline must still hold.
    store
        .sources()
        .record_failure(&source.id, "again")
        .await
        .unwrap();

    let between = store.sources().get(&source.id).await.unwrap().unwrap();
    assert!(
        between.backoff_until.is_some(),
        "recording a failure must not blank the deadline it is about to replace"
    );
    assert!(
        !between.is_runnable(chrono::Utc::now()),
        "a source mid-backoff must stay held off across a second failure, even \
         if the write that extends the backoff never lands"
    );
}

#[tokio::test]
async fn success_clears_backoff_and_failure_records_it() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    let until = chrono::Utc::now() + chrono::Duration::minutes(5);
    let failures = store
        .sources()
        .record_failure(&source.id, "connection refused")
        .await
        .unwrap();
    assert_eq!(failures, 1);
    store
        .sources()
        .record_failure_backoff(&source.id, until)
        .await
        .unwrap();

    let after_failure = store.sources().get(&source.id).await.unwrap().unwrap();
    assert_eq!(after_failure.status(), SourceStatus::Backoff);
    assert_eq!(
        after_failure.last_error.as_deref(),
        Some("connection refused")
    );
    assert!(after_failure.backoff_until.is_some());
    assert!(
        !after_failure.is_runnable(chrono::Utc::now()),
        "backoff must hold the source off"
    );

    let next = chrono::Utc::now() + chrono::Duration::hours(1);
    store
        .sources()
        .set_next_run(&source.id, Some(next))
        .await
        .unwrap();
    store
        .sources()
        .set_cache_hints(&source.id, Some("etag-1".into()), None)
        .await
        .unwrap();
    store
        .sources()
        .record_success(&source.id, 3, None)
        .await
        .unwrap();

    let after_success = store.sources().get(&source.id).await.unwrap().unwrap();
    assert_eq!(after_success.status(), SourceStatus::Ok);
    assert_eq!(after_success.failure_count, 0);
    assert!(
        after_success.backoff_until.is_none(),
        "success must clear the backoff"
    );
    assert!(after_success.last_error.is_none());
    assert_eq!(after_success.etag.as_deref(), Some("etag-1"));
    assert_eq!(after_success.item_count, 3);
    assert!(after_success.is_runnable(chrono::Utc::now()));
    // The scheduler owns next_run; a successful fetch must not blank it.
    assert!(
        after_success.next_run.is_some(),
        "recording success must not clear next_run"
    );
}

#[tokio::test]
async fn deleting_a_source_removes_its_items_and_orphans_no_children() {
    let store = store().await;
    let parent = a_source(&store, "https://example.com/index.html").await;
    store.domains().ensure(&key("example.com")).await.unwrap();
    let child = store
        .sources()
        .create(
            &fetchable("https://example.com/section/feed.xml"),
            vec!["feed".into()],
            vec![],
            Some(&parent.id),
            BTreeMap::new(),
        )
        .await
        .unwrap();

    // The DOMAIN -> URI -> URI chain from the diagram.
    assert_eq!(store.sources().children(&parent.id).await.unwrap().len(), 1);

    store
        .items()
        .insert(&item(&parent, "fp-1", "One"))
        .await
        .unwrap();
    assert_eq!(store.items().count().await.unwrap(), 1);

    store.sources().delete(&parent.id).await.unwrap();

    assert!(store.sources().get(&parent.id).await.unwrap().is_none());
    assert_eq!(
        store.items().count().await.unwrap(),
        0,
        "its items go with it"
    );

    let orphan = store.sources().get(&child.id).await.unwrap().unwrap();
    assert!(
        orphan.parent.is_none(),
        "a surviving child must not point at a deleted parent"
    );
}

#[tokio::test]
async fn runs_are_recorded_from_start_to_finish() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    let run_id = store
        .runs()
        .start(&source.id, Trigger::Manual)
        .await
        .unwrap();
    assert!(!run_id.is_empty());

    let running = store.runs().recent(Some(&source.id), 10).await.unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].status, RunStatus::Running);
    assert_eq!(running[0].trigger, Trigger::Manual);

    store
        .runs()
        .finish(&run_id, RunStatus::Ok, 12, 5, None)
        .await
        .unwrap();

    let done = store.runs().recent(Some(&source.id), 10).await.unwrap();
    assert_eq!(done[0].status, RunStatus::Ok);
    assert_eq!(done[0].items_found, 12);
    assert_eq!(done[0].items_new, 5);
    assert!(done[0].finished_at.is_some());
}

#[tokio::test]
async fn item_flags_can_be_toggled_independently() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;
    let id = store
        .items()
        .insert(&item(&source, "fp-1", "One"))
        .await
        .unwrap()
        .unwrap();

    let read = store
        .items()
        .set_flags(&id, Some(true), None)
        .await
        .unwrap()
        .unwrap();
    assert!(read.read);
    assert!(!read.starred, "setting read must not touch starred");

    let starred = store
        .items()
        .set_flags(&id, None, Some(true))
        .await
        .unwrap()
        .unwrap();
    assert!(starred.read, "setting starred must not clear read");
    assert!(starred.starred);
}

#[tokio::test]
async fn scanning_visits_every_item_exactly_once() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;
    for i in 0..12 {
        store
            .items()
            .insert(&item(&source, &format!("fp-{i}"), &format!("Item {i}")))
            .await
            .unwrap();
    }

    // Page through the whole table and check we saw each item once — the
    // property `list` cannot promise, because its ordering has ties.
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = store.items().scan_after(after.as_ref(), 5).await.unwrap();
        if page.is_empty() {
            break;
        }
        let n = page.len();
        after = page.last().and_then(|i| i.id.clone());
        seen.extend(page.into_iter().map(|i| i.fingerprint));
        if n < 5 || after.is_none() {
            break;
        }
    }

    seen.sort();
    let mut unique = seen.clone();
    unique.dedup();
    assert_eq!(seen.len(), 12, "every item is visited");
    assert_eq!(unique.len(), 12, "and none is visited twice");
}

#[tokio::test]
async fn a_scan_does_not_skip_rows_when_the_table_changes_under_it() {
    // `rssa topic apply` walks the whole item table, and retention deletes from
    // it on a timer while that runs. Offset paging cannot survive that: `START
    // 5` means "skip the first five rows *as they are now*", so five rows
    // vanishing from behind the cursor silently skips the next five survivors.
    // The job then reports having scanned everything.
    //
    // Deletion is forced here rather than waited for: starred items are never
    // pruned, so starring everything outside the first page makes
    // `prune_before` delete exactly the rows already visited.
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;
    for i in 0..12 {
        store
            .items()
            .insert(&item(&source, &format!("fp-{i}"), &format!("Item {i}")))
            .await
            .unwrap();
    }

    let first = store.items().scan_after(None, 5).await.unwrap();
    assert_eq!(first.len(), 5);
    let cursor = first.last().and_then(|i| i.id.clone());
    let visited: Vec<String> = first.iter().map(|i| i.fingerprint.clone()).collect();

    for item in store.items().list(&ItemFilter::default()).await.unwrap() {
        if !visited.contains(&item.fingerprint) {
            let id = item.id.expect("a stored item has an id");
            store
                .items()
                .set_flags(&id, None, Some(true))
                .await
                .unwrap();
        }
    }
    let removed = store
        .items()
        .prune_before(chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(removed, 5, "exactly the rows behind the cursor are gone");

    let mut seen = visited.clone();
    let mut after = cursor;
    loop {
        let page = store.items().scan_after(after.as_ref(), 5).await.unwrap();
        if page.is_empty() {
            break;
        }
        let n = page.len();
        after = page.last().and_then(|i| i.id.clone());
        seen.extend(page.into_iter().map(|i| i.fingerprint));
        if n < 5 || after.is_none() {
            break;
        }
    }

    seen.sort();
    let mut unique = seen.clone();
    unique.dedup();
    assert_eq!(
        unique.len(),
        12,
        "every one of the twelve is accounted for: the five visited before the \
         delete, and all seven survivors. Rows disappearing from behind a \
         keyset cursor cannot move rows into or out of it — which is the whole \
         reason the cursor is a key and not a count. Saw: {seen:?}"
    );
    assert_eq!(seen.len(), unique.len(), "and none is visited twice");
}

#[tokio::test]
async fn pruning_brings_the_feeds_item_count_down_with_it() {
    // `item_count` is a cache of a count, and only `record_success` ever wrote
    // it — upwards. Retention deleted the rows and left the number, so a feed
    // with a 30-day window drifted upwards for ever: after a couple of months
    // `rssa feed list` and the TUI both showed roughly twice the items that
    // existed, and the per-domain totals, which sum this field, exceeded the
    // real item count the header meter computes.
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    for i in 0..6 {
        store
            .items()
            .insert(&item(&source, &format!("fp-{i}"), &format!("Item {i}")))
            .await
            .unwrap();
    }
    store
        .sources()
        .record_success(&source.id, 6, None)
        .await
        .unwrap();
    assert_eq!(
        store
            .sources()
            .get(&source.id)
            .await
            .unwrap()
            .unwrap()
            .item_count,
        6
    );

    let removed = store
        .items()
        .prune_before(chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(removed, 6);

    assert_eq!(
        store
            .sources()
            .get(&source.id)
            .await
            .unwrap()
            .unwrap()
            .item_count,
        0,
        "the count must follow the rows it counts"
    );
}

#[tokio::test]
async fn delete_cascade_returns_what_it_deleted() {
    // The API tells the scheduler and every attached client which feeds went,
    // and it has to be the list the transaction actually removed — not one read
    // beforehand, which would miss a feed created under the domain in between
    // and leave the scheduler firing at a row that no longer exists.
    //
    // This also pins where the ids sit in the response. They come from the
    // statement two from the end, because `atomic` appends `COMMIT;` after the
    // `RETURN` and both it and `BEGIN` take a slot; a statement added after the
    // `RETURN` would silently return nothing, and this is what would say so.
    let store = store().await;
    let a = a_source(&store, "https://example.com/a.xml").await;
    let b = a_source(&store, "https://example.com/b.xml").await;

    let removed = store.domains().delete_cascade(&a.domain).await.unwrap();

    assert_eq!(removed.len(), 2, "both feeds on the site: {removed:?}");
    assert!(removed.contains(&a.id) && removed.contains(&b.id));
    assert!(store.sources().get(&a.id).await.unwrap().is_none());
}

#[tokio::test]
async fn scanning_an_empty_table_terminates() {
    let store = store().await;
    assert!(store
        .items()
        .scan_after(None, 100)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn updating_the_config_replaces_it_instead_of_merging_into_it() {
    let store = store().await;
    store.domains().ensure(&key("example.com")).await.unwrap();

    let source = store
        .sources()
        .create(
            &fetchable("https://example.com/blog"),
            vec!["html".into()],
            vec![],
            None,
            table_config("html", "article_selector", "article.post"),
        )
        .await
        .unwrap();

    // Retargeting a source at its feed replaces the config; the html scraper's
    // stale selector must not be left behind for the plugin loader to find.
    let updated = store
        .sources()
        .update(
            &source.id,
            SourceUpdate {
                config: Some(table_config("feed", "timeout_ms", "5000")),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(
        updated.config["feed"]["timeout_ms"].as_str(),
        Some("5000"),
        "the new config is stored"
    );
    assert!(
        !updated.config.contains_key("html"),
        "the replaced config's keys are gone, not merged with the new ones"
    );

    // And an empty config clears it, rather than being a silent no-op.
    let cleared = store
        .sources()
        .update(
            &source.id,
            SourceUpdate {
                config: Some(BTreeMap::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        cleared.config.is_empty(),
        "an empty config clears the field"
    );

    // The other fields are still merged, not replaced.
    assert_eq!(cleared.downloaders, vec!["html"]);
    assert_eq!(cleared.url, source.url);
}

/// A one-key config table, the shape `[source.config.<section>]` takes in TOML.
fn table_config(section: &str, key: &str, value: &str) -> BTreeMap<String, toml::Value> {
    BTreeMap::from_iter([(
        section.to_string(),
        toml::Value::Table(toml::map::Map::from_iter([(
            key.to_string(),
            toml::Value::String(value.into()),
        )])),
    )])
}

#[tokio::test]
async fn an_enclosure_length_too_large_for_i64_keeps_the_other_media() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    // feed-rs passes `<enclosure length="...">` through verbatim, so a feed can
    // hand us any `u64`. One absurd value must not cost the item its other
    // enclosures.
    let huge = u64::MAX;
    let mut it = item(&source, "fp-media", "Podcast episode");
    it.media = vec![
        Media {
            url: "https://example.com/ep.mp3".into(),
            mime: Some("audio/mpeg".into()),
            length: Some(huge),
            kind: MediaKind::Audio,
        },
        Media {
            url: "https://example.com/cover.png".into(),
            mime: Some("image/png".into()),
            length: Some(4096),
            kind: MediaKind::Image,
        },
    ];
    let id = store.items().insert(&it).await.unwrap().unwrap();

    let read_back = store.items().get(&id).await.unwrap().unwrap();
    assert_eq!(
        read_back.media.len(),
        2,
        "an unrepresentable length must not empty the whole media array"
    );
    assert_eq!(read_back.media[1].length, Some(4096));
    assert_eq!(read_back.media[1].kind, MediaKind::Image);
    assert_eq!(
        read_back.media[0].length,
        Some(huge),
        "and the large length itself survives the round trip"
    );
}

#[tokio::test]
async fn pruning_counts_what_it_deleted_not_the_change_in_table_size() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/feed.xml").await;

    let old = chrono::Utc::now() - chrono::Duration::days(90);
    for i in 0..3 {
        let mut it = item(&source, &format!("old-{i}"), "Old");
        it.fetched_at = old;
        store.items().insert(&it).await.unwrap();
    }

    // The retention sweep shares a process with the ingest pipeline, so rows
    // land while it runs. The count it reports is about its own deletes and
    // must not be perturbed by them.
    let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
    let items = store.items();
    let (pruned, _) = tokio::join!(items.prune_before(cutoff), async {
        for i in 0..40 {
            let it = item(&source, &format!("fresh-{i}"), "Fresh");
            store.items().insert(&it).await.unwrap();
        }
    });

    assert_eq!(
        pruned.unwrap(),
        3,
        "three aged rows matched, so three is the answer whatever else was written"
    );
    assert_eq!(
        store.items().count().await.unwrap(),
        40,
        "and only the aged rows went"
    );
}

/// Paging over rows that tie must not repeat or lose any of them.
///
/// Ties are the normal case, not an edge one: `merge` stamps a whole batch with
/// one `Utc::now()`, and a feed that publishes no dates leaves `published_at`
/// NONE on every item, so a single poll can produce two hundred rows that
/// compare exactly equal under `ORDER BY published_at DESC, fetched_at DESC`.
/// Without a unique tiebreak SurrealDB's unstable sort permutes that block on
/// each execution, and page two returns rows page one already showed while
/// others are never returned at all.
///
/// This checks the property end to end; it is NOT the guard. Whether a given
/// run permutes the tied block is the sort implementation's business, and the
/// in-memory engine happens not to for sixty rows — so this test passes against
/// the broken query. The guard that actually fails on the defect is
/// `tests/offset_paging_needs_a_total_order.rs`, which reads the `ORDER BY`.
#[tokio::test]
async fn paging_over_tied_items_visits_each_exactly_once() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/tied.xml").await;

    // Every item identical in both sort keys: no dates, one instant.
    let at = chrono::Utc::now();
    const N: usize = 60;
    for i in 0..N {
        let mut it = item(&source, &format!("fp-{i}"), &format!("Story {i}"));
        it.published_at = None;
        it.fetched_at = at;
        store.items().insert(&it).await.unwrap();
    }

    // Page through, twice over, so a permutation between calls shows up.
    const PAGE: usize = 7;
    let mut seen: Vec<String> = Vec::new();
    let mut offset = 0;
    loop {
        let page = store
            .items()
            .list(&ItemFilter {
                limit: PAGE,
                offset,
                ..Default::default()
            })
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        seen.extend(page.iter().map(|i| i.fingerprint.clone()));
        offset += PAGE;
        assert!(offset < N * 4, "paging did not terminate");
    }

    let unique: std::collections::BTreeSet<&String> = seen.iter().collect();
    assert_eq!(
        unique.len(),
        seen.len(),
        "an item was returned on two pages: the order is not total, so the tied \
         block moves under the offset"
    );
    assert_eq!(
        unique.len(),
        N,
        "paging returned {} of {N} items — the rest are unreachable",
        unique.len()
    );
}

/// Tagging with a topic that does not exist must fail, not store a dangling id.
///
/// `docs/data-model.md` says an item never carries the id of a topic that is
/// not there, and nothing scrubs one afterwards. The API resolves the topic a
/// round trip before the write, which leaves room for a `DELETE /topics/{id}`
/// in between, so the existence check belongs in the same transaction as the
/// write.
#[tokio::test]
async fn tagging_with_a_topic_that_does_not_exist_is_refused() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/tags.xml").await;
    let id = store
        .items()
        .insert(&item(&source, "fp-tag", "Taggable"))
        .await
        .unwrap()
        .expect("a new item");

    let ghost = TopicId::new("ghost");
    let err = store.items().add_topic(&id, &ghost).await;
    assert!(
        err.is_err(),
        "tagging with a topic that was never created must be refused"
    );

    let fresh = store.items().get(&id).await.unwrap().expect("the item");
    assert!(
        fresh.topics.is_empty(),
        "the item must not carry a topic that does not exist: {:?}",
        fresh.topics
    );
}

/// Retention deletes old runs in batches, and keeps the recent ones.
///
/// It was one unbounded `DELETE`: fine on a routine sweep and one transaction
/// holding millions of rows the first time run retention is switched on, or
/// after an upgrade from a build without it. `retention` only logs a failure,
/// so the table would then never shrink at all.
#[tokio::test]
async fn pruning_runs_is_batched_and_keeps_what_is_recent() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/runs.xml").await;

    // Comfortably more than one batch, so the loop has to go round.
    for _ in 0..1200 {
        let run = store
            .runs()
            .start(&source.id, Trigger::Schedule)
            .await
            .expect("starting a run");
        store
            .runs()
            .finish(&run, RunStatus::Ok, 0, 0, None)
            .await
            .expect("closing the run");
    }

    // Everything above is older than this instant; everything below is newer.
    let cutoff = chrono::Utc::now();
    store
        .runs()
        .start(&source.id, Trigger::Manual)
        .await
        .expect("a run after the cutoff");

    store.runs().prune_before(cutoff).await.expect("the sweep");

    let left = store.runs().recent(Some(&source.id), 1000).await.unwrap();
    assert_eq!(
        left.len(),
        1,
        "every run before the cutoff must go, across as many batches as it \
         takes — one unbounded DELETE is what this replaced"
    );
    assert_eq!(
        left[0].trigger,
        Trigger::Manual,
        "and the one after it must stay"
    );
}

/// Sixteen concurrent writes to one source all land.
///
/// **A smoke test, not the guard.** It does not reproduce the write conflict
/// the retry exists for — the in-memory engine serialises these without
/// contending, as the probe for this test showed — so it would pass with the
/// retry removed. What bites is `repo::retrying`'s own unit test, which injects
/// the conflict. This one is kept for what it does prove: that the two writers
/// the API actually has do not corrupt each other.
#[tokio::test]
async fn concurrent_writes_to_one_source_all_land() {
    let store = store().await;
    let source = a_source(&store, "https://example.com/contended.xml").await;

    // Two writers on one row, the shape the API and the scheduler make.
    let rules = std::iter::repeat_n((), 8).enumerate().map(|(i, _)| {
        let store = store.clone();
        let id = source.id.clone();
        async move {
            store
                .sources()
                .set_extract_rules(
                    &id,
                    &[ExtractRule {
                        field: Some(ItemField::Title),
                        kind: RuleKind::Css,
                        value: format!("h{i}"),
                        rules: Vec::new(),
                    }],
                )
                .await
        }
    });
    let updates = std::iter::repeat_n((), 8).map(|_| {
        let store = store.clone();
        let id = source.id.clone();
        async move {
            store
                .sources()
                .update(
                    &id,
                    SourceUpdate {
                        schedules: Some(vec!["@hourly".into()]),
                        ..Default::default()
                    },
                )
                .await
        }
    });

    // Spawned, so they really are concurrent rather than merely interleaved.
    let mut set = tokio::task::JoinSet::new();
    for write in rules {
        set.spawn(write);
    }
    for write in updates {
        set.spawn(write);
    }

    while let Some(joined) = set.join_next().await {
        joined
            .expect("no writer panicked")
            .expect("a write that lost a race must be retried, not returned as a 500");
    }
}
