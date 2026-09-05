//! Human-readable output for the CLI.
//!
//! Tables are aligned to their widest cell rather than to fixed widths, so a
//! long URL does not push every other column out of line.

use anyhow::Result;
use chrono::{DateTime, Utc};
use rssa_client::{Feed, PluginInfo, SearchHit};
use rssa_core::model::{display_status, Domain, ExtractRule, Item, Run, SourceStatus, Topic};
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
///
/// `N` is the column count, and it is a const parameter rather than a
/// convention so that a header list and a row that disagree is a **compile
/// error**. It was a convention once, and `print_plugins` promptly built
/// six-cell rows under five headers: `ENABLED` sat over the `yes`/`no` column,
/// `DESCRIPTION` over the plugin's health, and the actual description ran off
/// into an unlabelled sixth column. Nothing failed — the padding loop skipped
/// the extra cell — so the health column that a whole feature had been added to
/// surface was silently mislabelled.
pub fn table<const N: usize>(headers: &[&str; N], rows: &[[String; N]]) {
    if rows.is_empty() {
        return;
    }

    let mut widths: [usize; N] = headers.map(|h| h.chars().count());
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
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

    render(&headers.map(|h| h.to_string()));
    for row in rows {
        render(row);
    }
}

/// `filtered` says whether the caller narrowed the list, which changes what an
/// empty result means.
///
/// "No feeds tracked. Add one with `rssa feed create <url>`." is true and
/// helpful for an empty install, and actively misleading for
/// `rssa feed list --status error` on two hundred healthy feeds — where the
/// server does not validate `?status=` either, so a typo like `--status okay`
/// says the same thing. The API already learned this lesson for `--domain`,
/// which 404s rather than returning an empty list.
pub fn print_feeds_filtered(feeds: &[Feed], filtered: bool) {
    if feeds.is_empty() {
        print_empty(
            filtered,
            "No feeds tracked. Add one with `rssa feed create <url>`.",
        );
        return;
    }

    let rows: Vec<[String; _]> = feeds
        .iter()
        .map(|f| {
            [
                f.id.clone(),
                f.url.clone(),
                join(&f.schedules),
                ago(f.last_run),
                until(f.next_run),
                f.item_count.to_string(),
                status_label(display_status(f.enabled, f.status)).to_string(),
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
            println!(
                "  {} ({} failure(s){}): {}",
                feed.url,
                feed.failure_count,
                retry_note(feed),
                feed.last_error.as_deref().unwrap_or("")
            );
        }
    }
}

/// When this feed will next be retried, if it will be.
///
/// Built from the same two facts the server uses, not from `backoff_until`
/// alone. That field is a deadline the server sets and never clears until the
/// next success, so reading it raw produced two wrong lines:
///
/// - Past the deadline but before the next cron tick — up to 55 minutes on an
///   hourly feed — `until()` returns the word "due", which rendered as
///   "retrying in due".
/// - A feed switched off keeps its `backoff_until`, `failure_count` and
///   `last_error`, because `Sources::update` deliberately does not touch them.
///   So a disabled feed printed "(3 failure(s), retrying in 47m)" underneath a
///   row whose status column read OFF, and while `/stats` counted it as not
///   failing at all.
fn retry_note(feed: &Feed) -> String {
    if !feed.enabled {
        return ", not retrying while disabled".to_string();
    }
    match feed.backoff_until {
        Some(at) if at > Utc::now() => format!(", retrying in {}", until(Some(at))),
        // The backoff has expired; the next attempt is whenever the schedule
        // next comes round, which is the NEXT column on the row above.
        _ => String::new(),
    }
}

pub fn print_topics(topics: &[Topic]) {
    if topics.is_empty() {
        println!("No topics. Add one with `rssa topic create <name>`.");
        return;
    }

    let rows: Vec<[String; _]> = topics
        .iter()
        .map(|t| {
            [
                t.name.clone(),
                t.slug.clone(),
                t.description.clone().unwrap_or_default(),
            ]
        })
        .collect();

    table(&["NAME", "SLUG", "DESCRIPTION"], &rows);
}

/// A feed's extraction rules, as the three columns they are written in.
///
/// Nesting is shown by indenting the `FIELD` column, because that is where a
/// child rule differs from a sibling: it is asked of what its parent matched,
/// not of the whole document. A rule with children has no field of its own —
/// it narrows, and the `·` says so. (The server refuses a rule that has both,
/// so the only way to see a field beside children is a row stored before that
/// check existed; it is printed as it is stored rather than as it behaves.)
pub fn print_extract_rules(rules: &[ExtractRule]) {
    if rules.is_empty() {
        println!("No extraction rules. Set some with `rssa feed rules <url> --from rules.toml`.");
        return;
    }

    let mut rows = Vec::new();
    flatten_rules(rules, 0, &mut rows);
    table(&["FIELD", "TYPE", "VALUE"], &rows);
}

fn flatten_rules(rules: &[ExtractRule], depth: usize, rows: &mut Vec<[String; 3]>) {
    for rule in rules {
        let indent = "  ".repeat(depth);
        rows.push([
            format!("{indent}{}", rule.field.map(|f| f.as_str()).unwrap_or("·")),
            rule.kind.as_str().to_string(),
            truncate(&rule.value, 60),
        ]);
        flatten_rules(&rule.rules, depth + 1, rows);
    }
}

pub fn print_search(hits: &[SearchHit]) {
    if hits.is_empty() {
        println!("No matches.");
        return;
    }

    let rows: Vec<[String; _]> = hits
        .iter()
        .map(|h| {
            [
                format!("{:.2}", h.score),
                ago(h.item.published_at.or(Some(h.item.fetched_at))),
                truncate(&h.item.title, 70),
                h.item.url.clone(),
            ]
        })
        .collect();

    table(&["SCORE", "WHEN", "TITLE", "URL"], &rows);
}

/// Items as a table: when, headline, link.
///
/// The date column is the published time and falls back to the fetched one,
/// because a feed that omits `pubDate` would otherwise leave a column of dashes
/// where the reader is looking for recency.
/// The "nothing here" line, for a list that came back empty.
///
/// An empty result means two different things and the difference matters:
/// `filtered` says the caller narrowed the request, so the store may be full
/// of things that simply did not match — a mistyped `--status`, a `--topic`
/// that does not exist. Telling someone with 50,000 stored items to go and
/// create their first feed is worse than saying nothing.
///
/// It lives here, taking the flag rather than reading it off the data, because
/// this is the second printer to get it wrong: `feed list` was fixed and
/// `item list` still said "No items. Track a feed…" for
/// `--feed … --unread`. Every list printer routes its empty case through this.
pub fn print_empty(filtered: bool, nothing_at_all: &str) {
    println!("{}", empty_message(filtered, nothing_at_all));
}

/// The choice [`print_empty`] makes, without the printing, so it can be tested.
pub fn empty_message(filtered: bool, nothing_at_all: &str) -> &str {
    if filtered {
        "Nothing matches. Drop the filters to see everything."
    } else {
        nothing_at_all
    }
}

/// `filtered` is whether the caller narrowed the list — see [`print_empty`].
pub fn print_items(items: &[Item], filtered: bool) {
    if items.is_empty() {
        print_empty(
            filtered,
            "No items. Track a feed with `rssa feed create <url>`.",
        );
        return;
    }

    let rows: Vec<[String; _]> = items
        .iter()
        .map(|i| {
            [
                ago(i.published_at.or(Some(i.fetched_at))),
                truncate(&i.title, 70),
                i.url.clone(),
            ]
        })
        .collect();

    table(&["WHEN", "TITLE", "URL"], &rows);
}

/// One item in full.
///
/// Not a table: this is the verb a reader reaches for to actually *read* the
/// piece, so the body gets the whole width and the metadata sits above it in
/// the order it is usually wanted.
pub fn print_item(item: &Item) {
    println!("{}", item.title);
    println!("{}", item.url);
    println!();

    let mut facts: Vec<(&str, String)> = Vec::new();
    if let Some(author) = &item.author {
        facts.push(("author", author.clone()));
    }
    facts.push((
        "published",
        match item.published_at {
            Some(at) => format!("{at} ({} ago)", ago(Some(at))),
            None => format!("unknown, fetched {} ago", ago(Some(item.fetched_at))),
        },
    ));
    facts.push(("provenance", join(&item.provenance)));
    if let Some(lang) = &item.lang {
        facts.push(("lang", lang.clone()));
    }

    let width = facts.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (key, value) in &facts {
        println!("{key:width$}  {value}");
    }

    // The extract stage fills `content`; without it a feed's own summary is all
    // there is. Showing whichever exists beats an empty screen.
    if let Some(body) = item.content.as_deref().or(item.summary.as_deref()) {
        println!();
        println!("{body}");
    }
}

/// Per-domain totals, joined on the feed's `domain` id.
///
/// Matching on the host appearing in the feed URL looks equivalent and is not:
/// `example.com` would swallow `notexample.com`, and a feed whose URL is a
/// redirect target would land under the wrong host entirely. The id is the join
/// key the store already maintains.
fn domain_rows(domains: &[Domain], feeds: &[Feed]) -> Vec<[String; 4]> {
    domains
        .iter()
        .map(|d| {
            let owned: Vec<&Feed> = feeds.iter().filter(|f| f.domain == d.id.as_str()).collect();
            let items: u64 = owned.iter().map(|f| f.item_count).sum();
            let failing = owned
                .iter()
                .filter(|f| matches!(f.status, SourceStatus::Error | SourceStatus::Backoff))
                .count();

            [
                d.host.clone(),
                owned.len().to_string(),
                items.to_string(),
                if failing > 0 {
                    failing.to_string()
                } else {
                    "-".to_string()
                },
            ]
        })
        .collect()
}

pub fn print_domains(domains: &[Domain], feeds: &[Feed]) {
    if domains.is_empty() {
        println!("No domains. Discover one with `rssa domain scan <host>`.");
        return;
    }

    table(
        &["HOST", "FEEDS", "ITEMS", "FAILING"],
        &domain_rows(domains, feeds),
    );
}

pub fn print_runs(runs: &[Run]) {
    if runs.is_empty() {
        println!("No runs recorded yet.");
        return;
    }

    let rows: Vec<[String; _]> = runs
        .iter()
        .map(|r| {
            [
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
    let rows: Vec<[String; _]> = plugins
        .iter()
        .map(|p| {
            [
                p.kind.as_str().to_string(),
                p.name.clone(),
                p.version.clone(),
                if p.enabled { "yes" } else { "no" }.to_string(),
                health_label(&p.health),
                p.description.clone(),
            ]
        })
        .collect();

    table(
        &[
            "KIND",
            "NAME",
            "VERSION",
            "ENABLED",
            "HEALTH",
            "DESCRIPTION",
        ],
        &rows,
    );
}

/// A plugin's health, short enough for a table cell.
///
/// The reason is included for anything not Ok — "Down" alone tells an operator
/// there is a problem but not which one, and the whole point of surfacing
/// health is to shorten that gap.
fn health_label(health: &rssa_core::plugin::Health) -> String {
    use rssa_core::plugin::Health;
    match health {
        Health::Ok => "ok".to_string(),
        Health::Degraded { reason } => format!("degraded: {}", truncate(reason, 40)),
        Health::Down { reason } => format!("down: {}", truncate(reason, 40)),
    }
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
    /// A narrowed list that matched nothing must not claim the store is empty.
    ///
    /// `feed list` was fixed for this and `item list` was not, which is how
    /// `rssa item list --feed … --unread` came to tell someone with fifty
    /// thousand stored items to go and create their first feed. Both now route
    /// through one helper, and this pins the choice it makes.
    #[test]
    fn an_empty_filtered_list_says_it_is_the_filter() {
        let nothing = "No items. Track a feed with `rssa feed create <url>`.";

        assert_eq!(super::empty_message(false, nothing), nothing);

        let filtered = super::empty_message(true, nothing);
        assert!(
            filtered.contains("filters"),
            "a narrowed list must blame the filters: {filtered}"
        );
        assert!(
            !filtered.contains("feed create"),
            "and must not tell someone with a full store to start over: {filtered}"
        );
    }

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

    fn domain(id: &str, host: &str) -> Domain {
        Domain {
            id: id.into(),
            host: host.to_string(),
            title: None,
            enabled: true,
            tags: Vec::new(),
            created_at: Utc::now(),
        }
    }

    fn feed(id: &str, domain: &str, url: &str, status: SourceStatus, items: u64) -> Feed {
        Feed {
            id: id.to_string(),
            url: url.to_string(),
            domain: domain.to_string(),
            parent: None,
            title: None,
            downloaders: vec!["feed".into()],
            schedules: vec!["@hourly".into()],
            enabled: true,
            status,
            last_run: None,
            next_run: None,
            last_error: None,
            failure_count: 0,
            backoff_until: None,
            item_count: items,
            extract_rules: Vec::new(),
            config: Default::default(),
        }
    }

    #[test]
    fn domain_totals_sum_the_feeds_that_belong_to_the_domain() {
        let domains = [domain("d1", "example.com")];
        let feeds = [
            feed(
                "s1",
                "d1",
                "https://example.com/a.xml",
                SourceStatus::Ok,
                10,
            ),
            feed(
                "s2",
                "d1",
                "https://example.com/b.xml",
                SourceStatus::Error,
                5,
            ),
        ];

        let rows = domain_rows(&domains, &feeds);
        assert_eq!(rows, [["example.com", "2", "15", "1"]]);
    }

    #[test]
    fn domains_are_joined_by_id_not_by_the_host_appearing_in_a_url() {
        // `notexample.com` contains `example.com`, so a substring join would
        // credit this feed to both domains. The id join credits it to one.
        let domains = [domain("d1", "example.com"), domain("d2", "notexample.com")];
        let feeds = [feed(
            "s1",
            "d2",
            "https://notexample.com/feed.xml",
            SourceStatus::Ok,
            7,
        )];

        let rows = domain_rows(&domains, &feeds);
        assert_eq!(rows[0], ["example.com", "0", "0", "-"]);
        assert_eq!(rows[1], ["notexample.com", "1", "7", "-"]);
    }

    #[test]
    fn a_domain_counts_both_failing_states_and_dashes_when_healthy() {
        let domains = [domain("d1", "example.com")];
        let feeds = [
            feed(
                "s1",
                "d1",
                "https://example.com/a",
                SourceStatus::Backoff,
                0,
            ),
            feed("s2", "d1", "https://example.com/b", SourceStatus::Error, 0),
            feed(
                "s3",
                "d1",
                "https://example.com/c",
                SourceStatus::Disabled,
                0,
            ),
        ];
        assert_eq!(domain_rows(&domains, &feeds)[0][3], "2");

        let healthy = [feed(
            "s1",
            "d1",
            "https://example.com/a",
            SourceStatus::New,
            0,
        )];
        assert_eq!(domain_rows(&domains, &healthy)[0][3], "-");
    }
}
