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
