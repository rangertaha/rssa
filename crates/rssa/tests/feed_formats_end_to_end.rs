//! Every feed format rssa claims to read, against the shapes the world
//! publishes.
//!
//! `config/feeds.master.toml` is the list: real, public news feeds chosen for
//! variety rather than popularity — RSS 2.0, RSS 1.0/RDF, Atom, JSON Feed, a
//! podcast with enclosures, and one that is not UTF-8. Each entry names a local
//! fixture in the same shape, and this file serves those fixtures over real
//! HTTP to a real daemon.
//!
//! # Why fixtures and not the live URLs
//!
//! A test suite that depends on the internet fails when a publisher has an
//! outage, and hammers other people's servers on every push. The live URLs are
//! checked by the `#[ignore]`d test at the bottom, run deliberately:
//!
//! ```text
//! cargo test -p rssa --test feed_formats_end_to_end -- --ignored --nocapture
//! ```
//!
//! When that disagrees with the fixtures, the fixture is what needs updating.
//! Keeping both is what makes the list honest without making CI fragile.

mod daemon;

use daemon::{eventually, Daemon, Origin};

/// One entry of the master list.
struct Feed {
    name: String,
    url: String,
    format: String,
    fixture: String,
}

/// The master list, parsed from the file that ships with the project.
fn master_list() -> Vec<Feed> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .join("config/feeds.master.toml");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()));
    let parsed: toml::Value = toml::from_str(&text).expect("the master list must be valid TOML");

    parsed["feeds"]
        .as_array()
        .expect("`feeds` must be an array of tables")
        .iter()
        .map(|f| Feed {
            name: f["name"].as_str().expect("a name").to_string(),
            url: f["url"].as_str().expect("a url").to_string(),
            format: f["format"].as_str().expect("a format").to_string(),
            fixture: f["fixture"].as_str().expect("a fixture").to_string(),
        })
        .collect()
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("expected JSON, got {text:?}: {e}"))
}

#[test]
fn the_master_list_is_complete_and_its_fixtures_exist() {
    let feeds = master_list();
    assert!(
        feeds.len() >= 8,
        "the list is the point of this file: {} entries",
        feeds.len()
    );

    // Every format rssa says it reads must be represented, or this suite is
    // testing the same shape ten times.
    let formats: std::collections::BTreeSet<&str> =
        feeds.iter().map(|f| f.format.as_str()).collect();
    for expected in ["rss2", "rdf", "atom", "json"] {
        assert!(
            formats.contains(expected),
            "no entry covers `{expected}`: {formats:?}"
        );
    }

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for feed in &feeds {
        assert!(
            dir.join(&feed.fixture).is_file(),
            "`{}` names a fixture that is not there: {}",
            feed.name,
            feed.fixture
        );
        assert!(
            feed.url.starts_with("http"),
            "`{}` must name a real feed: {}",
            feed.name,
            feed.url
        );
    }
}

/// Every feed on the list is fetched, parsed, and stored with usable fields.
///
/// One daemon, one origin, all of them at once — which is also the arrangement
/// that would show a format's parsing bleeding into another's.
#[test]
fn every_format_on_the_master_list_is_read_and_stored() {
    let origin = Origin::start();
    let rssa = Daemon::start();
    let feeds = master_list();

    for feed in &feeds {
        rssa.ok(&[
            "feed",
            "create",
            &origin.url(&format!("/fixtures/{}", feed.fixture)),
            "-d",
            "feed",
            "--now",
        ]);
    }

    eventually("every feed to be fetched", || {
        json(&rssa.ok(&["feed", "list", "--json"]))
            .as_array()
            .is_some_and(|list| list.iter().all(|f| f["last_run"].is_string()))
    });

    let listed = json(&rssa.ok(&["feed", "list", "--json"]));
    let listed = listed.as_array().expect("an array");

    let mut empty = Vec::new();
    for feed in &feeds {
        let url = origin.url(&format!("/fixtures/{}", feed.fixture));
        let stored = listed
            .iter()
            .find(|f| f["url"] == url)
            .unwrap_or_else(|| panic!("`{}` was not tracked", feed.name));

        if stored["item_count"].as_u64().unwrap_or(0) == 0 {
            empty.push(format!(
                "{} ({}): {}",
                feed.name,
                feed.format,
                stored["last_error"].as_str().unwrap_or("no error reported")
            ));
        }
    }

    assert!(
        empty.is_empty(),
        "these feeds were fetched and produced no items:\n  {}\n\n\
         Each is a shape a real publisher uses. A parser that silently reads \n\
         nothing is the failure this list exists to catch.",
        empty.join("\n  ")
    );
}

/// The fields a reader actually shows survive each format.
///
/// Counting items is not enough: a parser can produce the right number of items
/// with an empty title, no link, or a date it invented.
#[test]
fn each_format_yields_a_title_a_link_and_where_it_came_from() {
    let origin = Origin::start();
    let rssa = Daemon::start();

    for feed in master_list() {
        let url = origin.url(&format!("/fixtures/{}", feed.fixture));
        rssa.ok(&["feed", "create", &url, "-d", "feed", "--now"]);

        eventually(&format!("{} to be fetched", feed.name), || {
            json(&rssa.ok(&["item", "list", "--feed", &url, "--json"]))
                .as_array()
                .is_some_and(|items| !items.is_empty())
        });

        let items = json(&rssa.ok(&["item", "list", "--feed", &url, "--json"]));
        for item in items.as_array().expect("an array") {
            let title = item["title"].as_str().unwrap_or_default();
            assert!(
                !title.trim().is_empty(),
                "{} ({}) produced an item with no title: {item}",
                feed.name,
                feed.format
            );
            assert!(
                item["url"].as_str().is_some_and(|u| u.starts_with("http")),
                "{} ({}) produced an item with no usable link: {item}",
                feed.name,
                feed.format
            );
            assert!(
                item["fingerprint"].as_str().is_some_and(|f| !f.is_empty()),
                "{} ({}) produced an item with no identity, which cannot be \
                 deduplicated: {item}",
                feed.name,
                feed.format
            );
        }
    }
}

/// A feed that is not UTF-8 is read as what it says it is.
///
/// The Latin-1 entry on the list carries `charset=ISO-8859-1` and accented
/// characters. Decoding it wrongly loses a byte per character, and the damage
/// is permanent: `fingerprint` hashes the mojibake, so `dedupe` recognises the
/// corrupted item on every later poll and never replaces it.
///
/// **What this covers is the BYTES reaching the parser intact.** feed-rs does
/// its own encoding detection from the XML declaration, so the `feed`
/// downloader hands it `response.body` and never calls `HttpResponse::text()`
/// — disabling the charset logic in `text()` does not fail this test, and
/// saying otherwise would make it a comment with a runner. It caught a real
/// defect on the way in, in the test origin, which was re-encoding every byte
/// above 0x7F as UTF-8 before sending it; `MichÃ¨le` is what that looks like.
/// `text()`'s own charset handling is covered by the unit tests in
/// `rssa-core::plugin` and reached in production by the `html` scraper and the
/// `extract` stage.
#[test]
fn a_latin1_feed_keeps_its_accents() {
    let origin = Origin::start();
    let rssa = Daemon::start();
    let url = origin.url("/fixtures/latin1.rss.xml");

    rssa.ok(&["feed", "create", &url, "-d", "feed", "--now"]);
    eventually("the Latin-1 feed to be stored", || {
        json(&rssa.ok(&["item", "list", "--feed", &url, "--json"]))
            .as_array()
            .is_some_and(|items| !items.is_empty())
    });

    let items = json(&rssa.ok(&["item", "list", "--feed", &url, "--json"]));
    let title = items[0]["title"].as_str().expect("a title").to_string();
    assert!(
        title.contains("Michèle") && title.contains("café"),
        "the accents must survive: {title:?}"
    );
    assert!(
        !title.contains('\u{FFFD}'),
        "and none of them may become a replacement character: {title:?}"
    );
}

/// The master list against the real internet. Not run in CI.
///
/// `cargo test -p rssa --test feed_formats_end_to_end -- --ignored --nocapture`
///
/// It reports rather than asserts on individual feeds: a publisher having a bad
/// afternoon is not a defect in rssa, and a red suite that means "someone
/// else's server is down" trains people to ignore red suites. What it fails on
/// is EVERYTHING being unreachable, which means the fault is here.
#[test]
#[ignore = "hits the public internet; run deliberately"]
fn the_real_feeds_still_look_like_the_fixtures() {
    let rssa = Daemon::start();
    let feeds = master_list();

    for feed in &feeds {
        rssa.ok(&["feed", "create", &feed.url, "-d", "feed", "--now"]);
    }

    // Long enough for real servers on a real network.
    eventually("the live fetches to finish", || {
        json(&rssa.ok(&["feed", "list", "--json"]))
            .as_array()
            .is_some_and(|list| list.iter().all(|f| f["last_run"].is_string()))
    });

    let listed = json(&rssa.ok(&["feed", "list", "--json"]));
    let listed = listed.as_array().expect("an array");
    let mut worked = 0;

    for feed in &feeds {
        let stored = listed.iter().find(|f| f["url"] == feed.url);
        let items = stored
            .map(|f| f["item_count"].as_u64().unwrap_or(0))
            .unwrap_or(0);
        let error = stored.and_then(|f| f["last_error"].as_str()).unwrap_or("—");

        if items > 0 {
            worked += 1;
            println!("  ok       {:<40} {items} item(s)", feed.name);
        } else {
            println!("  NOTHING  {:<40} {error}", feed.name);
        }
    }

    assert!(
        worked > 0,
        "not one feed on the list produced an item. That is not the world's \
         fault — check the network, then check rssa."
    );
    println!(
        "\n{worked}/{} feeds on the master list are live.",
        feeds.len()
    );
}
