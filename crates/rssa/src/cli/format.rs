//! Human-readable output for the CLI.
//!
//! Tables are aligned to their widest cell rather than to fixed widths, so a
//! long URL does not push every other column out of line.

use anyhow::Result;
use chrono::{DateTime, Utc};
use rssa_client::{Feed, PluginInfo, SearchHit};
use rssa_core::model::{Run, SourceStatus, Topic};
use std::io::Write;

pub fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub fn join(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_string()
    } else {
        values.join(", ")
    }
}

/// A compact relative time: `4m`, `3h`, `2d`. Absolute timestamps are unreadable
/// in a table whose whole point is "when did this last run".
pub fn ago(when: Option<DateTime<Utc>>) -> String {
    let Some(when) = when else { return "-".into() };
    let delta = Utc::now().signed_duration_since(when);
    let seconds = delta.num_seconds();

    if seconds < 0 {
        return format!("in {}", short_duration(-seconds));
    }
    if seconds < 5 {
        return "now".into();
    }
    short_duration(seconds)
}

/// The same, for a time in the future.
///
/// Rounds *up*, unlike [`ago`]: a countdown of 59 minutes and 40 seconds is
/// "1h" remaining, not "59m". Truncating would also make a feed due in exactly
/// N minutes read as N-1 the instant after it was scheduled.
pub fn until(when: Option<DateTime<Utc>>) -> String {
    let Some(when) = when else { return "-".into() };
    let seconds = when.signed_duration_since(Utc::now()).num_seconds();
    if seconds <= 0 {
        return "due".into();
    }
    short_duration_rounding_up(seconds)
}

fn short_duration(seconds: i64) -> String {
    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s if s < 86400 * 365 => format!("{}d", s / 86400),
        s => format!("{}y", s / (86400 * 365)),
    }
}

fn short_duration_rounding_up(seconds: i64) -> String {
    // `i64::div_ceil` is still unstable, so round up by hand.
    let up = |value: i64, unit: i64| (value + unit - 1) / unit;
    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", up(s, 60)),
        s if s < 86400 => format!("{}h", up(s, 3600)),
        s if s < 86400 * 365 => format!("{}d", up(s, 86400)),
        s => format!("{}y", up(s, 86400 * 365)),
    }
}

pub fn status_label(status: SourceStatus) -> &'static str {
    match status {
        SourceStatus::New => "NEW",
        SourceStatus::Ok => "OK",
        SourceStatus::Error => "ERR",
        SourceStatus::Backoff => "WAIT",
        SourceStatus::Disabled => "OFF",
    }
}

/// Render rows under headers, each column as wide as its widest cell.
pub fn table(headers: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }

    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }

    let render = |cells: &[String]| {
        let line: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                // The last column is not padded, so there is no trailing space.
                if i + 1 == cells.len() {
                    c.clone()
                } else {
                    format!("{:width$}", c, width = widths[i])
                }
            })
            .collect();
        println!("{}", line.join("  ").trim_end());
    };

    render(&headers.iter().map(|h| h.to_string()).collect::<Vec<_>>());
    for row in rows {
        render(row);
    }
}

pub fn print_feeds(feeds: &[Feed]) {
    if feeds.is_empty() {
        println!("No feeds tracked. Add one with `rssa feed create <url>`.");
        return;
    }

    let rows: Vec<Vec<String>> = feeds
        .iter()
        .map(|f| {
            vec![
                f.id.clone(),
                f.url.clone(),
                join(&f.schedules),
                ago(f.last_run),
                until(f.next_run),
                f.item_count.to_string(),
                status_label(f.status).to_string(),
            ]
        })
        .collect();

    table(
        &["ID", "URL", "SCHEDULE", "LAST", "NEXT", "ITEMS", "ST"],
        &rows,
    );

    // A failing feed's reason is what the user actually needs; showing it in a
    // column would wreck the layout, so it goes underneath.
    let failing: Vec<&Feed> = feeds.iter().filter(|f| f.last_error.is_some()).collect();
    if !failing.is_empty() {
        println!();
        for feed in failing {
            let when = match feed.backoff_until {
                Some(at) => format!(", retrying in {}", until(Some(at))),
                None => String::new(),
            };
            println!(
                "  {} ({} failure(s){}): {}",
                feed.url,
                feed.failure_count,
                when,
                feed.last_error.as_deref().unwrap_or("")
            );
        }
    }
}

pub fn print_topics(topics: &[Topic]) {
    if topics.is_empty() {
        println!("No topics. Add one with `rssa topic create <name>`.");
        return;
    }

    let rows: Vec<Vec<String>> = topics
        .iter()
        .map(|t| {
            let rules = if t.rules.is_empty() {
                "-".to_string()
            } else {
                t.rules
                    .iter()
                    .map(|r| format!("{:?}:{}", r.kind, r.pattern).to_lowercase())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            vec![t.name.clone(), t.slug.clone(), rules]
        })
        .collect();

    table(&["NAME", "SLUG", "RULES"], &rows);
}

pub fn print_search(hits: &[SearchHit]) {
    if hits.is_empty() {
        println!("No matches.");
        return;
    }

    let rows: Vec<Vec<String>> = hits
        .iter()
        .map(|h| {
            vec![
                format!("{:.2}", h.score),
                ago(h.item.published_at.or(Some(h.item.fetched_at))),
                truncate(&h.item.title, 70),
                h.item.url.clone(),
            ]
        })
        .collect();

    table(&["SCORE", "WHEN", "TITLE", "URL"], &rows);
}

pub fn print_runs(runs: &[Run]) {
    if runs.is_empty() {
        println!("No runs recorded yet.");
        return;
    }

    let rows: Vec<Vec<String>> = runs
        .iter()
        .map(|r| {
            vec![
                ago(Some(r.started_at)),
                format!("{:?}", r.status).to_lowercase(),
                format!("{:?}", r.trigger).to_lowercase(),
                r.items_found.to_string(),
                r.items_new.to_string(),
                r.error.clone().unwrap_or_default(),
            ]
        })
        .collect();

    table(
        &["WHEN", "STATUS", "TRIGGER", "FOUND", "NEW", "ERROR"],
        &rows,
    );
}

pub fn print_plugins(plugins: &[PluginInfo]) {
    let rows: Vec<Vec<String>> = plugins
        .iter()
        .map(|p| {
            vec![
                p.kind.as_str().to_string(),
                p.name.clone(),
                p.version.clone(),
                if p.enabled { "yes" } else { "no" }.to_string(),
                p.description.clone(),
            ]
        })
        .collect();

    table(
        &["KIND", "NAME", "VERSION", "ENABLED", "DESCRIPTION"],
        &rows,
    );
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…")
}

/// Ask before an irreversible action. A non-interactive stdin answers "no",
/// so a script that forgot `--yes` fails safe rather than deleting.
pub fn confirm(question: &str) -> Result<bool> {
    use std::io::IsTerminal;

    if !std::io::stdin().is_terminal() {
        anyhow::bail!("{question} (refusing to assume; pass --yes)");
    }

    print!("{question} [y/N] ");
    std::io::stdout().flush()?;

    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_times_are_compact() {
        let now = Utc::now();
        assert_eq!(ago(None), "-");
        assert_eq!(ago(Some(now - chrono::Duration::seconds(30))), "30s");
        assert_eq!(ago(Some(now - chrono::Duration::minutes(4))), "4m");
        assert_eq!(ago(Some(now - chrono::Duration::hours(3))), "3h");
        assert_eq!(ago(Some(now - chrono::Duration::days(2))), "2d");
    }

    #[test]
    fn future_times_read_as_a_countdown_and_round_up() {
        let now = Utc::now();
        // Rounding up: a feed due in 56 minutes reads "56m" for the whole of
        // that minute, rather than dropping to "55m" immediately.
        assert_eq!(until(Some(now + chrono::Duration::minutes(56))), "56m");
        assert_eq!(until(Some(now + chrono::Duration::seconds(3599))), "60m");
        assert_eq!(until(Some(now - chrono::Duration::minutes(1))), "due");
        assert_eq!(until(None), "-");
    }

    #[test]
    fn elapsed_times_round_down_so_nothing_reads_as_older_than_it_is() {
        let now = Utc::now();
        assert_eq!(ago(Some(now - chrono::Duration::seconds(119))), "1m");
        assert_eq!(ago(Some(now - chrono::Duration::seconds(3599))), "59m");
    }

    #[test]
    fn truncation_keeps_the_width_it_promises() {
        assert_eq!(truncate("short", 10), "short");
        let out = truncate("a very long headline indeed", 10);
        assert_eq!(out.chars().count(), 10);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn empty_lists_render_nothing_rather_than_a_bare_header() {
        table(&["A", "B"], &[]);
    }
}
