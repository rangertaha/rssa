//! End-to-end tests.
//!
//! Each of these boots a real rssa server against an in-memory database, serves
//! real documents from a local origin, and drives everything through the real
//! HTTP client — the same path `rssa feed create` takes. Nothing is stubbed
//! except the clock-independent choice of when a fetch happens.

mod harness;

use harness::{eventually, Harness};
use rssa_client::{CreateFeed, ItemQuery, UpdateFeed};
use rssa_core::model::SourceStatus;

/// Track a feed and wait until its items have landed.
async fn tracked_feed(h: &Harness) -> rssa_client::Feed {
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .expect("the feed should be created");

    eventually("the feed's items to be stored", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| f.item_count == 2)
    })
    .await;

    h.client.feed(&feed.id).await.unwrap()
}

#[tokio::test]
async fn a_feed_is_fetched_and_its_items_stored() {
    let h = Harness::start().await;
    let feed = tracked_feed(&h).await;

    assert_eq!(feed.status, SourceStatus::Ok);
    assert_eq!(feed.item_count, 2);
    assert!(feed.last_run.is_some());
    assert!(
        feed.next_run.is_some(),
        "the scheduler records when it will run next"
    );
    assert!(feed.last_error.is_none());

    let items = h.client.items(&ItemQuery::default()).await.unwrap();
    assert_eq!(items.len(), 2);

    let btc = items
        .iter()
        .find(|i| i.title.contains("Bitcoin"))
        .expect("the first item");
    // The pipeline ran: the tracking parameter is gone, provenance is recorded,
    // and a fingerprint was computed.
    assert!(
        !btc.url.contains("utm_source"),
        "normalize should strip tracking: {}",
        btc.url
    );
    assert_eq!(btc.provenance, vec!["feed"]);
    assert!(!btc.fingerprint.is_empty());
}

#[tokio::test]
async fn several_schedules_are_stored_against_one_feed() {
    let h = Harness::start().await;
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into(), "@daily".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    // The README's `-s '@hourly' -s '@daily'`.
    assert_eq!(feed.schedules, vec!["@hourly", "@daily"]);
}

#[tokio::test]
async fn refetching_an_unchanged_feed_stores_nothing_new() {
    let h = Harness::start().await;
    let feed = tracked_feed(&h).await;
    let hits_before = h.origin.feed_hits();

    h.client.fetch_feed(&feed.id).await.unwrap();

    eventually("the second fetch to reach the origin", || async {
        h.origin.feed_hits() > hits_before
    })
    .await;

    // Give the run time to complete, then assert nothing was added.
    eventually("the second run to finish", || async {
        h.client
            .feed_runs(&feed.id, 5)
            .await
            .is_ok_and(|runs| runs.len() >= 2 && runs.iter().all(|r| r.finished_at.is_some()))
    })
    .await;

    let after = h.client.feed(&feed.id).await.unwrap();
    assert_eq!(
        after.item_count, 2,
        "every item on the second poll is a duplicate"
    );
    assert_eq!(
        h.client.items(&ItemQuery::default()).await.unwrap().len(),
        2
    );
}

#[tokio::test]
async fn every_run_is_recorded_and_closed() {
    let h = Harness::start().await;
    let feed = tracked_feed(&h).await;

    let runs = h.client.feed_runs(&feed.id, 10).await.unwrap();
    assert!(!runs.is_empty(), "the fetch should be recorded");

    let run = &runs[0];
    assert!(run.finished_at.is_some(), "a run must not be left open");
    assert_eq!(run.items_found, 2);
    assert_eq!(run.items_new, 2);
    assert!(run.error.is_none());
}

#[tokio::test]
async fn a_failing_feed_is_marked_and_backed_off() {
    let h = Harness::start().await;
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/broken"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    eventually("the failure to be recorded", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| matches!(f.status, SourceStatus::Error | SourceStatus::Backoff))
    })
    .await;

    let failed = h.client.feed(&feed.id).await.unwrap();
    assert!(failed.failure_count >= 1);
    assert!(
        failed.last_error.is_some(),
        "the reason should be kept for the user"
    );
    assert_eq!(failed.item_count, 0);

    // A failure must not stop the run being recorded.
    let runs = h.client.feed_runs(&feed.id, 5).await.unwrap();
    assert!(runs.iter().any(|r| r.error.is_some()));
}

#[tokio::test]
async fn scanning_a_domain_discovers_the_feeds_it_advertises() {
    let h = Harness::start().await;

    h.client
        .scan(&h.origin.url("/"), &["@hourly".to_string()])
        .await
        .unwrap();

    // The page is fetched with the html downloader, which reports the feeds in
    // its <link rel="alternate"> tags; those become child sources.
    eventually("the advertised feed to be registered", || async {
        h.client
            .feeds()
            .await
            .is_ok_and(|feeds| feeds.iter().any(|f| f.url.ends_with("/feed.xml")))
    })
    .await;

    let feeds = h.client.feeds().await.unwrap();
    let discovered = feeds.iter().find(|f| f.url.ends_with("/feed.xml")).unwrap();

    assert!(
        discovered.parent.is_some(),
        "a discovered URI hangs off the page it was found on"
    );
    assert_eq!(
        discovered.schedules,
        vec!["@hourly"],
        "and inherits its parent's schedule"
    );
}

#[tokio::test]
async fn one_uri_fetched_by_two_downloaders_merges_into_one_item_set() {
    let h = Harness::start().await;

    // The fan-out from the architecture diagram: both downloaders see the same
    // page, and their results converge before anything downstream.
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into(), "html".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    eventually("the merged run to finish", || async {
        h.client
            .feed_runs(&feed.id, 5)
            .await
            .is_ok_and(|runs| runs.iter().any(|r| r.finished_at.is_some()))
    })
    .await;

    let run = h.client.feed_runs(&feed.id, 5).await.unwrap().remove(0);
    // The feed parser finds no entries on an HTML page and the scraper finds
    // two, so the merge must have waited for both and emitted the scraper's.
    assert_eq!(run.items_found, 2, "the merge waits for every downloader");

    let after = h.client.feed(&feed.id).await.unwrap();
    assert_eq!(
        after.status,
        SourceStatus::Ok,
        "one silent downloader is not a failure"
    );
}

#[tokio::test]
async fn search_finds_items_and_topics_narrow_it() {
    let h = Harness::start().await;
    tracked_feed(&h).await;

    let hits = h.client.search("bitcoin", None, 10).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].item.title.contains("Bitcoin"));

    // A topic tags nothing until someone puts it on an item.
    h.client.create_topic("crypto", None).await.unwrap();
    assert!(h
        .client
        .search("bitcoin", Some("crypto"), 10)
        .await
        .unwrap()
        .is_empty());

    // An unknown topic is an error, not a silently unfiltered search.
    let err = h
        .client
        .search("bitcoin", Some("nonexistent"), 10)
        .await
        .unwrap_err();
    assert!(err.is_not_found(), "{err}");
}

#[tokio::test]
async fn a_topic_is_put_on_an_item_and_taken_off_again() {
    // Topics are labels a person applies. There is no rule engine and nothing
    // derives them, so this path — tag, search by it, untag — is the only way an
    // item ever carries one, and it is what the TUI's picker drives.
    let h = Harness::start().await;
    tracked_feed(&h).await;

    eventually("items to be stored", || async {
        h.client
            .items(&ItemQuery {
                limit: 10,
                ..Default::default()
            })
            .await
            .is_ok_and(|items| !items.is_empty())
    })
    .await;

    h.client
        .create_topic("crypto", Some("things about coins"))
        .await
        .unwrap();

    let item = h
        .client
        .items(&ItemQuery {
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap()
        .remove(0);
    let id = item.id.as_ref().unwrap().as_str().to_string();

    h.client.tag_item(&id, "crypto").await.unwrap();
    let tagged = h.client.item(&id).await.unwrap();
    assert_eq!(tagged.topics.len(), 1, "the item carries the topic");

    // Tagging again is not an error and does not duplicate the tag.
    h.client.tag_item(&id, "crypto").await.unwrap();
    assert_eq!(h.client.item(&id).await.unwrap().topics.len(), 1);

    // And the tag scopes a search.
    let scoped = h
        .client
        .items(&ItemQuery {
            topic: Some("crypto".into()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);

    h.client.untag_item(&id, "crypto").await.unwrap();
    assert!(h.client.item(&id).await.unwrap().topics.is_empty());
    // Untagging what is not there is also not an error.
    h.client.untag_item(&id, "crypto").await.unwrap();
}

#[tokio::test]
async fn a_topic_carries_a_description() {
    let h = Harness::start().await;

    let topic = h
        .client
        .create_topic("rust", Some("systems programming"))
        .await
        .unwrap();
    assert_eq!(topic.description.as_deref(), Some("systems programming"));

    let updated = h
        .client
        .describe_topic("rust", Some("the language"))
        .await
        .unwrap();
    assert_eq!(updated.description.as_deref(), Some("the language"));
    assert_eq!(updated.id, topic.id, "describing must not make a new topic");

    let cleared = h.client.describe_topic("rust", None).await.unwrap();
    assert!(cleared.description.is_none());
}

#[tokio::test]
async fn topics_can_be_renamed_without_losing_their_items() {
    let h = Harness::start().await;
    tracked_feed(&h).await;

    h.client.create_topic("crypto", None).await.unwrap();

    // Tag the stored item by hand, which is the only way an item gets a topic.
    let item = h
        .client
        .items(&ItemQuery {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.title.contains("Bitcoin"))
        .expect("the bitcoin item is stored");
    h.client
        .tag_item(item.id.as_ref().unwrap().as_str(), "crypto")
        .await
        .unwrap();

    h.client
        .rename_topic("crypto", "digital-assets")
        .await
        .unwrap();

    // The rename keeps the topic's id, so the tagged item follows it.
    let hits = h
        .client
        .search("bitcoin", Some("digital-assets"), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(h
        .client
        .search("bitcoin", Some("crypto"), 10)
        .await
        .is_err());
}

#[tokio::test]
async fn a_feed_can_be_disabled_and_re_enabled() {
    let h = Harness::start().await;
    let feed = tracked_feed(&h).await;

    let disabled = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!disabled.enabled);

    let enabled = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(enabled.enabled);
}

#[tokio::test]
async fn updating_schedules_replaces_the_whole_set() {
    let h = Harness::start().await;
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into(), "@daily".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    let updated = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                schedules: Some(vec!["@every 5m".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // `feed update <url> -s '@every 5m'` means "this feed is now every 5m".
    assert_eq!(updated.schedules, vec!["@every 5m"]);
    assert_eq!(
        updated.downloaders, feed.downloaders,
        "untouched fields survive"
    );
}

#[tokio::test]
async fn a_feed_is_addressable_by_its_url() {
    let h = Harness::start().await;
    let feed = tracked_feed(&h).await;
    let url = h.origin.url("/feed.xml");

    // This is what makes `rssa feed remove http://example.com/feed` work.
    let by_url = h.client.feed(&url).await.unwrap();
    assert_eq!(by_url.id, feed.id);

    h.client.remove_feed(&url).await.unwrap();
    assert!(h.client.feed(&url).await.is_err());

    // Its items go with it.
    assert!(h
        .client
        .items(&ItemQuery::default())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn tracking_the_same_url_twice_is_refused_with_a_useful_message() {
    let h = Harness::start().await;
    tracked_feed(&h).await;

    let err = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert!(err.to_string().contains("already tracked"), "{err}");
}

#[tokio::test]
async fn a_bad_schedule_is_rejected_when_it_is_typed_not_silently_later() {
    let h = Harness::start().await;

    let err = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@fortnightly".into()],
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert!(
        err.to_string().contains("fortnightly"),
        "the message should name the input: {err}"
    );
    assert!(
        h.client.feeds().await.unwrap().is_empty(),
        "nothing should have been created"
    );
}

#[tokio::test]
async fn an_unknown_downloader_is_rejected_and_lists_what_is_available() {
    let h = Harness::start().await;

    let err = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            downloaders: vec!["telepathy".into()],
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert!(err.to_string().contains("telepathy"), "{err}");
    assert!(
        err.to_string().contains("feed"),
        "it should list the real ones: {err}"
    );
}

#[tokio::test]
async fn items_can_be_marked_read_and_starred_independently() {
    let h = Harness::start().await;
    tracked_feed(&h).await;

    let items = h.client.items(&ItemQuery::default()).await.unwrap();
    let id = items[0].id.as_ref().unwrap().as_str().to_string();

    let read = h
        .client
        .set_item_flags(&id, Some(true), None)
        .await
        .unwrap();
    assert!(read.read && !read.starred);

    let starred = h
        .client
        .set_item_flags(&id, None, Some(true))
        .await
        .unwrap();
    assert!(
        starred.read && starred.starred,
        "setting one must not clear the other"
    );

    let unread_only = h
        .client
        .items(&ItemQuery {
            unread: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(unread_only.len(), 1, "the read item is filtered out");
}

#[tokio::test]
async fn an_item_can_be_fetched_by_id_rather_than_filtered_for() {
    // What `rssa item show` does. A list call can only narrow, so following an
    // id printed by a previous command needs a direct fetch.
    let h = Harness::start().await;
    tracked_feed(&h).await;

    let listed = h.client.items(&ItemQuery::default()).await.unwrap();
    let id = listed[0].id.as_ref().unwrap().as_str().to_string();

    let one = h.client.item(&id).await.unwrap();
    assert_eq!(one.url, listed[0].url);
    assert_eq!(one.title, listed[0].title);

    let missing = h.client.item("item:nope").await.unwrap_err();
    assert!(missing.is_not_found(), "{missing}");
}

#[tokio::test]
async fn removing_a_domain_takes_every_feed_beneath_it() {
    // What `rssa domain remove` does, and why it confirms first: this is a much
    // wider deletion than removing one feed.
    let h = Harness::start().await;
    let feed = tracked_feed(&h).await;

    let domains = h.client.domains().await.unwrap();
    let domain = domains
        .iter()
        .find(|d| d.id.as_str() == feed.domain)
        .expect("the feed's domain is recorded");

    h.client.remove_domain(&domain.host).await.unwrap();

    assert!(
        h.client.domains().await.unwrap().is_empty(),
        "the domain itself is gone"
    );
    assert!(
        h.client.feeds().await.unwrap().is_empty(),
        "and so is the feed that hung off it"
    );
}

#[tokio::test]
async fn the_registry_is_introspectable_over_the_api() {
    let h = Harness::start().await;
    let plugins = h.client.plugins().await.unwrap();

    for expected in [
        "feed",
        "html",
        "jsonapi",
        "normalize",
        "dedupe",
        "surrealdb",
    ] {
        assert!(
            plugins.iter().any(|p| p.name == expected),
            "missing `{expected}`"
        );
    }
    // The config decides what is on, and that is reported too.
    let surreal = plugins.iter().find(|p| p.name == "surrealdb").unwrap();
    assert!(surreal.enabled);
    let jsonapi = plugins.iter().find(|p| p.name == "jsonapi").unwrap();
    assert!(!jsonapi.enabled, "jsonapi is off by default");
}

#[tokio::test]
async fn stats_reflect_what_the_engine_has_done() {
    let h = Harness::start().await;
    tracked_feed(&h).await;

    let stats = h.client.stats().await.unwrap();
    assert_eq!(stats.sources_total, 1);
    assert_eq!(stats.items_total, 2);
    assert_eq!(stats.sources_failing, 0);
    assert_eq!(
        stats.fetches_limit, 4,
        "the configured concurrency is reported"
    );
}

#[tokio::test]
async fn a_permanently_broken_feed_backs_off_further_than_a_transient_one() {
    // `jsonapi` is off in the shipped defaults, so this test has to switch it
    // on. It did not have to before, because a disabled downloader ran anyway
    // — with its options silently dropped — which is the defect this fixture
    // was quietly relying on.
    let h = Harness::with_config(|config| {
        if let Some(section) = config.downloaders.get_mut("jsonapi") {
            section.enabled = true;
        }
    })
    .await;

    // Not a feed and never will be: a permanent failure.
    let permanent = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["jsonapi".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    eventually("the permanent failure to be recorded", || async {
        h.client
            .feed(&permanent.id)
            .await
            .is_ok_and(|f| f.failure_count >= 1)
    })
    .await;

    let feed = h.client.feed(&permanent.id).await.unwrap();
    assert_eq!(feed.status, SourceStatus::Backoff);

    assert_eq!(feed.failure_count, 1);

    // One failure, but the wait is already long: retrying an unparseable
    // document a minute later would achieve nothing. A transient failure at the
    // same count would be back in about a minute.
    let until = feed
        .backoff_until
        .expect("a backed-off feed says when it returns");
    let wait = until - chrono::Utc::now();
    assert!(
        wait > chrono::Duration::minutes(20),
        "a permanent failure should not be retried within minutes, got {wait}"
    );
}

#[tokio::test]
async fn a_backed_off_feed_is_not_fetched_on_schedule() {
    // The regression test for the bug this suite previously missed.
    //
    // The scheduler used to hold an `Arc<Source>` snapshotted when the API last
    // touched it. The bookkeeper — the only writer of `backoff_until` — has no
    // way to notify the scheduler, so the cached copy said "runnable" forever:
    // backoff was computed, persisted, and shown by `feed list`, while the feed
    // kept being fetched on schedule. The old unit test passed because it seeded
    // backoff into the snapshot by hand.
    //
    // This asserts the property that actually matters: once a feed is backed
    // off, the origin stops being asked.
    let h = Harness::start().await;

    // Fire every second so a scheduled run is guaranteed within the test.
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@every 1s".into()],
            downloaders: vec!["feed".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    eventually("the first fetch to land", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| f.item_count == 2)
    })
    .await;

    // Put it into a long backoff directly, as a run of failures would.
    h.store
        .sources()
        .record_failure(&rssa_core::model::SourceId::new(&feed.id), "forced")
        .await
        .unwrap();
    h.store
        .sources()
        .record_failure_backoff(
            &rssa_core::model::SourceId::new(&feed.id),
            chrono::Utc::now() + chrono::Duration::hours(6),
        )
        .await
        .unwrap();

    assert_eq!(
        h.client.feed(&feed.id).await.unwrap().status,
        SourceStatus::Backoff
    );

    // Let several `@every 1s` timers fire, then check the origin was left alone.
    let hits_before = h.origin.feed_hits();
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let hits_after = h.origin.feed_hits();

    assert_eq!(
        hits_after,
        hits_before,
        "a backed-off feed must not be fetched on schedule \
         ({} scheduled fetches slipped through)",
        hits_after - hits_before
    );
}

#[tokio::test]
async fn the_retention_sweep_actually_runs() {
    // This asserts the WIRING, not the sweep.
    //
    // `retention::run` was written, unit-tested and documented, and
    // `Engine::start` never spawned it — the module's only reference in the
    // whole workspace was its `pub mod` line. Its unit tests called `sweep()`
    // directly, so they passed while the feature did nothing in production and
    // the `run` table grew forever.
    //
    // A test that calls the function cannot see that. Only one that starts a
    // real engine and waits for the timer can.
    let h = Harness::with_config(|c| {
        c.retention.items = std::time::Duration::from_secs(60);
        c.retention.runs = std::time::Duration::from_secs(60);
        c.retention.interval = std::time::Duration::from_secs(1);
    })
    .await;

    let key =
        rssa_store::repo::DomainKey::of(&url::Url::parse("https://example.com/").unwrap()).unwrap();
    let domain = h.store.domains().ensure(&key).await.unwrap();
    let source = h
        .store
        .sources()
        .create(
            &rssa_core::model::FetchableUrl::parse("https://example.com/old.xml").unwrap(),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .unwrap();

    // An item well outside the retention window.
    let stale = rssa_core::model::Item {
        id: None,
        source: source.id.clone(),
        domain: domain.id.clone(),
        url: "https://example.com/ancient".into(),
        guid: None,
        fingerprint: "fp-ancient".into(),
        title: "Ancient".into(),
        summary: None,
        content: None,
        author: None,
        lang: None,
        published_at: None,
        fetched_at: chrono::Utc::now() - chrono::Duration::days(30),
        categories: vec![],
        topics: vec![],
        media: vec![],
        provenance: vec![],
        read: false,
        starred: false,
        extra: Default::default(),
    };
    let id = h.store.items().insert(&stale).await.unwrap().unwrap();
    assert!(h.store.items().get(&id).await.unwrap().is_some());

    eventually("the retention lane to sweep the aged item", || async {
        h.store.items().get(&id).await.unwrap().is_none()
    })
    .await;
}

#[tokio::test]
async fn a_configured_token_gates_the_api_but_not_the_health_check() {
    let token = "a-sufficiently-long-test-token";
    let h = Harness::with_config(|c| c.server.token = Some(token.into())).await;

    // No credential: refused.
    let anonymous = rssa_client::Client::new(h.client.server(), None).unwrap();
    assert!(
        anonymous.feeds().await.is_err(),
        "an unauthenticated request must not reach the API"
    );

    // Wrong credential: refused.
    let wrong = rssa_client::Client::new(h.client.server(), Some("wrong".into())).unwrap();
    assert!(wrong.feeds().await.is_err());

    // The right one works.
    let authorised = rssa_client::Client::new(h.client.server(), Some(token.into())).unwrap();
    authorised
        .feeds()
        .await
        .expect("the configured token must be accepted");

    // /healthz stays open, deliberately: a container healthcheck has no
    // credential, and it reveals nothing.
    assert!(
        anonymous.healthy().await,
        "the health endpoint must not require a token"
    );
}

#[tokio::test]
async fn a_blank_token_cannot_open_a_public_listener() {
    // The security regression test. `RSSA_SERVER__TOKEN=` from an unset shell
    // variable is `Some("")`, which used to satisfy the "is a token set?" check
    // while `Authorization: Bearer ` then authenticated from anywhere.
    use rssa_core::config::Config;

    for blank in ["", "   "] {
        let mut config = Config::default();
        config.server.listen = "0.0.0.0:8787".into();
        config.server.token = Some(blank.into());

        let err = config
            .validate()
            .expect_err("a blank token must not open a public listener");
        assert!(
            err.to_string().contains("unset or blank"),
            "the error should name the cause: {err}"
        );
    }
}

#[tokio::test]
async fn an_attached_event_stream_does_not_block_shutdown() {
    // The SSE handler had no cancellation, so `axum::serve` never returned:
    // hyper waits for live connections, and a BroadcastStream ends only when
    // its Sender drops — which it could not, because the Engine holding it was
    // owned by the router state hyper was waiting on. The 15s keep-alive held
    // the socket open indefinitely, so one attached TUI meant the process had
    // to be SIGKILLed. This asserts the server actually stops.
    use std::time::Duration;

    let origin = harness::Origin::start().await;

    let mut config = rssa_core::config::Config::default();
    config.server.listen = "127.0.0.1:0".into();
    config.database.url = "memory".into();
    config.scheduler.catch_up_on_start = false;
    config.validate().unwrap();

    let server = rssa_server::Server::bind(config, &std::env::temp_dir())
        .await
        .unwrap();
    let addr = server.local_addr().unwrap();

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(async move {
        server
            .serve(async {
                let _ = stop_rx.await;
            })
            .await
    });

    let client = rssa_client::Client::new(&format!("http://{addr}"), None).unwrap();
    for _ in 0..100 {
        if client.healthy().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Attach a live event stream and hold it open.
    let _events = client.events().await.expect("the event stream should open");
    tokio::time::sleep(Duration::from_millis(200)).await;

    stop_tx.send(()).ok();

    // With the bug, this future never resolves.
    tokio::time::timeout(Duration::from_secs(20), serving)
        .await
        .expect("the server must shut down with a client attached to /v1/events")
        .expect("the serve task must not panic")
        .expect("serving must end cleanly");

    drop(origin);
}

#[tokio::test]
async fn a_feed_and_a_scan_on_one_origin_share_one_domain() {
    // The regression test for the split-domain bug. The local origin listens on
    // an ephemeral port, so every URL here carries one — which is exactly the
    // case that used to produce two records: `rssa feed create` keyed the
    // domain on the bare host while `rssa feed scan` keyed it on `host:port`.
    // Per-domain totals then split across the two, and asking for either one by
    // name found only half the feeds.
    let h = Harness::start().await;
    let host = h.origin.addr.to_string();

    h.client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .expect("the feed should be created");

    h.client
        .scan(&h.origin.url("/"), &[])
        .await
        .expect("the scan should be accepted");

    let domains = h.client.domains().await.unwrap();
    let hosts: Vec<&str> = domains.iter().map(|d| d.host.as_str()).collect();
    assert_eq!(
        domains.len(),
        1,
        "one origin is one domain record, but got {hosts:?}"
    );
    assert_eq!(
        domains[0].host, host,
        "the port belongs in the key: {} and {host} are different origins",
        domains[0].host
    );
}

#[tokio::test]
async fn feeds_can_be_listed_by_domain_host() {
    // `rssa feed list --domain example.com` — the CLI declares that argument as
    // a HOST, and the API documents domains as addressable by host. The filter
    // used to pass the value through as a record id, so a host matched nothing
    // and the command reported an empty list for a domain that had feeds.
    let h = Harness::start().await;
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    let by_host = h
        .client
        .feeds_filtered(Some(&h.origin.addr.to_string()), None, None)
        .await
        .expect("a host must be an acceptable domain filter");
    assert_eq!(
        by_host.len(),
        1,
        "the feed under that host should be listed"
    );
    assert_eq!(by_host[0].id, feed.id);

    // The record id keeps working; this filter accepts either.
    let by_id = h
        .client
        .feeds_filtered(Some(&feed.domain), None, None)
        .await
        .unwrap();
    assert_eq!(by_id.len(), 1);
    assert_eq!(by_id[0].id, feed.id);

    // A host nobody tracks is a 404. "There is no such domain" and "that domain
    // has no feeds" are different answers, and an empty list said the wrong one.
    let err = h
        .client
        .feeds_filtered(Some("nowhere.example"), None, None)
        .await
        .expect_err("an unknown host must not be reported as an empty list");
    assert!(err.is_not_found(), "expected a 404, got: {err}");
}

#[tokio::test]
async fn disabling_a_domain_is_recorded_on_the_domain_itself() {
    // The endpoint used to disable the child feeds and then return the domain
    // record it had read *before* the change, so the response said
    // `enabled: true` immediately after the caller set it to false — and every
    // later `GET /api/v1/domains` repeated it, because nothing was ever written.
    let h = Harness::start().await;
    h.client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    let host = h.origin.addr.to_string();

    let updated = h.client.set_domain_enabled(&host, false).await.unwrap();
    assert!(
        !updated.enabled,
        "the response must describe the record as it now stands"
    );

    let listed = h.client.domains().await.unwrap();
    let stored = listed
        .iter()
        .find(|d| d.host == host)
        .expect("the domain should still be listed");
    assert!(!stored.enabled, "and the change must have been persisted");

    // The children go with it, which is the behaviour that already worked.
    let feeds = h.client.feeds().await.unwrap();
    assert!(
        feeds.iter().all(|f| !f.enabled),
        "disabling a domain disables everything under it"
    );

    // And it comes back on.
    let reenabled = h.client.set_domain_enabled(&host, true).await.unwrap();
    assert!(reenabled.enabled);
    assert!(h.client.domains().await.unwrap().iter().all(|d| d.enabled));
}

#[tokio::test]
async fn a_feed_adopts_the_title_its_publisher_reports() {
    // Every downloader reported `Fetched::title` and nothing read it, so a
    // source's title was only ever what a human typed — which is almost never,
    // because `feed create` takes a URL. Both the API's ?q= filter and the
    // TUI's F4 match on that title, so searching for a feed by its name found
    // nothing. This is the consumer that field never had.
    let h = Harness::start().await;

    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    // The fixture feed's <title> is "Example News".
    eventually("the feed to adopt its publisher's title", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| f.title.as_deref() == Some("Example News"))
    })
    .await;

    // Which is what makes the documented filter work.
    let found = h
        .client
        .feeds_filtered(None, None, Some("example news"))
        .await
        .unwrap();
    assert_eq!(found.len(), 1, "a feed should be findable by its title");
}

#[tokio::test]
async fn a_title_the_user_chose_is_not_overwritten_by_the_publisher() {
    let h = Harness::start().await;

    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    h.client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                title: Some(Some("My name for it".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    h.client.fetch_feed(&feed.id).await.unwrap();
    eventually("the fetch to complete", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| f.item_count == 2)
    })
    .await;

    assert_eq!(
        h.client.feed(&feed.id).await.unwrap().title.as_deref(),
        Some("My name for it"),
        "a publisher renaming their feed must not overwrite the user's name for it"
    );
}

#[tokio::test]
async fn a_run_in_flight_at_shutdown_is_not_left_open_forever() {
    // The bookkeeper is the only task that closes a `run` row, and it used to
    // stop alongside the lanes it records for — so the completions they publish
    // while draining reached a bus nobody was reading, and the rows stayed
    // `status = running, finished_at = NULL` permanently. A quiet-window guess
    // did not fix it either: an in-flight fetch is deliberately allowed to
    // finish, so the bus falls silent for seconds while a run is still coming.
    //
    // It now waits on a separate token that `serve` cancels only after the work
    // lanes have drained.
    use std::time::Duration;

    let origin = harness::Origin::start().await;

    let mut config = rssa_core::config::Config::default();
    config.server.listen = "127.0.0.1:0".into();
    // A file-backed database, so the rows survive the process we are stopping.
    let dir = std::env::temp_dir().join(format!("rssa-shutdown-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    config.database.url = format!("surrealkv://{}/db", dir.display());
    config.scheduler.catch_up_on_start = false;
    config.validate().unwrap();

    let server = rssa_server::Server::bind(config.clone(), &dir)
        .await
        .unwrap();
    let addr = server.local_addr().unwrap();
    let store = server.engine.store.clone();

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(async move {
        server
            .serve(async {
                let _ = stop_rx.await;
            })
            .await
    });

    let client = rssa_client::Client::new(&format!("http://{addr}"), None).unwrap();
    for _ in 0..100 {
        if client.healthy().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let feed = client
        .create_feed(&CreateFeed {
            // The slow route, so the fetch is genuinely still in flight when
            // the server is told to stop. Against the fast route everything
            // completes first and the test passes whether the fix is present
            // or not — which is worse than no test.
            url: origin.url("/slow-feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    // Stop while the fetch is still outstanding.
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop_tx.send(()).ok();

    tokio::time::timeout(Duration::from_secs(25), serving)
        .await
        .expect("the server must shut down")
        .expect("the serve task must not panic")
        .expect("serving must end cleanly");

    // Every run the daemon opened must have been closed before it stopped.
    let runs = store
        .runs()
        .recent(Some(&rssa_core::model::SourceId::new(&feed.id)), 20)
        .await
        .unwrap();

    let open: Vec<_> = runs
        .iter()
        .filter(|r| r.finished_at.is_none())
        .map(|r| r.id.clone())
        .collect();
    assert!(
        open.is_empty(),
        "{} run(s) left open after shutdown: {open:?}",
        open.len()
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn an_adopted_title_is_cleaned_and_bounded() {
    // A source takes the title its publisher reports, once, and keeps it. That
    // string went into the database verbatim: markup, newlines and any amount
    // of padding, rendered in every feed list from then on. One bad first fetch
    // named the source permanently, and nothing short of an API call would
    // change it back.
    let h = harness::Harness::start().await;

    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/rude-title.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    eventually("the feed to adopt a title", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| f.title.is_some())
    })
    .await;

    let title = h.client.feed(&feed.id).await.unwrap().title.unwrap();

    assert!(
        !title.contains('<') && !title.contains('>'),
        "a publisher's markup must not reach the feed list: {title:?}"
    );
    assert!(
        !title.contains('\n'),
        "a title is one line, whatever the publisher sent: {title:?}"
    );
    assert!(
        title.chars().count() <= 200,
        "an adopted title is bounded; this one was {} characters",
        title.chars().count()
    );
    assert!(
        title.starts_with("Shouty News"),
        "the cleaning must keep the actual name, and collapse the whitespace \
         inside it: {title:?}"
    );
}

#[tokio::test]
async fn the_api_sends_no_cross_origin_headers() {
    // The default deployment is loopback with no token, and `Config::validate`
    // calls that safe because a non-loopback listener refuses to start without
    // one. That reasoning holds only while a remote attacker cannot reach
    // 127.0.0.1 — and `CorsLayer::permissive()`, which sat outside the bearer
    // middleware, handed the reach to every web page the user had open. Any
    // site could read the whole item store, and preflight a DELETE that removed
    // a domain with every feed and item beneath it.
    //
    // Nothing rssa ships is a browser, so the correct number of CORS headers is
    // zero. A browser client would need an explicit origin allow-list.
    let h = harness::Harness::start().await;
    let http = reqwest::Client::new();

    let response = http
        .get(format!("{}/api/v1/feeds", h.base))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .expect("the API answers");

    assert!(response.status().is_success());
    for header in [
        "access-control-allow-origin",
        "access-control-allow-credentials",
    ] {
        assert!(
            response.headers().get(header).is_none(),
            "{header} must not be sent: it is what lets a page on another \
             origin read this response. Got {:?}",
            response.headers().get(header)
        );
    }

    // The preflight for a destructive verb must not be answered either.
    let preflight = http
        .request(reqwest::Method::OPTIONS, format!("{}/api/v1/feeds", h.base))
        .header("Origin", "https://evil.example")
        .header("Access-Control-Request-Method", "DELETE")
        .send()
        .await
        .expect("the API answers a preflight somehow");

    assert!(
        preflight
            .headers()
            .get("access-control-allow-methods")
            .is_none(),
        "a preflight must not be granted; that is what authorises the DELETE"
    );
}

#[tokio::test]
async fn a_disabled_feed_does_not_report_itself_healthy() {
    // Runnability depends on `enabled` and `status`; only `status` was ever
    // shown. Nothing writes `SourceStatus::Disabled` — the store's `update`
    // sets `enabled` and leaves `status` alone — so `rssa feed update --disable`
    // left the row reading `ok`, and both the CLI and the TUI painted the feed
    // green and healthy while it would never be fetched again. The `OFF` label
    // and its grey were unreachable code.
    let h = harness::Harness::start().await;

    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    h.client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Asserted on what the API actually returned, NOT on the result of
    // re-applying the fix to it. The first version of this test read
    // `display_status(disabled.enabled, disabled.status)` and so passed for any
    // value of `status` whatsoever — a test that applies the fix before
    // checking it cannot detect the fix being absent, which is how the API went
    // on emitting the raw column while this test stayed green.
    let disabled = h.client.feed(&feed.id).await.unwrap();
    assert!(!disabled.enabled);
    assert_eq!(
        disabled.status,
        rssa_core::model::SourceStatus::Disabled,
        "a feed that will never be fetched must not be reported as healthy"
    );

    // ...and the filter agrees with the body, or `--status disabled` lists
    // nothing while `--status ok` lists a feed the CLI then prints as OFF.
    let listed = h
        .client
        .feeds_filtered(None, Some("disabled"), None)
        .await
        .unwrap();
    assert!(
        listed.iter().any(|f| f.id == feed.id),
        "`--status disabled` must find the feed that is disabled"
    );

    // Re-enabling restores whatever the feed's real state was.
    h.client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let back = h.client.feed(&feed.id).await.unwrap();
    assert_ne!(
        back.status,
        rssa_core::model::SourceStatus::Disabled,
        "and turning it back on must not leave it looking off"
    );
}

#[tokio::test]
async fn a_feed_added_to_a_disabled_domain_starts_disabled() {
    // `domain.enabled` is documented as the site-wide switch, and it was
    // applied to children only at the instant it was set. `Sources::create`
    // hardcoded `enabled = true` and used the `&Domain` it was handed for
    // nothing but its id, so adding a feed to a site the operator had turned
    // off produced a live feed — and rssa went back to talking to a publisher
    // it had been told not to talk to, while `GET /api/v1/domains` went on
    // reporting the domain off. Discovery under a disabled origin did the same,
    // one child at a time.
    let h = harness::Harness::start().await;

    let first = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    let domain = h
        .client
        .domains()
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.id.as_str() == first.domain)
        .expect("the feed's domain");

    h.client
        .set_domain_enabled(domain.id.as_str(), false)
        .await
        .expect("the site-wide switch");

    let added = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/slow-feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    assert!(
        !added.enabled,
        "a feed under a disabled domain must not be live: the operator turned \
         this site off"
    );
}

#[tokio::test]
async fn disabling_a_failing_feed_clears_it_from_the_failure_counters() {
    // The operator's remedy for a broken feed is to switch it off. That used to
    // leave the dashboard permanently red: `sources_failing` and `error_rate`
    // read the stored column, which for a disabled feed keeps whatever it had
    // — and since a disabled feed is never fetched again, nothing can ever
    // clear it. The feed's own row said OFF while the meter above it said one
    // source failing, for ever.
    let h = harness::Harness::start().await;

    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/broken"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            fetch_now: true,
            ..Default::default()
        })
        .await
        .unwrap();

    eventually("the feed to fail", || async {
        h.client
            .stats()
            .await
            .is_ok_and(|m| m.sources_failing + m.sources_backoff > 0)
    })
    .await;

    h.client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let stats = h.client.stats().await.unwrap();
    assert_eq!(
        stats.sources_failing + stats.sources_backoff,
        0,
        "a feed that has been switched off is not failing; it is off"
    );
    assert_eq!(
        stats.error_rate, 0.0,
        "and it must not hold the error rate up for ever"
    );
}

#[tokio::test]
async fn deleting_a_domain_takes_all_of_it_or_none_of_it() {
    // The handler used to delete each feed in a loop of independent
    // transactions and then the domain. A conflict on the eleventh of twenty —
    // which is what a delete contending with the ingest pipeline gets — aborted
    // with a 500 after ten feeds and everything they had ever produced were
    // already gone, and the caller read "an error", which sounds like "nothing
    // happened".
    let h = harness::Harness::start().await;

    for path in ["/feed.xml", "/slow-feed.xml", "/rude-title.xml"] {
        h.client
            .create_feed(&CreateFeed {
                url: h.origin.url(path),
                schedules: vec!["@hourly".into()],
                downloaders: vec!["feed".into()],
                ..Default::default()
            })
            .await
            .unwrap();
    }

    let domain = h.client.domains().await.unwrap().pop().expect("one domain");
    let before = h.client.feeds().await.unwrap().len();
    assert_eq!(before, 3);

    h.client.remove_domain(domain.id.as_str()).await.unwrap();

    assert!(
        h.client.feeds().await.unwrap().is_empty(),
        "every feed under the site goes with it"
    );
    assert!(
        h.client
            .domains()
            .await
            .unwrap()
            .iter()
            .all(|d| d.id != domain.id),
        "and the domain itself"
    );
}

#[tokio::test]
async fn a_feed_cannot_be_parented_to_something_that_does_not_exist() {
    // Every other identifier this endpoint takes is resolved; `parent` was
    // written straight into a `record<source>` link, which the schema types but
    // does not check. The API returned 200 with a reference that a GET on the
    // same id then 404s on.
    let h = harness::Harness::start().await;

    let err = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            parent: Some("does-not-exist".into()),
            ..Default::default()
        })
        .await
        .expect_err("a parent that is not there is not a parent");

    let message = err.to_string();
    assert!(
        message.contains("does-not-exist"),
        "the error must name what could not be found: {message}"
    );
}

#[tokio::test]
async fn the_event_stream_ends_when_the_server_goes_away() {
    // The client used to discard transport errors from the body, so the stream
    // never returned `None`: a dead connection was indistinguishable from a
    // quiet one and nothing ever reconnected. Worse, once a read timeout fires
    // reqwest returns the same error on every poll, so discarding it span at
    // 100% CPU inside one `poll_next`.
    //
    // Ending the stream is what lets the TUI notice and reopen it.
    use futures::StreamExt;
    use std::time::Duration;

    let h = harness::Harness::start().await;
    let mut events = h.client.events().await.expect("the stream opens");

    // Stop the server under it.
    h.shutdown();

    let ended = tokio::time::timeout(Duration::from_secs(20), async {
        while events.next().await.is_some() {}
    })
    .await;

    assert!(
        ended.is_ok(),
        "the stream must end when the connection does, rather than hanging or \
         spinning: the reconnect depends on seeing `None`"
    );
}

/// A source's extraction rules decide what its items' fields say.
///
/// The whole feature end to end: the feed puts the headline and the byline
/// inside the HTML of its `<description>` and its own `<title>` is a
/// pipe-joined site/section/headline, so every field a reader sees is wrong
/// until the source says where the values really are. Nesting matters here for
/// the reason it exists — a bare `h1` finds the promo box.
#[tokio::test]
async fn a_sources_extraction_rules_decide_what_its_items_say() {
    use rssa_core::model::{ExtractRule, ItemField, RuleKind};

    let h = Harness::start().await;
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/html-fields.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            fetch_now: false,
            ..Default::default()
        })
        .await
        .unwrap();

    let rules = vec![ExtractRule {
        field: None,
        kind: RuleKind::Css,
        value: "div.article".into(),
        rules: vec![
            ExtractRule {
                field: Some(ItemField::Title),
                kind: RuleKind::Css,
                value: "h1".into(),
                rules: Vec::new(),
            },
            ExtractRule {
                field: Some(ItemField::Author),
                kind: RuleKind::Css,
                value: "p.byline".into(),
                rules: Vec::new(),
            },
        ],
    }];

    let updated = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                extract_rules: Some(rules),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.extract_rules.len(), 1, "the rules are stored");
    assert_eq!(
        updated.schedules, feed.schedules,
        "untouched fields survive"
    );

    h.client.fetch_feed(&feed.id).await.unwrap();
    eventually("the item to be stored", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| f.item_count == 1)
    })
    .await;

    let items = h
        .client
        .items(&ItemQuery {
            feed: Some(feed.id.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let item = items.first().expect("one item");

    assert_eq!(
        item.title, "Ada writes a compiler",
        "the title came from inside the article, not from the feed's own \
         `Example News | World | …`"
    );
    assert_eq!(
        item.author.as_deref(),
        Some("Ada Lovelace"),
        "a field the feed never sent at all"
    );
}

/// A rule the server cannot compile is refused when it is typed.
///
/// The stage skips what it cannot compile, so a stored-but-invalid rule looks
/// exactly like a rule that is merely wrong — an afternoon on a selector that
/// was never going to run. The check is the `fields` stage's own, so it cannot
/// disagree with what happens at fetch time.
#[tokio::test]
async fn an_extraction_rule_that_cannot_compile_is_refused() {
    use rssa_core::model::{ExtractRule, ItemField, RuleKind};

    let h = Harness::start().await;
    let feed = tracked_feed(&h).await;

    let bad = |rule: ExtractRule| {
        let id = feed.id.clone();
        let client = h.client.clone();
        async move {
            client
                .update_feed(
                    &id,
                    &UpdateFeed {
                        extract_rules: Some(vec![rule]),
                        ..Default::default()
                    },
                )
                .await
                .expect_err("the rule must be refused")
                .to_string()
        }
    };

    let err = bad(ExtractRule {
        field: Some(ItemField::Title),
        kind: RuleKind::Regex,
        value: "(unclosed".into(),
        rules: Vec::new(),
    })
    .await;
    assert!(
        err.contains("regex"),
        "the message must say what is wrong: {err}"
    );

    // Neither a field to assign nor children to run: storable, and incapable of
    // ever doing anything.
    let err = bad(ExtractRule {
        field: None,
        kind: RuleKind::Css,
        value: "h1".into(),
        rules: Vec::new(),
    })
    .await;
    assert!(err.contains("nothing"), "the message must say why: {err}");

    let unchanged = h.client.feed(&feed.id).await.unwrap();
    assert!(
        unchanged.extract_rules.is_empty(),
        "a refused set must not be half applied"
    );
}

/// A title the user set can be taken off again.
///
/// `PATCH {"title": null}` used to return 200 having ignored the field: a plain
/// `Option<String>` cannot say the difference between "sent null" and "not
/// sent". `{"title": ""}` was no escape either — it stored an empty title, and
/// `adopt_title` refuses to replace a title that is `Some`, so the feed stayed
/// permanently unnamed and unfindable by `?q=`.
#[tokio::test]
async fn a_title_can_be_cleared_and_the_publishers_adopted_again() {
    let h = Harness::start().await;
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    let named = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                title: Some(Some("My name for it".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(named.title.as_deref(), Some("My name for it"));

    let cleared = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                title: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        cleared.title, None,
        "an explicit null must remove the title, not be ignored"
    );

    // And the publisher's title is adopted on the next fetch, which is what
    // clearing it is for.
    h.client.fetch_feed(&feed.id).await.unwrap();
    eventually("the publisher's title to be adopted", || async {
        h.client
            .feed(&feed.id)
            .await
            .is_ok_and(|f| f.title.is_some())
    })
    .await;
}

/// A feed's per-plugin config can be read back, and changed.
///
/// `PATCH` replaces `config` whole, so a caller that cannot read it can neither
/// see what is stored nor confirm what landed — and `UpdateFeed` had no
/// `config` field at all, so the documented PATCH was reachable only with
/// `curl`.
#[tokio::test]
async fn a_feeds_config_is_readable_and_replaceable() {
    let h = Harness::start().await;
    let mut config = std::collections::BTreeMap::new();
    config.insert(
        "feed".to_string(),
        toml::Value::Table(toml::map::Map::from_iter([(
            "timeout_ms".to_string(),
            toml::Value::Integer(5000),
        )])),
    );

    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            config: config.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        feed.config, config,
        "what was stored must come back: write-only state is state nobody can \
         safely edit"
    );

    let replaced = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                config: Some(Default::default()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        replaced.config.is_empty(),
        "an empty map clears the config, as `docs/api.md` says: {:?}",
        replaced.config
    );
}

/// A scan of a non-http URL is refused, whichever door it comes in by.
///
/// `POST /domains/{id}/scan` with an explicit `url` parsed it directly instead
/// of through `scan_url`, so it skipped the scheme check the other two doors
/// apply: an `ftp://` source was created with a 200 and then failed on every
/// poll for ever, backing itself off.
#[tokio::test]
async fn a_scan_of_a_non_http_url_is_refused_by_every_door() {
    let h = Harness::start().await;

    // Through the body's `url`, which is the door the typed client does not
    // use and the one that skipped the check. `docs/api.md` documents it.
    let response = reqwest::Client::new()
        .post(format!("{}/api/v1/domains/example.com/scan", h.base))
        .json(&serde_json::json!({ "url": "ftp://example.com/pub" }))
        .send()
        .await
        .expect("the request should reach the server");
    assert_eq!(
        response.status(),
        400,
        "an ftp URL is a 400 through every door, not a source that can never \
         be fetched"
    );

    // And by the door that always checked, so this test fails if the check
    // moves rather than merely if it is skipped.
    let err = h
        .client
        .scan("ftp://example.com/pub", &[])
        .await
        .expect_err("a non-http URL must be refused");
    assert!(
        err.to_string().contains("http(s)"),
        "the message must say what is wrong: {err}"
    );

    assert!(
        h.client.feeds().await.unwrap().is_empty(),
        "and nothing must have been created"
    );
}

/// Creating a feed tells everyone watching, as updating and deleting do.
///
/// A feed added from one terminal used to take up to thirty seconds to appear
/// in a TUI attached in another, while a delete of the same feed removed the
/// row at once. The engine's own discovery path published this event; the API
/// was the only creator that was silent.
#[tokio::test]
async fn creating_a_feed_is_announced_on_the_event_stream() {
    use futures::StreamExt;

    let h = Harness::start().await;
    let mut events = h.client.events().await.expect("the event stream");

    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["feed".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    let announced = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = events.next().await {
            if let rssa_core::bus::Event::SourceDiscovered { source, .. } = event {
                if source.0 == feed.id {
                    return true;
                }
            }
        }
        false
    })
    .await
    .expect("an event must arrive");

    assert!(announced, "the new feed must be announced");
}

/// A downloader the configuration switched off does not run, and cannot be
/// attached to a feed.
///
/// `enabled = false` used to mean only "drop this plugin's options": the engine
/// built its downloader-config map from the enabled sections, and a name
/// missing from that map fell through to an empty config. So `jsonapi` — off in
/// the shipped defaults, with its documented `items_path` and API key sitting
/// beneath it — ran on `rssa feed create … -d jsonapi` without the mapping or
/// the key, and the 401 that came back was charged to the publisher on every
/// poll. Switching `html` off likewise kept scraping, with the operator's
/// selectors discarded.
#[tokio::test]
async fn a_disabled_downloader_cannot_be_attached_and_does_not_run() {
    let h = Harness::start().await;

    // `jsonapi` is disabled in the shipped defaults.
    let err = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            downloaders: vec!["jsonapi".into()],
            ..Default::default()
        })
        .await
        .expect_err("a disabled downloader must not be attachable");
    assert!(
        err.to_string().contains("switched off"),
        "and the message must say what to do about it: {err}"
    );

    // An enabled one is fine, and inference never picks a disabled one either.
    let feed = h
        .client
        .create_feed(&CreateFeed {
            url: h.origin.url("/feed.xml"),
            schedules: vec!["@hourly".into()],
            ..Default::default()
        })
        .await
        .expect("inference must find an enabled downloader");
    assert!(
        !feed.downloaders.iter().any(|d| d == "jsonapi"),
        "inference must not pick a downloader the operator switched off: {:?}",
        feed.downloaders
    );

    // And the same refusal on update.
    let err = h
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                downloaders: Some(vec!["jsonapi".into()]),
                ..Default::default()
            },
        )
        .await
        .expect_err("a disabled downloader must not be attachable by update either");
    assert!(err.to_string().contains("switched off"), "{err}");
}

/// Switching a downloader off must not punish the feeds that already use it.
///
/// The refusal was `Error::config`, and `DownloadError::from` charged every
/// error to the publisher — so an operator disabling `html` gave each of their
/// existing `html` feeds a failure, an `error` status and an exponential
/// backoff saturating at six hours, recorded against the publisher's URL. That
/// is the exact failure disabling was added to prevent, reproduced by the fix
/// for it. A configuration fault is ours.
#[tokio::test]
async fn disabling_a_downloader_does_not_back_off_the_feeds_that_use_it() {
    let h = Harness::with_config(|config| {
        if let Some(section) = config.downloaders.get_mut("feed") {
            section.enabled = false;
        }
    })
    .await;

    // Created directly in the store: the API would refuse it now, which is the
    // point — this is a row that predates the operator's edit.
    let source = h
        .store
        .sources()
        .create(
            &rssa_core::model::FetchableUrl::parse(&h.origin.url("/feed.xml")).unwrap(),
            vec!["feed".into()],
            vec!["@hourly".into()],
            None,
            Default::default(),
        )
        .await
        .expect("a source");

    h.client.fetch_feed(&source.id.0).await.unwrap();

    // Wait for the run to be recorded, then check what it cost the source.
    eventually("the run to be recorded", || async {
        h.client
            .feed_runs(&source.id.0, 5)
            .await
            .is_ok_and(|runs| !runs.is_empty())
    })
    .await;

    let feed = h.client.feed(&source.id.0).await.unwrap();
    assert_eq!(
        feed.failure_count, 0,
        "the publisher did nothing wrong: {:?}",
        feed.last_error
    );
    assert!(
        feed.backoff_until.is_none(),
        "and must not be backed off for an edit to config.toml"
    );
}

/// Scanning is refused when the downloader it uses is switched off.
///
/// The scan handler hard-codes `html` and so walked straight past the check the
/// feed endpoints apply, creating a source that could never be fetched.
#[tokio::test]
async fn scanning_is_refused_when_its_downloader_is_off() {
    let h = Harness::with_config(|config| {
        if let Some(section) = config.downloaders.get_mut("html") {
            section.enabled = false;
        }
    })
    .await;

    let err = h
        .client
        .scan(&h.origin.url("/"), &[])
        .await
        .expect_err("scanning must be refused when `html` is off");
    assert!(
        err.to_string().contains("html"),
        "and must name the downloader: {err}"
    );

    assert!(
        h.client.feeds().await.unwrap().is_empty(),
        "nothing must have been created"
    );
    assert!(
        h.client.domains().await.unwrap().is_empty(),
        "not even the domain — the check used to sit below `Domains::ensure`, \
         which is a real insert, so a refused scan left a site behind with no \
         feeds under it"
    );
}
