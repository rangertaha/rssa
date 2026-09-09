//! What each URI has actually done, kept after its runs are gone.
//!
//! See `migrations/0014_observations.surql` for why this exists and what the
//! counters mean. In short: `run` records everything a revisit model needs and
//! retention deletes it, so this folds runs into a per-URI summary before the
//! sweep takes them.
//!
//! # Not on the crawl's budget
//!
//! The fold is a **job**: it reads a window of runs, aggregates, and writes one
//! row per URI. Nothing upstream waits on it, and if it does not run for a week
//! the only cost is that a week of runs must be folded at once — which is why
//! the watermark is per URI and the fold is idempotent, rather than the whole
//! thing depending on having been called on time.

use crate::dto::{key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::UriId;
use rssa_core::Result;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

/// How many hourly buckets a week has. Sunday 00:00 UTC is 0.
pub const HOURS_PER_WEEK: usize = 168;

/// One URI's history, as a revisit model reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub uri: UriId,
    /// Fetches folded so far.
    pub fetches: u64,
    /// The publisher answered 304.
    pub unchanged: u64,
    /// The fetch produced something new.
    pub yielded: u64,
    /// A whole page fetched, nothing extracted. **Not the same as
    /// `unchanged`** — see the migration.
    pub empty_ok: u64,
    pub failed: u64,
    /// Objects new across every folded run.
    pub objects_new: u64,
    pub first_seen: Option<chrono::DateTime<chrono::Utc>>,
    pub last_yield: Option<chrono::DateTime<chrono::Utc>>,
    /// The newest run folded. Runs at or before this are never counted again.
    pub folded_through: Option<chrono::DateTime<chrono::Utc>>,
    /// How often a fetch starting in each hour of the week yielded something.
    pub hour_of_week: Vec<u64>,
}

impl Observation {
    /// The share of fetches that found something.
    ///
    /// `None` until there is anything to divide by, rather than 0.0 — a source
    /// nobody has fetched and a source that never yields are different facts,
    /// and a predictor must not back off from the first.
    pub fn yield_rate(&self) -> Option<f64> {
        (self.fetches > 0).then(|| self.yielded as f64 / self.fetches as f64)
    }

    /// Whether this source's silence looks like OUR failure rather than the
    /// publisher's quiet.
    ///
    /// A 304 is the publisher saying nothing changed. An empty 200 is us
    /// fetching a whole page and reading nothing out of it — which is what a
    /// site redesign looks like from in here. When the second dominates, a
    /// predictor that lengthens the interval is rewarding a broken ruleset with
    /// less scrutiny.
    pub fn looks_broken(&self) -> bool {
        self.fetches >= 5 && self.empty_ok > self.unchanged && self.yielded == 0
    }
}

#[derive(Debug, Clone, SurrealValue)]
struct ObservationRow {
    uri: RecordId,
    fetches: i64,
    unchanged: i64,
    yielded: i64,
    empty_ok: i64,
    failed: i64,
    objects_new: i64,
    first_seen: Option<Datetime>,
    last_yield: Option<Datetime>,
    folded_through: Option<Datetime>,
    hour_of_week: Vec<i64>,
}

/// The counters one fold adds to a URI's row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Delta {
    pub fetches: u64,
    pub unchanged: u64,
    pub yielded: u64,
    pub empty_ok: u64,
    pub failed: u64,
    pub objects_new: u64,
    pub first_seen: Option<chrono::DateTime<chrono::Utc>>,
    pub last_yield: Option<chrono::DateTime<chrono::Utc>>,
    pub folded_through: Option<chrono::DateTime<chrono::Utc>>,
    pub hour_of_week: Vec<u64>,
}

impl Delta {
    /// Fold one run into the delta.
    ///
    /// Classifying the run is the whole of the method, and it is where the
    /// distinction the table exists for is actually made:
    ///
    /// - `Unchanged` — the server answered 304.
    /// - anything with new objects — yielded, and its hour is recorded.
    /// - `Failed` — a fetch failure, which is neither evidence about the
    ///   publisher's rate nor about our rules.
    /// - `Ok` with nothing new — the suspicious one.
    ///
    /// `Skipped` counts as nothing at all: the queue was full, so the fetch
    /// never happened, and treating it as "nothing changed" would let our own
    /// backlog teach the model that a busy source is quiet.
    pub fn add(&mut self, run: &rssa_core::model::Run) {
        use rssa_core::model::RunStatus;

        if run.status == RunStatus::Skipped || run.status == RunStatus::Running {
            return;
        }

        self.fetches += 1;
        self.first_seen = Some(match self.first_seen {
            Some(seen) => seen.min(run.started_at),
            None => run.started_at,
        });
        self.folded_through = Some(match self.folded_through {
            Some(through) => through.max(run.started_at),
            None => run.started_at,
        });

        if run.objects_new > 0 {
            self.yielded += 1;
            self.objects_new += run.objects_new;
            self.last_yield = Some(match self.last_yield {
                Some(last) => last.max(run.started_at),
                None => run.started_at,
            });
            if self.hour_of_week.is_empty() {
                self.hour_of_week = vec![0; HOURS_PER_WEEK];
            }
            self.hour_of_week[hour_of_week(run.started_at)] += 1;
            return;
        }

        match run.status {
            RunStatus::Unchanged => self.unchanged += 1,
            RunStatus::Failed => self.failed += 1,
            _ => self.empty_ok += 1,
        }
    }
}

/// Which of the week's 168 hourly buckets a moment falls in, Sunday 00:00 UTC
/// first.
///
/// UTC rather than the publisher's local time, so a source is profiled in one
/// timezone and does not smear across a daylight-saving change. The cost is
/// that a model reading this has to know the offset to say "06:00 local"; the
/// alternative is a histogram whose meaning shifts twice a year.
pub fn hour_of_week(at: chrono::DateTime<chrono::Utc>) -> usize {
    use chrono::{Datelike, Timelike};
    let day = at.weekday().num_days_from_sunday() as usize;
    day * 24 + at.hour() as usize
}

pub struct Observations<'a> {
    pub(crate) store: &'a Store,
}

impl Observations<'_> {
    pub async fn get(&self, uri: &UriId) -> Result<Option<Observation>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM observation WHERE uri = type::record($tb, $id) LIMIT 1")
            .bind(("tb", table::URI))
            .bind(("id", uri.0.clone()))
            .await
            .map_err(|e| db_err("reading an observation", e))?;
        let row: Option<ObservationRow> = res
            .take(0)
            .map_err(|e| db_err("reading an observation", e))?;
        Ok(row.map(decode))
    }

    pub async fn list(&self) -> Result<Vec<Observation>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM observation")
            .await
            .map_err(|e| db_err("listing observations", e))?;
        let rows: Vec<ObservationRow> =
            res.take(0).map_err(|e| db_err("listing observations", e))?;
        Ok(rows.into_iter().map(decode).collect())
    }

    /// Add a fold's counters to a URI's row, creating it if there is none.
    ///
    /// Additive, so folding twice over disjoint windows is the same as folding
    /// once over their union. Folding the SAME window twice is not, which is
    /// what `folded_through` prevents — the caller must not hand this runs it
    /// has already folded.
    pub async fn apply(&self, uri: &UriId, delta: &Delta) -> Result<()> {
        if delta.fetches == 0 {
            return Ok(());
        }

        let existing = self.get(uri).await?;
        let mut hours = existing
            .as_ref()
            .map(|o| o.hour_of_week.clone())
            .unwrap_or_default();
        if !delta.hour_of_week.is_empty() {
            if hours.len() != HOURS_PER_WEEK {
                hours = vec![0; HOURS_PER_WEEK];
            }
            for (bucket, count) in delta.hour_of_week.iter().enumerate() {
                hours[bucket] += count;
            }
        }

        let merged = Observation {
            uri: uri.clone(),
            fetches: existing.as_ref().map_or(0, |o| o.fetches) + delta.fetches,
            unchanged: existing.as_ref().map_or(0, |o| o.unchanged) + delta.unchanged,
            yielded: existing.as_ref().map_or(0, |o| o.yielded) + delta.yielded,
            empty_ok: existing.as_ref().map_or(0, |o| o.empty_ok) + delta.empty_ok,
            failed: existing.as_ref().map_or(0, |o| o.failed) + delta.failed,
            objects_new: existing.as_ref().map_or(0, |o| o.objects_new) + delta.objects_new,
            first_seen: earliest(
                existing.as_ref().and_then(|o| o.first_seen),
                delta.first_seen,
            ),
            last_yield: latest(
                existing.as_ref().and_then(|o| o.last_yield),
                delta.last_yield,
            ),
            folded_through: latest(
                existing.as_ref().and_then(|o| o.folded_through),
                delta.folded_through,
            ),
            hour_of_week: hours,
        };

        self.store
            .db()
            .query(
                "UPSERT type::record($tb, $id) SET
                     uri = type::record($utb, $uid),
                     fetches = $fetches, unchanged = $unchanged, yielded = $yielded,
                     empty_ok = $empty_ok, failed = $failed, objects_new = $objects_new,
                     first_seen = $first_seen, last_yield = $last_yield,
                     folded_through = $folded_through, hour_of_week = $hours",
            )
            // Keyed by the URI, so the row is found without a lookup and two
            // folds of one URI cannot make two rows.
            .bind(("tb", table::OBSERVATION))
            .bind(("id", uri.0.clone()))
            .bind(("utb", table::URI))
            .bind(("uid", uri.0.clone()))
            .bind(("fetches", merged.fetches as i64))
            .bind(("unchanged", merged.unchanged as i64))
            .bind(("yielded", merged.yielded as i64))
            .bind(("empty_ok", merged.empty_ok as i64))
            .bind(("failed", merged.failed as i64))
            .bind(("objects_new", merged.objects_new as i64))
            .bind(("first_seen", merged.first_seen.map(Datetime::from)))
            .bind(("last_yield", merged.last_yield.map(Datetime::from)))
            .bind(("folded_through", merged.folded_through.map(Datetime::from)))
            .bind((
                "hours",
                merged
                    .hour_of_week
                    .iter()
                    .map(|h| *h as i64)
                    .collect::<Vec<_>>(),
            ))
            .await
            .map_err(|e| db_err("writing an observation", e))?
            .check()
            .map_err(|e| db_err("writing an observation", e))?;
        Ok(())
    }
}

/// What one fold did, for whoever asked for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Folded {
    /// Runs read from the window.
    pub runs: u64,
    /// Runs actually counted — the rest were already folded, or were skipped.
    pub counted: u64,
    /// URIs whose row changed.
    pub uris: u64,
}

impl Observations<'_> {
    /// Fold every run not yet folded into its URI's observation row.
    ///
    /// **Must run before run retention sweeps**, which is the whole reason the
    /// table exists — see the migration. `retention` calls it for that reason;
    /// it is also a job, so it can be asked for.
    ///
    /// Idempotent. Each URI's `folded_through` is the newest run it has
    /// counted, and a run at or before that is skipped — so folding twice over
    /// overlapping windows is the same as folding once. That matters more than
    /// it sounds: a counter that silently doubles looks exactly like a source
    /// that suddenly got busy, which is the one thing a revisit model would
    /// act on.
    pub async fn fold(&self, progress: impl Fn(u64, u64)) -> Result<Folded> {
        use std::collections::HashMap;

        let existing = self.list().await?;
        let watermarks: HashMap<UriId, chrono::DateTime<chrono::Utc>> = existing
            .iter()
            .filter_map(|o| o.folded_through.map(|t| (o.uri.clone(), t)))
            .collect();

        // One query, from the OLDEST watermark: a URI first seen yesterday and
        // one folded up to this morning are both covered, and each run is then
        // filtered against its own URI's mark. Starting from the newest would
        // silently skip every URI behind it.
        let oldest = watermarks.values().min().copied();
        let runs = self.store.runs().since(oldest).await?;

        let mut report = Folded {
            runs: runs.len() as u64,
            ..Default::default()
        };
        let mut deltas: HashMap<UriId, Delta> = HashMap::new();
        for run in &runs {
            if watermarks
                .get(&run.uri)
                .is_some_and(|mark| run.started_at <= *mark)
            {
                continue;
            }
            let before = deltas.entry(run.uri.clone()).or_default().fetches;
            let delta = deltas.get_mut(&run.uri).expect("just inserted");
            delta.add(run);
            if delta.fetches > before {
                report.counted += 1;
            }
        }

        let total = deltas.len() as u64;
        for (n, (uri, delta)) in deltas.iter().enumerate() {
            self.apply(uri, delta).await?;
            report.uris += 1;
            progress(n as u64 + 1, total);
        }
        Ok(report)
    }
}

fn earliest(
    a: Option<chrono::DateTime<chrono::Utc>>,
    b: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (found, None) | (None, found) => found,
    }
}

fn latest(
    a: Option<chrono::DateTime<chrono::Utc>>,
    b: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (found, None) | (None, found) => found,
    }
}

fn decode(r: ObservationRow) -> Observation {
    Observation {
        uri: UriId::new(key_of(&r.uri)),
        fetches: r.fetches.max(0) as u64,
        unchanged: r.unchanged.max(0) as u64,
        yielded: r.yielded.max(0) as u64,
        empty_ok: r.empty_ok.max(0) as u64,
        failed: r.failed.max(0) as u64,
        objects_new: r.objects_new.max(0) as u64,
        first_seen: r.first_seen.map(Into::into),
        last_yield: r.last_yield.map(Into::into),
        folded_through: r.folded_through.map(Into::into),
        hour_of_week: r
            .hour_of_week
            .into_iter()
            .map(|h| h.max(0) as u64)
            .collect(),
    }
}
