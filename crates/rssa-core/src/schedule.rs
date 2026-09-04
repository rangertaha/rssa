//! Schedule expressions.
//!
//! A source carries a *list* of these — `-s '@hourly' -s '@daily'` on the CLI
//! becomes two entries, and the scheduler heaps one timer per (source,
//! schedule) pair. Supported forms:
//!
//! | Form | Example | Meaning |
//! |---|---|---|
//! | cron, 5 or 6 fields | `*/15 * * * *` | standard cron; 6 fields adds leading seconds |
//! | macro | `@hourly` | as in crontab(5) |
//! | interval | `@every 90s` | fixed period from the last fire |

use crate::error::{Error, Result};
use chrono::{DateTime, Utc};
use croner::Cron;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// A parsed schedule expression.
#[derive(Debug, Clone)]
pub enum Schedule {
    Cron { expr: String, cron: Box<Cron> },
    Every { expr: String, period: Duration },
}

impl Schedule {
    /// Parse a cron expression, an `@macro`, or `@every <duration>`.
    pub fn parse(expr: &str) -> Result<Self> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Err(Error::Schedule {
                expr: expr.to_string(),
                reason: "empty schedule".into(),
            });
        }

        if let Some(rest) = trimmed.strip_prefix('@') {
            let lower = rest.to_ascii_lowercase();
            if let Some(dur) = lower.strip_prefix("every") {
                let dur = dur.trim();
                if dur.is_empty() {
                    return Err(Error::Schedule {
                        expr: expr.to_string(),
                        reason: "`@every` needs a duration, e.g. `@every 15m`".into(),
                    });
                }
                let period = humantime::parse_duration(dur).map_err(|e| Error::Schedule {
                    expr: expr.to_string(),
                    reason: format!("bad duration `{dur}`: {e}"),
                })?;
                if period.is_zero() {
                    return Err(Error::Schedule {
                        expr: expr.to_string(),
                        reason: "interval must be greater than zero".into(),
                    });
                }
                return Ok(Schedule::Every {
                    expr: trimmed.to_string(),
                    period,
                });
            }

            // crontab(5) macros, expanded to plain cron.
            let cron_expr = match lower.as_str() {
                "yearly" | "annually" => "0 0 1 1 *",
                "monthly" => "0 0 1 * *",
                "weekly" => "0 0 * * 0",
                "daily" | "midnight" => "0 0 * * *",
                "hourly" => "0 * * * *",
                other => {
                    return Err(Error::Schedule {
                        expr: expr.to_string(),
                        reason: format!("unknown macro `@{other}`"),
                    })
                }
            };
            return Self::cron(trimmed, cron_expr);
        }

        Self::cron(trimmed, trimmed)
    }

    fn cron(label: &str, pattern: &str) -> Result<Self> {
        let cron = Cron::from_str(pattern).map_err(|e| Error::Schedule {
            expr: label.to_string(),
            reason: e.to_string(),
        })?;
        Ok(Schedule::Cron {
            expr: label.to_string(),
            cron: Box::new(cron),
        })
    }

    /// The expression as the user wrote it — what the CLI and TUI display.
    pub fn expr(&self) -> &str {
        match self {
            Schedule::Cron { expr, .. } | Schedule::Every { expr, .. } => expr,
        }
    }

    /// The next fire time strictly after `after`.
    ///
    /// Returns `None` for a cron expression with no future match (`0 0 30 2 *`).
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Schedule::Cron { cron, .. } => cron.find_next_occurrence(&after, false).ok(),
            Schedule::Every { period, .. } => {
                after.checked_add_signed(chrono::Duration::from_std(*period).ok()?)
            }
        }
    }
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.expr())
    }
}

impl FromStr for Schedule {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Schedule::parse(s)
    }
}

/// Deterministic per-source jitter, so a thousand `@hourly` feeds do not all
/// fire on the stroke of the hour.
///
/// Derived from the source id rather than randomly, so a source keeps the same
/// offset across restarts and its schedule stays predictable.
pub fn jitter_for(source_id: &str, window: Duration) -> Duration {
    if window.is_zero() {
        return Duration::ZERO;
    }
    let hash = blake3::hash(source_id.as_bytes());
    let n = u64::from_le_bytes(hash.as_bytes()[..8].try_into().expect("32-byte hash"));
    Duration::from_millis(n % (window.as_millis() as u64).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn hourly_macro_fires_on_the_hour() {
        let s = Schedule::parse("@hourly").unwrap();
        let next = s.next_after(at("2026-09-04T10:17:00Z")).unwrap();
        assert_eq!(next, at("2026-09-04T11:00:00Z"));
    }

    #[test]
    fn daily_macro_fires_at_midnight() {
        let s = Schedule::parse("@daily").unwrap();
        let next = s.next_after(at("2026-09-04T10:17:00Z")).unwrap();
        assert_eq!(next, at("2026-09-05T00:00:00Z"));
    }

    #[test]
    fn midnight_is_an_alias_for_daily() {
        let a = Schedule::parse("@midnight").unwrap();
        let b = Schedule::parse("@daily").unwrap();
        let from = at("2026-09-04T10:17:00Z");
        assert_eq!(a.next_after(from), b.next_after(from));
    }

    #[test]
    fn plain_cron_expressions_parse() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        let next = s.next_after(at("2026-09-04T10:17:00Z")).unwrap();
        assert_eq!(next, at("2026-09-04T10:30:00Z"));
    }

    #[test]
    fn every_takes_a_humantime_duration() {
        let s = Schedule::parse("@every 90s").unwrap();
        let next = s.next_after(at("2026-09-04T10:17:00Z")).unwrap();
        assert_eq!(next, at("2026-09-04T10:18:30Z"));
    }

    #[test]
    fn the_display_form_round_trips_what_the_user_typed() {
        for expr in ["@hourly", "@every 15m", "*/5 * * * *"] {
            assert_eq!(Schedule::parse(expr).unwrap().to_string(), expr);
        }
    }

    #[test]
    fn bad_expressions_name_the_offending_input() {
        for bad in ["", "@nope", "@every", "@every carrots", "not a cron"] {
            let err = Schedule::parse(bad).unwrap_err();
            assert!(matches!(err, Error::Schedule { .. }), "{bad} -> {err}");
        }
    }

    #[test]
    fn jitter_is_stable_per_source_and_within_the_window() {
        let window = Duration::from_secs(60);
        let a = jitter_for("source:abc", window);
        assert_eq!(
            a,
            jitter_for("source:abc", window),
            "must not vary across calls"
        );
        assert!(a < window);
        assert_ne!(
            a,
            jitter_for("source:xyz", window),
            "different sources spread out"
        );
        assert_eq!(jitter_for("source:abc", Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn a_cron_that_never_matches_yields_no_next_fire() {
        // 30 February.
        let s = Schedule::parse("0 0 30 2 *").unwrap();
        assert!(s
            .next_after(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap())
            .is_none());
    }
}
