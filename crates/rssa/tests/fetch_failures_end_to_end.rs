//! What a poll does when the publisher does not cooperate.
//!
//! The happy path is covered in `fetch_end_to_end.rs`. This file is the other
//! half, and it is the half that decides whether rssa is a good citizen and an
//! honest reporter: a feed that 404s, a server that 500s, an unchanged feed
//! that should cost one 304, a `robots.txt` that says no, and — the case that
//! took a real defect to notice — one downloader failing while another is
//! merely unchanged.

mod daemon;

use daemon::{eventually, Daemon, Origin};

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("expected JSON, got {text:?}: {e}"))
}

fn feed(rssa: &Daemon, url: &str) -> serde_json::Value {
    let feeds = json(&rssa.ok(&["feed", "list", "--json"]));
    feeds
        .as_array()
        .expect("an array")
        .iter()
        .find(|f| f["url"] == url)
        .cloned()
        .unwrap_or_else(|| panic!("no feed for {url}: {feeds}"))
}

#[test]
fn a_feed_that_is_gone_is_recorded_as_failing_and_backed_off() {
    let origin = Origin::start();
    let rssa = Daemon::start();
    let url = origin.url("/missing.xml");

    rssa.ok(&["feed", "create", &url, "-d", "feed", "--now"]);

    eventually("the failure to be recorded", || {
        feed(&rssa, &url)["failure_count"].as_u64().unwrap_or(0) >= 1
    });

    let feed = feed(&rssa, &url);
    assert_eq!(
        feed["status"], "backoff",
        "a feed that 404s must be backed off, not polled at full rate: {feed}"
    );
    assert!(
        feed["last_error"]
            .as_str()
            .is_some_and(|e| e.contains("404")),
        "and must say what happened: {feed}"
    );
    assert!(
        feed["backoff_until"].is_string(),
        "with a time it will next be tried: {feed}"
    );

    // The run is on the record too, which is what `rssa feed runs` is for.
    let runs = rssa.ok(&["feed", "runs", &url]);
    assert!(
        runs.contains("failed") || runs.contains("FAILED"),
        "the run must be visible as failed: {runs:?}"
    );
}

#[test]
fn a_server_error_is_transient_and_a_404_is_not() {
    let origin = Origin::start();
    let rssa = Daemon::start();
    let transient = origin.url("/broken.xml");
    let permanent = origin.url("/missing.xml");

    rssa.ok(&["feed", "create", &transient, "-d", "feed", "--now"]);
    rssa.ok(&["feed", "create", &permanent, "-d", "feed", "--now"]);

    eventually("both failures to be recorded", || {
        feed(&rssa, &transient)["failure_count"]
            .as_u64()
            .unwrap_or(0)
            >= 1
            && feed(&rssa, &permanent)["failure_count"]
                .as_u64()
                .unwrap_or(0)
                >= 1
    });

    // A 500 might be over in a minute; a 404 will not be. The difference is
    // the whole point of the head start, and it shows in when each is retried.
    let soon = feed(&rssa, &transient)["backoff_until"]
        .as_str()
        .expect("a transient failure is still backed off")
        .to_string();
    let later = feed(&rssa, &permanent)["backoff_until"]
        .as_str()
        .expect("and so is a permanent one")
        .to_string();
    assert!(
        soon < later,
        "a 500 must be retried sooner than a 404: {soon} vs {later}"
    );
}

#[test]
fn an_unchanged_feed_costs_one_conditional_request() {
    let origin = Origin::start();
    let rssa = Daemon::start();
    let url = origin.url("/feed.xml");

    rssa.ok(&["feed", "create", &url, "-d", "feed", "--now"]);
    eventually("the first fetch to store its items", || {
        feed(&rssa, &url)["item_count"].as_u64().unwrap_or(0) == 2
    });

    // Poll again. The stored ETag goes out, the publisher answers 304, and
    // nothing new is stored.
    rssa.ok(&["feed", "fetch", &url]);
    eventually("the second fetch to be recorded", || {
        origin.hits_on("/feed.xml") >= 2
    });

    assert!(
        origin.saw_header("if-none-match"),
        "the second poll must be conditional — an unchanged feed is supposed \
         to cost one 304 and no body"
    );

    eventually("the run to close", || {
        !rssa.ok(&["feed", "runs", &url]).trim().is_empty()
    });
    let feed = feed(&rssa, &url);
    assert_eq!(
        feed["item_count"], 2,
        "and the second poll must store nothing new: {feed}"
    );
    assert_eq!(feed["status"], "ok", "{feed}");
}

#[test]
fn robots_txt_is_obeyed_and_the_refusal_is_visible() {
    // A publisher who forbids everything.
    let origin = Origin::with_robots("User-agent: *\nDisallow: /\n");
    let rssa = Daemon::start();
    let url = origin.url("/feed.xml");

    rssa.ok(&["feed", "create", &url, "-d", "feed", "--now"]);

    eventually("the refusal to be recorded", || {
        feed(&rssa, &url)["failure_count"].as_u64().unwrap_or(0) >= 1
    });

    assert_eq!(
        origin.hits_on("/feed.xml"),
        0,
        "the feed itself must never be fetched when robots.txt forbids it"
    );
    assert!(
        origin.hits_on("/robots.txt") >= 1,
        "and robots.txt must actually have been asked for"
    );

    let feed = feed(&rssa, &url);
    assert!(
        feed["last_error"]
            .as_str()
            .is_some_and(|e| e.to_lowercase().contains("robots")),
        "the operator must be able to see why nothing is arriving: {feed}"
    );
}

/// One downloader failing does not punish a feed another downloader is serving.
///
/// The case a real defect was hiding in: `-d feed -d html` where the publisher
/// has removed the feed and the page still works. On any poll where the page is
/// unchanged there are no new items and one error, and the run used to be
/// recorded `Failed` — so the source was backed off and the downloader that was
/// WORKING stopped being polled.
#[test]
fn a_dead_downloader_does_not_back_off_a_feed_another_one_serves() {
    let origin = Origin::start();
    // `jsonapi` is off by default and is the downloader that will fail here:
    // the page is HTML, and it wants JSON.
    let rssa = Daemon::with_config("[downloaders.jsonapi]\nenabled = true\n");

    // The site's front page: `feed` reads it without complaint and finds no
    // entries, `jsonapi` refuses it. So the poll ends with NO ITEMS AND ONE
    // ERROR — the same shape a publisher who has dropped their RSS endpoint
    // produces on every poll where the page has not changed.
    let url = origin.url("/");
    rssa.ok(&[
        "feed", "create", &url, "-d", "feed", "-d", "jsonapi", "--now",
    ]);

    eventually("the poll to be recorded", || {
        feed(&rssa, &url)["last_run"].is_string()
    });

    let feed = feed(&rssa, &url);
    assert_ne!(
        feed["status"], "backoff",
        "a poll where one downloader failed and another had nothing new must \
         not back the feed off — that stops the downloader that WORKS from \
         being polled at all: {feed}"
    );
    assert_eq!(
        feed["failure_count"], 0,
        "and must not be charged a failure: {feed}"
    );
    assert!(
        feed["last_error"]
            .as_str()
            .is_some_and(|e| e.contains("some downloaders failed")),
        "but the dead downloader must still be on the record, or nobody ever \
         learns half of every fetch is failing: {feed}"
    );
}
