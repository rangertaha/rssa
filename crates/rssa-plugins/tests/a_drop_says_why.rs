//! A stage that removes events says which stage and why.
//!
//! # The bug this is written against, in its own words
//!
//! `only = ["en"]` normalised to `["eng"]`, and was compared against a BBC
//! article whose language is `en-GB`. Every article from every BBC feed was
//! dropped. The run reported:
//!
//! ```text
//! 40 found, 40 filtered
//! ```
//!
//! which reads as a filter doing its job, and did so for as long as nobody
//! thought to check. There was no other signal: the run was `Ok`, the URI
//! stayed healthy, and the feed simply produced nothing.
//!
//! The same line now reads:
//!
//! ```text
//! 40 found, 40 filtered (language: language not in ["eng"])
//! ```
//!
//! `en-GB` beside `not in ["eng"]` is a sentence the bug is visible in. That is
//! the whole of what this buys, and it is why the reason names the CONFIGURED
//! value rather than just the rule.

use rssa_core::model::{DomainId, Event, UriId};
use rssa_core::plugin::{Batch, PipeCtx, Stage};
use rssa_plugins::stages::language::{Language, LanguageOptions};

fn ctx() -> PipeCtx {
    PipeCtx {
        http: rssa_plugins::http::build(&rssa_core::config::HttpConfig::default())
            .expect("a client"),
        cancel: tokio_util::sync::CancellationToken::new(),
    }
}

/// Articles as the BBC's feed produces them: BCP-47, with a region.
fn british(n: usize) -> Vec<Event> {
    (0..n)
        .map(|i| {
            let mut e = Event::new(UriId::new("u"), DomainId::new("d"), chrono::Utc::now());
            e.title = format!("Story {i}");
            e.url = format!("https://bbc.co.uk/news/{i}");
            e.set_text("lang", "en-GB");
            e
        })
        .collect()
}

fn batch(events: Vec<Event>) -> Batch {
    Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new("u"),
        domain: DomainId::new("d"),
        events,
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    }
}

#[tokio::test]
async fn a_filtered_batch_reports_the_configured_value_it_was_filtered_against() {
    // `fr` so the articles really are dropped — the point is what the run SAYS
    // about it, not whether `en-GB` matches `en` (which it now does).
    let stage = Language::new(LanguageOptions {
        only: vec!["fr".into()],
        ..Default::default()
    });

    let out = stage
        .process(&ctx(), batch(british(40)))
        .await
        .expect("the stage runs");

    assert!(out.events.is_empty(), "all forty were dropped");
    assert_eq!(out.stats.filtered, 40);

    let dropped = out.stats.dropped.first().expect("a reason was recorded");
    assert_eq!(dropped.stage, "language");
    assert_eq!(dropped.count, 40);
    assert!(
        dropped.reason.contains("fra"),
        "the reason must name the CONFIGURED value, so an operator knows what \
         to change: {}",
        dropped.reason
    );

    let line = out.stats.describe();
    assert!(
        line.contains("40 filtered") && line.contains("language"),
        "the run's own summary carries it, because that is what the TUI \
         renders and what `RunFinished` already sends: {line}"
    );
}

#[tokio::test]
async fn a_stage_that_dropped_nothing_says_nothing() {
    // "0 dropped" on every poll of every healthy feed is noise, and noise is
    // what made the real signal invisible in the first place.
    let stage = Language::new(LanguageOptions {
        only: vec!["en".into()],
        ..Default::default()
    });

    let out = stage
        .process(&ctx(), batch(british(5)))
        .await
        .expect("the stage runs");

    assert_eq!(out.events.len(), 5, "`en` keeps `en-GB`");
    assert!(out.stats.dropped.is_empty());
    assert_eq!(
        out.stats.describe(),
        "0 found",
        "nothing dropped, nothing said"
    );
}

#[test]
fn the_count_cannot_drift_from_the_removal() {
    // `record_drops` takes the length BEFORE, so a caller cannot report a
    // number it did not actually drop — the shape that lets a counter and the
    // thing it counts come apart.
    let mut b = batch(british(10));
    let before = b.events.len();
    b.events.truncate(3);
    b.record_drops("somewhere", "a reason", before);

    assert_eq!(b.stats.filtered, 7);
    assert_eq!(b.stats.dropped[0].count, 7);
    assert_eq!(
        b.stats.dropped[0].describe(),
        "somewhere dropped 7: a reason"
    );
}
