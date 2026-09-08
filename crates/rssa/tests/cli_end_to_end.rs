//! The `rssa` binary against a real `rssa server` process.
//!
//! Nothing else in the workspace runs either binary. `rssa-server`'s suite
//! calls `Server::bind` in-process and drives it with the typed client, so the
//! daemon's own startup path and the whole CLI — argument parsing, the HTTP
//! call, the rendering — were covered only by unit tests. That is where a
//! string of defects came from: verbs that silently ignored `--json`, an empty
//! filtered list that told a user with fifty thousand items to create their
//! first feed, a `--from` file that wiped a rule set. Every one was found by
//! reading the source, because no test typed the command.

mod daemon;

use daemon::Daemon;

#[test]
fn the_daemon_starts_from_a_config_file_and_answers_the_health_check() {
    let rssa = Daemon::start();

    // `rssa health` is documented as a container healthcheck: exit status is
    // the whole contract.
    let out = rssa.cli(&["health"]);
    assert!(out.ok, "health must exit 0 against a running daemon");
    assert!(out.stdout.contains("ok"), "and say so: {:?}", out.stdout);
}

#[test]
fn health_exits_non_zero_when_nothing_is_listening() {
    // Not against `rssa`'s daemon: port 1 has nobody on it. This is the half of
    // the contract a healthcheck actually depends on, and it is the reason the
    // command exists.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rssa"))
        .args(["health", "--server", "http://127.0.0.1:1"])
        .output()
        .expect("the rssa binary should run");

    assert!(
        !out.status.success(),
        "health must fail when the daemon is not there, or `docker healthcheck` \
         and every shell conditional using it are lying"
    );
}

#[test]
fn a_feed_is_tracked_listed_and_removed_through_the_binary() {
    let rssa = Daemon::start();

    let created = rssa.ok(&[
        "feed",
        "create",
        "https://example.com/feed.xml",
        "-s",
        "@hourly",
        "-d",
        "feed",
    ]);
    assert!(
        created.contains("example.com/feed.xml"),
        "creating must say what it tracked: {created:?}"
    );

    let listed = rssa.ok(&["feed", "list"]);
    assert!(
        listed.contains("example.com/feed.xml"),
        "the feed must appear in the list: {listed:?}"
    );

    // `--json` is a documented global flag, and four verbs used to ignore it.
    let json = rssa.ok(&["feed", "list", "--json"]);
    let feeds: serde_json::Value = serde_json::from_str(&json)
        .unwrap_or_else(|e| panic!("--json must print JSON, got {json:?}: {e}"));
    assert_eq!(feeds.as_array().map(|a| a.len()), Some(1));
    assert_eq!(feeds[0]["url"], "https://example.com/feed.xml");
    assert_eq!(feeds[0]["schedules"][0], "@hourly");

    // Addressable by URL, not only by id — this is what makes every other verb
    // usable from a shell.
    let runs = rssa.ok(&["feed", "runs", "https://example.com/feed.xml"]);
    assert!(
        !runs.is_empty(),
        "a feed with no runs yet must still say something"
    );

    rssa.ok(&["feed", "remove", "https://example.com/feed.xml", "-y"]);
    let after = rssa.ok(&["feed", "list"]);
    assert!(
        !after.contains("example.com/feed.xml"),
        "and it must be gone afterwards: {after:?}"
    );
}

#[test]
fn an_empty_filtered_list_does_not_claim_the_store_is_empty() {
    let rssa = Daemon::start();
    rssa.ok(&["feed", "create", "https://example.com/feed.xml"]);

    let filtered = rssa.ok(&["feed", "list", "--status", "error"]);
    assert!(
        !filtered.contains("Add one with"),
        "a filter that matches nothing must not tell someone with feeds to \
         create their first one: {filtered:?}"
    );
    assert!(
        filtered.to_lowercase().contains("match"),
        "it must blame the filter: {filtered:?}"
    );
}

#[test]
fn topics_are_created_described_renamed_and_removed() {
    let rssa = Daemon::start();

    rssa.ok(&["topic", "create", "sports", "-d", "matches and results"]);
    let listed = rssa.ok(&["topic", "list"]);
    assert!(listed.contains("sports"), "{listed:?}");
    assert!(
        listed.contains("matches and results"),
        "a topic's description is part of what it is: {listed:?}"
    );

    rssa.ok(&["topic", "rename", "sports", "athletics"]);
    let renamed = rssa.ok(&["topic", "list"]);
    assert!(renamed.contains("athletics"), "{renamed:?}");
    assert!(!renamed.contains("sports"), "{renamed:?}");

    // `--yes` is required: removing a topic untags every item carrying it, and
    // the CLI refuses to assume.
    let asked = rssa.cli(&["topic", "remove", "athletics"]);
    assert!(!asked.ok, "removing a topic must ask first");
    rssa.ok(&["topic", "remove", "athletics", "--yes"]);
    let gone = rssa.ok(&["topic", "list"]);
    assert!(!gone.contains("athletics"), "{gone:?}");
}

#[test]
fn extraction_rules_are_set_from_a_file_shown_and_cleared() {
    let rssa = Daemon::start();
    rssa.ok(&["feed", "create", "https://example.com/feed.xml"]);

    let rules = std::env::temp_dir().join(format!("rssa-rules-{}.toml", std::process::id()));
    std::fs::write(
        &rules,
        r#"
[[rules]]
type  = "css"
value = "article.post"

  [[rules.rules]]
  field = "title"
  type  = "css"
  value = "h1"
"#,
    )
    .expect("writing the rules file");

    rssa.ok(&[
        "feed",
        "rules",
        "https://example.com/feed.xml",
        "--from",
        rules.to_str().unwrap(),
    ]);

    let shown = rssa.ok(&["feed", "rules", "https://example.com/feed.xml"]);
    assert!(
        shown.contains("article.post") && shown.contains("title"),
        "the rules must be shown as field/type/value: {shown:?}"
    );

    // A file with no rules in it is refused rather than silently wiping the
    // set — deleting rules is `--clear`, said on purpose.
    let empty = std::env::temp_dir().join(format!("rssa-empty-{}.toml", std::process::id()));
    std::fs::write(&empty, "# nothing here\n").expect("writing the empty file");
    let refused = rssa.cli(&[
        "feed",
        "rules",
        "https://example.com/feed.xml",
        "--from",
        empty.to_str().unwrap(),
    ]);
    assert!(!refused.ok, "an empty rules file must be refused");
    assert!(
        refused.stderr.contains("--clear"),
        "and must say how to do it on purpose: {:?}",
        refused.stderr
    );

    rssa.ok(&["feed", "rules", "https://example.com/feed.xml", "--clear"]);
    let cleared = rssa.ok(&["feed", "rules", "https://example.com/feed.xml"]);
    assert!(
        !cleared.contains("article.post"),
        "and `--clear` must actually clear them: {cleared:?}"
    );

    std::fs::remove_file(&rules).ok();
    std::fs::remove_file(&empty).ok();
}

#[test]
fn a_disabled_downloader_is_refused_with_a_message_that_says_what_to_do() {
    let rssa = Daemon::start();

    // `jsonapi` is off in the shipped defaults. It used to be accepted here and
    // then run anyway, with its options silently dropped.
    let out = rssa.cli(&["feed", "create", "https://example.com/api", "-d", "jsonapi"]);
    assert!(!out.ok, "a disabled downloader must be refused");
    assert!(
        out.stderr.contains("enabled = true"),
        "and the message must say what to do about it: {:?}",
        out.stderr
    );
}

#[test]
fn the_plugin_list_reports_what_this_build_has() {
    let rssa = Daemon::start();

    let plugins = rssa.ok(&["plugin", "list"]);
    for expected in ["feed", "html", "normalize", "fingerprint", "dedupe"] {
        assert!(
            plugins.contains(expected),
            "`{expected}` must be listed: {plugins:?}"
        );
    }

    let json = rssa.ok(&["plugin", "list", "--json"]);
    let listed: serde_json::Value = serde_json::from_str(&json)
        .unwrap_or_else(|e| panic!("--json must print JSON, got {json:?}: {e}"));
    let feed = listed
        .as_array()
        .expect("an array")
        .iter()
        .find(|p| p["name"] == "feed")
        .expect("the feed downloader");
    assert_eq!(
        feed["enabled"], true,
        "and the whole record, not a projection: {feed}"
    );
}

/// A listing piped into `head` ends quietly.
///
/// Rust ignores `SIGPIPE` so a closed pipe surfaces as an error, and `println!`
/// panics on it — so `rssa plugin list | head` ended in "failed printing to
/// stdout: Broken pipe" and a backtrace, for a command that had done nothing
/// wrong. `| head`, `| less` and `| grep -q` are how anyone reads a listing.
///
/// **A smoke test, not the guard.** A pipeline only panics once a write meets
/// the closed pipe, and a short listing fits inside the 64 KiB pipe buffer
/// before the reader exits — so this passes with the fix removed. What bites is
/// `sigpipe_is_left_at_its_default` in `main.rs`, which reads the disposition
/// back. This one is kept because it is the shape a user actually types.
#[test]
fn a_listing_piped_into_head_does_not_panic() {
    let rssa = Daemon::start();
    for _ in 0..40 {
        rssa.ok(&["topic", "create", &format!("t{}", rand_suffix())]);
    }

    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "{} topic list --server http://{} | head -3",
            env!("CARGO_BIN_EXE_rssa"),
            rssa.addr
        ))
        .output()
        .expect("the shell should run");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
        "a closed pipe must not be a panic: {stderr}"
    );
    assert!(
        out.status.success(),
        "and the pipeline must succeed: {stderr}"
    );
}

/// A distinct name per topic, without pulling in a random-number crate.
fn rand_suffix() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    )
}
