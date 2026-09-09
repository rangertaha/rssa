//! Work out the best time to crawl each URI, and write it back.
//!
//! The predictive half of the scheduler, and the reason it is a **job**: it
//! reads a season of history per URI and decides an interval. That is analysis
//! — minutes of work over data that only grows — and the crawl must never wait
//! on it. So the split is `a job predicts, the scheduler obeys`: this writes
//! `uri.learned_schedule` and the planner reads it, exactly as it reads a cron
//! expression an operator typed.
//!
//! # What it reads
//!
//! [`rssa_store::repo::Observation`] — folded from `run` by `fold-observations`
//! before retention deletes it. Two questions, two answers:
//!
//! **How often does this change?** From the ratio of fetches that found
//! something. A source where nearly every poll yields is being polled too
//! SLOWLY — items are appearing between visits, and some may have rolled off
//! the feed unseen. One where almost none yield is being polled too fast.
//! Steering toward a middle band is the whole of the rate model, and it needs
//! no more than division.
//!
//! **When does it change?** `hour_of_week` — 168 counters of "a fetch starting
//! in this hour found something". A morning paper spikes twice on five days; a
//! wire service is flat. When the yield is concentrated in a few hours, an
//! interval is the wrong shape and a cron expression over those hours is the
//! right one.
//!
//! # The failure it must not commit
//!
//! A source that stops yielding looks the same whether the publisher went quiet
//! or OUR RULES BROKE. Backing off in the second case rewards a site redesign
//! with less scrutiny, and the less often we look the longer it hides.
//!
//! [`Observation::looks_broken`] separates them: a 304 is the publisher saying
//! nothing changed, an empty 200 is us fetching a whole page and reading
//! nothing out of it. When the second dominates this job **refuses to touch the
//! schedule** and says so in the reason, which is the honest answer — the
//! problem is not the cadence.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::repo::{Observation, HOURS_PER_WEEK};
use rssa_store::Store;

pub const NAME: &str = "optimise-schedule";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Job,
    version: env!("CARGO_PKG_VERSION"),
    description: "Learns the best time to crawl each URI from its history",
};

/// Below this many fetches, there is nothing to learn from.
///
/// A source polled three times that yielded twice is not a source that yields
/// two thirds of the time. Acting on it produces a confident schedule from
/// noise, and the first thing anyone notices is a feed polled every four hours
/// because it happened to be quiet on a Sunday.
const MIN_FETCHES: u64 = 20;

/// Never poll faster than this, whatever the numbers say.
const FLOOR: chrono::Duration = chrono::Duration::minutes(5);
/// Never slower. A source rssa has forgotten about is worse than a wasted
/// request, and this is also the backstop against a broken source teaching the
/// model to ignore it.
const CEILING: chrono::Duration = chrono::Duration::hours(12);

/// The share of fetches that should find something.
///
/// Not 1.0. A source where EVERY poll yields is one where items are appearing
/// faster than we look — the feed may be rolling stories off before we see
/// them — so a hit rate at the ceiling is evidence of polling too slowly, not
/// of polling well.
const TARGET_LOW: f64 = 0.25;
const TARGET_HIGH: f64 = 0.6;

/// How concentrated the week has to be before an hourly schedule beats an
/// interval: the share of yields falling in the busiest quarter of the week.
const CONCENTRATED: f64 = 0.8;

pub struct OptimiseSchedule {
    store: Store,
}

/// What the model decided for one URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub schedule: Option<String>,
    pub reason: String,
}

/// Decide a schedule from one URI's history and its current interval.
///
/// Pure, so the model is testable without a database — which matters more here
/// than elsewhere, because "is this a good schedule?" is a question about
/// arithmetic on counters and not about storage.
pub fn decide(o: &Observation, current: chrono::Duration) -> Decision {
    if o.fetches < MIN_FETCHES {
        return Decision {
            schedule: None,
            reason: format!("only {} fetch(es) so far; need {MIN_FETCHES}", o.fetches),
        };
    }

    if o.looks_broken() {
        return Decision {
            schedule: None,
            reason: format!(
                "{} empty fetches against {} 304s and nothing found — this looks \
                 like broken rules, not a quiet source, and backing off would \
                 hide it",
                o.empty_ok, o.unchanged
            ),
        };
    }

    // Phase first: if the yields cluster in a few hours of the week, WHEN beats
    // HOW OFTEN, and an interval cannot express it at all.
    if let Some(hours) = busy_hours(o) {
        return Decision {
            reason: format!(
                "{}% of yields fall in {} hour(s) of the week",
                (CONCENTRATED * 100.0) as u32,
                hours.len()
            ),
            schedule: Some(cron_for(&hours)),
        };
    }

    let rate = match o.yield_rate() {
        Some(rate) => rate,
        None => {
            return Decision {
                schedule: None,
                reason: "no fetches to divide by".into(),
            }
        }
    };

    // Halve or double, bounded. Deliberately coarse: the input is a ratio over
    // a few dozen samples, and a model that moves in 3% steps is reading noise.
    let next = if rate > TARGET_HIGH {
        current / 2
    } else if rate < TARGET_LOW {
        current * 2
    } else {
        return Decision {
            schedule: None,
            reason: format!("hit rate {:.0}% is already in band", rate * 100.0),
        };
    };

    let next = next.clamp(FLOOR, CEILING);
    if next == current {
        return Decision {
            schedule: None,
            reason: format!("hit rate {:.0}%, but already at the limit", rate * 100.0),
        };
    }

    Decision {
        reason: format!(
            "hit rate {:.0}% — polling {}",
            rate * 100.0,
            if next < current {
                "more often"
            } else {
                "less often"
            }
        ),
        schedule: Some(format!("@every {}m", next.num_minutes().max(1))),
    }
}

/// The hours of the week worth polling, when the yields are concentrated enough
/// that an interval would waste most of its requests.
fn busy_hours(o: &Observation) -> Option<Vec<usize>> {
    if o.hour_of_week.len() != HOURS_PER_WEEK {
        return None;
    }
    let total: u64 = o.hour_of_week.iter().sum();
    if total == 0 {
        return None;
    }

    let mut ranked: Vec<(usize, u64)> = o.hour_of_week.iter().copied().enumerate().collect();
    ranked.sort_by_key(|(_, n)| std::cmp::Reverse(*n));

    // The busiest quarter of the week. If most of the yield is in there, the
    // rest of the week is mostly wasted requests.
    let quarter = HOURS_PER_WEEK / 4;
    let covered: u64 = ranked.iter().take(quarter).map(|(_, n)| n).sum();
    if (covered as f64) / (total as f64) < CONCENTRATED {
        return None;
    }

    let mut hours: Vec<usize> = ranked
        .into_iter()
        .take(quarter)
        .filter(|(_, n)| *n > 0)
        .map(|(h, _)| h)
        .collect();
    hours.sort_unstable();
    (!hours.is_empty()).then_some(hours)
}

/// A cron expression covering these hours of the week.
///
/// Hours only, not hour-and-day pairs: an expression naming both would be
/// several expressions, and a source busy at 07:00 on weekdays is well enough
/// served by "07:00 every day" — one wasted poll at the weekend against an
/// expression nobody can read.
fn cron_for(hours: &[usize]) -> String {
    let mut of_day: Vec<usize> = hours.iter().map(|h| h % 24).collect();
    of_day.sort_unstable();
    of_day.dedup();
    format!(
        "0 {} * * *",
        of_day
            .iter()
            .map(|h| h.to_string())
            .collect::<Vec<_>>()
            .join(",")
    )
}

#[async_trait]
impl Job for OptimiseSchedule {
    async fn run(&self, ctx: &JobCtx) -> Result<JobOutcome> {
        let observations = self.store.observations().list().await?;
        let total = observations.len() as u64;
        let mut changed = 0u64;
        let mut held = 0u64;

        for (n, o) in observations.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                break;
            }
            let Some(uri) = self.store.uris().get(&o.uri).await? else {
                continue;
            };

            let current = current_interval(&uri).unwrap_or(chrono::Duration::minutes(30));
            let decision = decide(o, current);
            match &decision.schedule {
                Some(schedule) => {
                    self.store
                        .uris()
                        .set_learned_schedule(&o.uri, Some(schedule), &decision.reason)
                        .await?;
                    changed += 1;
                }
                None => held += 1,
            }
            ctx.progress(n as u64 + 1, total, &decision.reason);
        }

        Ok(JobOutcome {
            summary: format!("{changed} schedule(s) changed, {held} left alone"),
            detail: std::collections::BTreeMap::from([
                ("considered".into(), total.into()),
                ("changed".into(), changed.into()),
                ("held".into(), held.into()),
            ]),
        })
    }
}

/// What this URI is polled at now — the learned interval if there is one, else
/// the operator's, else nothing.
fn current_interval(uri: &rssa_core::model::Uri) -> Option<chrono::Duration> {
    let expr = uri
        .learned_schedule
        .as_deref()
        .or_else(|| uri.schedules.first().map(String::as_str))?;
    match rssa_core::schedule::Schedule::parse(expr).ok()? {
        rssa_core::schedule::Schedule::Every { period, .. } => {
            chrono::Duration::from_std(period).ok()
        }
        // A cron expression has no single period. Left alone rather than
        // guessed at: an operator who wrote `0 6 * * *` said when, not how
        // often, and halving that means nothing.
        rssa_core::schedule::Schedule::Cron { .. } => None,
    }
}

pub struct OptimiseScheduleFactory {
    store: Store,
}

impl OptimiseScheduleFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl JobFactory for OptimiseScheduleFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Job>> {
        Ok(std::sync::Arc::new(OptimiseSchedule {
            store: self.store.clone(),
        }))
    }
}
