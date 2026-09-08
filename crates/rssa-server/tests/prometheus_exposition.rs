//! The `/metrics` body is one a scraper will actually accept.
//!
//! # Why this is worth a test
//!
//! Prometheus's text format is unforgiving in a specific way: a malformed line
//! **fails the whole scrape**, not that sample. So a single missing `# TYPE`,
//! or a value printed as `inf` where the format says `+Inf`, silently takes
//! every metric off the dashboard — and the daemon is perfectly healthy, still
//! answering `/api/v1/stats` correctly, with nothing in its log.
//!
//! Metric names are also a contract with every dashboard and alert built on
//! them, and rssa cannot see those. Renaming one is a breaking change for
//! people with no way to notice until an alert stops firing, so the names are
//! pinned here deliberately rather than left to whatever the struct's fields
//! happen to be called.

use rssa_core::bus::Metrics;
use rssa_server::api::metrics::render;

fn sample() -> Metrics {
    Metrics {
        fetches_active: 3,
        fetches_limit: 8,
        queue_depth: 12,
        queue_capacity: 256,
        objects_per_min: 41.5,
        error_rate: 0.25,
        sources_total: 2000,
        sources_failing: 4,
        sources_backoff: 2,
        objects_total: 918_273,
        uptime_secs: 86_400,
    }
}

#[test]
fn every_family_carries_its_help_and_type_before_its_sample() {
    let body = render(&sample());
    let lines: Vec<&str> = body.lines().collect();

    let mut families = 0;
    for (at, line) in lines.iter().enumerate() {
        if line.starts_with('#') {
            continue;
        }
        let name = line.split_whitespace().next().expect("a sample has a name");
        families += 1;

        assert!(
            lines[..at]
                .iter()
                .any(|l| l.starts_with(&format!("# HELP {name} "))),
            "`{name}` has no HELP line before it"
        );
        assert!(
            lines[..at]
                .iter()
                .any(|l| l.starts_with(&format!("# TYPE {name} "))),
            "`{name}` has no TYPE line before it. A scraper rejects the ENTIRE \
             scrape on a malformed family, so one missing line takes every \
             metric off the dashboard while the daemon stays perfectly healthy."
        );
    }

    assert!(
        families >= 10,
        "only {families} samples were rendered; the exposition is nearly empty \
         and this test would pass against almost anything"
    );
}

#[test]
fn the_names_are_the_ones_dashboards_were_built_against() {
    let body = render(&sample());

    // Pinned deliberately. These names are a contract with alerts and
    // dashboards rssa cannot see; a rename is a breaking change nobody notices
    // until something stops firing.
    for name in [
        "rssa_fetches_active",
        "rssa_fetches_limit",
        "rssa_queue_depth",
        "rssa_queue_capacity",
        "rssa_sources_total",
        "rssa_sources_failing",
        "rssa_sources_backoff",
        "rssa_objects_stored_total",
        "rssa_objects_per_minute",
        "rssa_error_rate",
        "rssa_uptime_seconds",
    ] {
        assert!(
            body.contains(&format!("\n{name} ")) || body.starts_with(&format!("{name} ")),
            "`{name}` is gone from the exposition. If it was renamed, that is a \
             breaking change for every dashboard built on it — say so in the \
             release notes rather than only here.\n\n{body}"
        );
    }
}

#[test]
fn the_values_are_the_ones_that_were_measured() {
    let body = render(&sample());
    assert!(body.contains("\nrssa_fetches_active 3\n"));
    assert!(body.contains("\nrssa_sources_total 2000\n"));
    assert!(
        body.contains("\nrssa_objects_per_minute 41.5\n"),
        "a fractional rate must survive as a fraction; printing it as an \
         integer would understate throughput and never look wrong:\n\n{body}"
    );
    assert!(body.contains("\nrssa_error_rate 0.25\n"));
}

#[test]
fn a_rate_that_divided_by_zero_does_not_poison_the_whole_scrape() {
    // `error_rate` and `objects_per_min` are quotients. Rust prints these as
    // `NaN` and `inf`; the exposition format spells them `Nan` and `+Inf`, and
    // a scraper rejects the whole body over either — so an idle daemon with no
    // runs yet would take every metric down.
    let mut m = sample();
    m.error_rate = f64::NAN;
    m.objects_per_min = f64::INFINITY;

    let body = render(&m);
    assert!(body.contains("\nrssa_error_rate Nan\n"), "got:\n{body}");
    assert!(
        body.contains("\nrssa_objects_per_minute +Inf\n"),
        "got:\n{body}"
    );
    assert!(
        !body.contains("NaN") && !body.contains(" inf"),
        "Rust's spellings are not the format's, and a scraper rejects the \
         ENTIRE body over one of them:\n\n{body}"
    );
}

#[test]
fn nothing_about_what_is_being_read_leaks_into_the_exposition() {
    // The route sits outside the bearer middleware, so this is the boundary
    // that decides what an unauthenticated scraper learns. It must stay a
    // description of rssa's own workload: no feed URLs, no titles, no tokens.
    let body = render(&sample());
    for forbidden in ["http://", "https://", "token", "Bearer", "@"] {
        assert!(
            !body.contains(forbidden),
            "`{forbidden}` appears in the exposition, which is served without \
             authentication:\n\n{body}"
        );
    }
}
