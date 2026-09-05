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
//!
//! ## What is covered
//!
//! `Fetched`, `DownloadResult`, `DownloadError`, `CacheHints`, `Batch`,
//! `BatchStats` and `FetchCtx`. The last two were added after an audit found the class alive in
//! both of them while this file claimed the boundary was covered: `BatchStats`
//! had three counters maintained by four stages and read by nothing, and
//! `FetchCtx::run_id` was handed to every downloader and used by none. **Add a
//! new hand-off struct here when you add one** — a guard that covers most of a
//! boundary reads exactly like one that covers all of it.

use rssa_core::bus::{DownloadError, DownloadResult};
use rssa_core::model::{DomainId, SourceId};
use rssa_core::plugin::{Batch, BatchStats, CacheHints, Fetched};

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
            fault: Default::default(),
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
        // merge.rs — `all_ours` folds this into `RunFinished.fault`, and the
        // bookkeeper charges only `Publisher` to the source. A downloader that
        // panics is ours; `transient` alone did not spare the source, so a
        // parser bug walked a healthy feed up the backoff curve.
        fault: _,
    } = DownloadError {
        message: String::new(),
        transient: true,
        cancelled: false,
        fault: Default::default(),
    };
}

#[test]
fn every_batch_field_is_consumed() {
    // `Batch` is what merge hands the pipeline and the pipeline hands the
    // exporters, and it is what third-party exporters receive. `partial_error`
    // was added here after a run where one downloader failed and another worked
    // reached the exporters as an unqualified success.
    let Batch {
        // pipeline.rs and export.rs — keys the run this batch belongs to.
        run_id: _,
        // export.rs — named on every event this batch produces.
        source: _,
        // the stage chain, then every exporter.
        items: _,
        // bookkeeper.rs via `RunFinished`, and the TUI's activity log.
        stats: _,
        // export.rs — folded into `RunFinished`'s `error` so a half-failed run
        // is not recorded as a clean one. Without a reader here the bookkeeper's
        // `record_success` blanked `last_error` and a feed whose RSS endpoint
        // had been removed looked healthy for ever.
        partial_error: _,
    } = Batch::new(uuid::Uuid::new_v4(), SourceId::new("s"), Vec::new());
}

#[test]
fn every_batch_stat_is_consumed() {
    // Maintained by the merge and by four separate stages, on a struct whose
    // doc comment says it is "surfaced in the TUI". Three of the five were not:
    // they were incremented diligently and read by nothing in the workspace.
    let BatchStats {
        // bookkeeper.rs → `runs().finish` → `items_found`.
        found: _,
        // plugin.rs `describe()` → the TUI activity log.
        merged: _,
        // likewise. Also accumulated in export.rs from the store's report.
        duplicates: _,
        // likewise.
        filtered: _,
        // bookkeeper.rs → `items_new`, and the backoff decision.
        stored: _,
    } = BatchStats::default();

    // `describe` is the reader for three of them, so it has to actually name
    // them. A version that quietly dropped one would leave this test green
    // while restoring the defect.
    let stats = BatchStats {
        found: 40,
        merged: 20,
        duplicates: 12,
        filtered: 5,
        stored: 3,
    };
    let line = stats.describe();
    for expected in ["40 found", "20 merged", "12 duplicate", "5 filtered"] {
        assert!(
            line.contains(expected),
            "`describe` is the only reader these counters have; \
             it must mention `{expected}`: {line}"
        );
    }
}

#[test]
fn every_fetch_context_field_is_consumed() {
    // The direction is inverted here: `FetchCtx` is what the engine HANDS a
    // downloader, not what it asks one to produce. An unread field is still a
    // lie, though — it advertises a capability the built-in downloaders do not
    // demonstrate, so nothing shows an author how it is meant to be used.
    //
    // Not constructed: `http` is a trait object and `cancel` a token, and
    // building either here would drag the plugin crate into `rssa-core`'s test.
    // The destructure is what matters, and it is checked below.
    fn _exhaustive(ctx: rssa_core::plugin::FetchCtx) {
        let rssa_core::plugin::FetchCtx {
            // Every downloader: the one client, so the user agent, body cap and
            // conditional-request handling are applied in one place.
            http: _,
            // downloaders/feed.rs — logged, so a downloader's own tracing can be
            // correlated with the run the engine opened.
            run_id: _,
            // download.rs `fetch_one` selects on it; downloaders that do long
            // work check it so a shutdown does not wait for them.
            cancel: _,
        } = ctx;
    }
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
