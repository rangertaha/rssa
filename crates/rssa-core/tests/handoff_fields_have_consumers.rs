//! Every field on a cross-crate hand-off struct must have a named consumer.
//!
//! This is the guard that would have caught `Fetched::title`, and did not exist
//! when it was needed. The sibling guard — `events_have_publishers.rs` — was
//! scoped to `Event` variants alone, so when the class was fixed there it
//! simply moved: `title` sits one line below `discovered` in the same
//! declaration, was produced by every downloader, asserted by two green tests,
//! and read by nobody. Two features that filtered on it therefore could not
//! work, and nothing failed.
//!
//! A source search cannot catch this the way it can for `Event`: `.title` and
//! `.url` appear on half the types in the codebase, so any grep-based check
//! passes vacuously. What does work is making the compiler ask the question.
//! Each test below destructures a struct EXHAUSTIVELY, so adding a field breaks
//! the build here, and whoever adds it has to write down where it is read —
//! or discover, while writing that line, that nothing reads it.
//!
//! These structs are the plugin boundary. Their fields are `pub` in a library
//! crate, so Rust's own dead-code analysis considers them used by definition
//! and will never help.


use rssa_core::bus::{DownloadError, DownloadResult};
use rssa_core::model::{DomainId, SourceId};
use rssa_core::plugin::{CacheHints, Fetched};

#[test]
fn every_fetched_field_is_consumed() {
    // Produced by downloaders, consumed by the merge task.
    let Fetched {
        // merge.rs — folded into the batch that goes down the pipeline.
        items: _,
        // merge.rs — `register_discovered` turns these into child sources.
        // This is what makes `rssa feed scan` do anything; it had no consumer
        // at all until that was noticed.
        discovered: _,
        // merge.rs — stored via `set_cache_hints`, so the next fetch is
        // conditional.
        cache: _,
        // merge.rs — decides whether the run is Unchanged.
        not_modified: _,
        // merge.rs — `adopt_title`, so a feed carries the name its publisher
        // gives it and `feed list -q` can match on it.
        title: _,
    } = Fetched::default();
}

#[test]
fn every_download_result_field_is_consumed() {
    let result = DownloadResult {
        run_id: uuid::Uuid::new_v4(),
        source: SourceId::new("s"),
        domain: DomainId::new("d"),
        downloader: "feed".into(),
        expected: 1,
        outcome: Err(DownloadError {
            message: String::new(),
            transient: true,
            cancelled: false,
        }),
    };

    let DownloadResult {
        // merge.rs — keys the pending map.
        run_id: _,
        // merge.rs — names the source the batch belongs to.
        source: _,
        // merge.rs — stamped onto every item. Carried on the message rather
        // than looked up, because a lookup meant a cache that went stale.
        domain: _,
        // merge.rs — recorded as provenance.
        downloader: _,
        // merge.rs — how many reports to wait for before the run completes.
        // Counting contributions instead left every unchanged feed's run open.
        expected: _,
        // merge.rs — items, or the error and its transience, which decides how
        // hard the bookkeeper backs the source off.
        outcome: _,
    } = result;
}

#[test]
fn every_download_error_field_is_consumed() {
    // Constructing `DownloadResult` above is not enough: it only proves the
    // fields exist. The error's own fields decide what happens to the source,
    // so they get their own exhaustive destructure.
    let DownloadError {
        // merge.rs → the run's `error`, shown by `rssa feed show` and the TUI.
        message: _,
        // bookkeeper.rs — a transient failure is retried soon; a permanent one
        // (robots.txt says no) backs the source off far harder.
        transient: _,
        // merge.rs — a fetch abandoned at shutdown is not a failure at all. The
        // run becomes `Skipped` and the backoff curve is left alone. Without
        // this, a systemd restart gave every feed mid-fetch a failure, and a
        // restart loop walked healthy sources up the curve.
        cancelled: _,
    } = DownloadError {
        message: String::new(),
        transient: true,
        cancelled: false,
    };
}

#[test]
fn every_cache_hint_field_is_consumed() {
    let CacheHints {
        // merge.rs → sources().set_cache_hints → If-None-Match on the next fetch.
        etag: _,
        // likewise → If-Modified-Since.
        last_modified: _,
    } = CacheHints::default();
}
