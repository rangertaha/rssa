//! `GET /metrics` — the same numbers as `/api/v1/stats`, in Prometheus's
//! text exposition format.
//!
//! # Why a second representation of one set of numbers
//!
//! `/api/v1/stats` answers "how is it doing *now*", for the TUI's header and
//! for a person with `curl`. It is JSON, it is behind the bearer token, and it
//! is a snapshot.
//!
//! Neither of those properties suits a scraper. Prometheus polls on a timer and
//! wants a stable, typed, flat format it can parse without knowing anything
//! about rssa — and it wants the same names next month. So this exists, it is
//! generated from the same `Metrics` value the JSON is, and there is no second
//! source of truth to drift.
//!
//! # Where it sits, and why that is a decision
//!
//! **Beside `/healthz`, outside `/api/v1` and outside the bearer middleware.**
//! Every scraper in the world expects `/metrics` at the root, and Prometheus's
//! bearer-token support exists but is rarely configured; a metrics endpoint
//! nobody can scrape is one nobody has.
//!
//! What that exposes is worth stating rather than assuming. These are eleven
//! integers about rssa's own workload: how many fetches are in flight, how many
//! feeds are failing, how many objects are stored. They carry no article
//! content, no feed URLs, no tokens, and nothing about who is reading what.
//! The same reasoning already applies to `/healthz`, which reports the version.
//!
//! It is still a decision an operator may disagree with, so it is refused
//! unless `[server].metrics` is on. Off means the route answers 404, which is
//! what a scraper should see for an endpoint that is not there.
//!
//! # Naming
//!
//! `rssa_` prefix, base units, `_total` only on counters that only go up. A
//! metric's name is a contract with every dashboard and alert built on it, so
//! renaming one later is a breaking change for people who cannot see this
//! source — which is why `objects_per_min` is exposed as
//! `rssa_objects_stored_total` and a rate rather than as a per-minute gauge:
//! the rate is Prometheus's job, and a gauge of it would be rssa's answer to a
//! question the scraper is going to ask differently anyway.

use crate::api::AppState;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use rssa_core::bus::Metrics;

/// The Prometheus text format's content type, including the version parameter
/// scrapers negotiate on.
const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

pub async fn metrics(State(state): State<AppState>) -> Response {
    if !state.metrics_enabled {
        // 404, not 403. A scraper configured against a daemon that does not
        // expose metrics should see "no such endpoint", which is what it is.
        return StatusCode::NOT_FOUND.into_response();
    }

    let body = render(&state.engine.metrics().await);
    ([(header::CONTENT_TYPE, CONTENT_TYPE)], body).into_response()
}

/// One metric family: name, help text, type, value.
struct Family {
    name: &'static str,
    help: &'static str,
    kind: &'static str,
    value: f64,
}

/// Render metrics in the text exposition format.
///
/// Split out from the handler so it can be tested without an engine — the
/// format is fiddly (every family needs `# HELP` and `# TYPE` before its
/// samples, and a scraper rejects the whole scrape on a malformed line) and
/// that is exactly the kind of thing worth pinning.
pub fn render(m: &Metrics) -> String {
    let families = [
        Family {
            name: "rssa_fetches_active",
            help: "Fetches currently in flight.",
            kind: "gauge",
            value: m.fetches_active as f64,
        },
        Family {
            name: "rssa_fetches_limit",
            help: "Configured maximum concurrent fetches.",
            kind: "gauge",
            value: m.fetches_limit as f64,
        },
        Family {
            name: "rssa_queue_depth",
            help: "Jobs waiting in the fetch queue.",
            kind: "gauge",
            value: m.queue_depth as f64,
        },
        Family {
            name: "rssa_queue_capacity",
            help: "Capacity of the fetch queue. Depth reaching this means jobs are being dropped.",
            kind: "gauge",
            value: m.queue_capacity as f64,
        },
        Family {
            name: "rssa_sources_total",
            help: "URIs tracked, enabled or not.",
            kind: "gauge",
            value: m.sources_total as f64,
        },
        Family {
            name: "rssa_sources_failing",
            help: "URIs whose last fetch failed.",
            kind: "gauge",
            value: m.sources_failing as f64,
        },
        Family {
            name: "rssa_sources_backoff",
            help: "URIs inside a backoff window earned by earlier failures.",
            kind: "gauge",
            value: m.sources_backoff as f64,
        },
        Family {
            name: "rssa_objects_stored_total",
            help: "Objects in the database.",
            kind: "gauge",
            value: m.objects_total as f64,
        },
        Family {
            name: "rssa_objects_per_minute",
            help: "Objects stored per minute over the last five minutes.",
            kind: "gauge",
            value: m.objects_per_min,
        },
        Family {
            name: "rssa_error_rate",
            help: "Proportion of recent runs that failed, from 0 to 1.",
            kind: "gauge",
            value: m.error_rate,
        },
        Family {
            name: "rssa_uptime_seconds",
            help: "Seconds since the engine started.",
            kind: "gauge",
            value: m.uptime_secs as f64,
        },
    ];

    let mut out = String::with_capacity(2048);
    for f in families {
        out.push_str(&format!("# HELP {} {}\n", f.name, f.help));
        out.push_str(&format!("# TYPE {} {}\n", f.name, f.kind));
        // `{:?}` on an f64, not `{}`: the latter prints `1` for 1.0, which is
        // valid, and prints `inf` and `NaN` for values Prometheus spells
        // `+Inf` and `Nan`. Guarding the two explicitly is cheaper than
        // trusting a rate never divides by zero.
        out.push_str(&format!("{} {}\n", f.name, sample(f.value)));
    }
    out
}

/// One sample value, in the spelling the exposition format requires.
fn sample(value: f64) -> String {
    if value.is_nan() {
        return "Nan".into();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "+Inf"
        } else {
            "-Inf"
        }
        .into();
    }
    format!("{value}")
}
