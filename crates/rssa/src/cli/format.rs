//! Human-readable output for the CLI.
//!
//! Tables are aligned to their widest cell rather than to fixed widths, so a
//! long URL does not push every other column out of line.

use anyhow::Result;
use chrono::{DateTime, Utc};
use rssa_client::{Feed, Job, JobRunSummary, PluginInfo, SearchHit};
use rssa_core::model::{display_status, Domain, ExtractRule, Object, Run, Topic, UriStatus};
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

pub fn status_label(status: UriStatus) -> &'static str {
    match status {
        UriStatus::New => "NEW",
        UriStatus::Ok => "OK",
        UriStatus::Error => "ERR",
        UriStatus::Backoff => "WAIT",
        UriStatus::Disabled => "OFF",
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
                f.object_count.to_string(),
                status_label(display_status(f.enabled, f.status)).to_string(),
            ]
        })
        .collect();

    table(
        &["ID", "URL", "SCHEDULE", "LAST", "NEXT", "OBJECTS", "ST"],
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
///   `last_error`, because `Uris::update` deliberately does not touch them.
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
                t.usage.to_string(),
                t.description.clone().unwrap_or_default(),
            ]
        })
        .collect();

    // USED is what makes the vocabulary reviewable: a topic nobody has applied
    // is a topic to rename or delete, and there is no other way to tell one
    // from a topic in daily use.
    table(&["NAME", "SLUG", "USED", "DESCRIPTION"], &rows);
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
    table(&["PRIO", "FIELD", "TYPE", "VALUE", "VALIDATION"], &rows);
}

fn flatten_rules(rules: &[ExtractRule], depth: usize, rows: &mut Vec<[String; 5]>) {
    for rule in rules {
        let indent = "  ".repeat(depth);
        rows.push([
            // A narrowing rule assigns nothing, so it orders nothing — the
            // validator refuses a priority there. Printing a number on those
            // rows would suggest an ordering that is not happening.
            if rule.rules.is_empty() {
                format!("{}", rule.priority)
            } else {
                "·".into()
            },
            format!("{indent}{}", rule.field.as_deref().unwrap_or("·")),
            rule.kind.as_str().to_string(),
            truncate(&rule.value, 50),
            rule.validation
                .as_deref()
                .map(|v| truncate(v, 24))
                .unwrap_or_default(),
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
                ago(h.object.published_at().or(Some(h.object.fetched_at))),
                truncate(h.object.title(), 70),
                h.object.url().to_string(),
            ]
        })
        .collect();

    table(&["SCORE", "WHEN", "TITLE", "URL"], &rows);
}

/// Objects as a table: when, headline, link.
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
/// `object list` still said "No objects. Track a feed…" for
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
pub fn print_objects(objects: &[Object], filtered: bool) {
    if objects.is_empty() {
        print_empty(
            filtered,
            "No objects. Track a feed with `rssa feed create <url>`.",
        );
        return;
    }

    let rows: Vec<[String; _]> = objects
        .iter()
        .map(|o| {
            [
                ago(o.published_at().or(Some(o.fetched_at))),
                truncate(o.title(), 70),
                o.url().to_string(),
            ]
        })
        .collect();

    table(&["WHEN", "TITLE", "URL"], &rows);
}

/// One object in full.
///
/// Not a table: this is the verb a reader reaches for to actually *read* the
/// piece, so the body gets the whole width and the metadata sits above it in
/// the order it is usually wanted.
///
/// The named properties come first because they are what a reader of an article
/// expects; **every other declared property is then printed too**, because a
/// type is declared at runtime and a printer that only knows the article's
/// eight would show a `person` as a name and nothing else.
pub fn print_object(object: &Object) {
    println!("{}", object.title());
    if !object.url().is_empty() {
        println!("{}", object.url());
    }
    println!();

    let mut facts: Vec<(String, String)> = Vec::new();
    facts.push(("kind".into(), object.kind.clone()));
    if let Some(author) = object.author() {
        facts.push(("author".into(), author.to_string()));
    }
    facts.push((
        "published".into(),
        match object.published_at() {
            Some(at) => format!("{at} ({} ago)", ago(Some(at))),
            None => format!("unknown, fetched {} ago", ago(Some(object.fetched_at))),
        },
    ));
    facts.push(("provenance".into(), join(&object.provenance)));
    if let Some(lang) = object.lang() {
        facts.push(("lang".into(), lang.to_string()));
    }

    // Whatever else the type declared. `title`, `summary` and `content` are
    // shown elsewhere on this screen and would only repeat themselves here.
    const SHOWN: &[&str] = &[
        "title",
        "full_name",
        "name",
        "url",
        "homepage",
        "author",
        "published_at",
        "lang",
        "summary",
        "content",
    ];
    for (name, value) in &object.properties {
        if SHOWN.contains(&name.as_str()) {
            continue;
        }
        facts.push((name.clone(), property(value)));
    }

    let width = facts.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (key, value) in &facts {
        println!("{key:width$}  {value}");
    }

    // The extract stage fills `content`; without it a feed's own summary is all
    // there is. Showing whichever exists beats an empty screen.
    if let Some(body) = object.content().or_else(|| object.summary()) {
        println!();
        println!("{body}");
    }
}

/// A property value on one line.
fn property(value: &rssa_core::entity::PropertyValue) -> String {
    use rssa_core::entity::PropertyValue as V;
    match value {
        V::Text(s) => s.clone(),
        V::Int(n) => n.to_string(),
        V::Float(f) => f.to_string(),
        V::Bool(b) => b.to_string(),
        V::List(items) => items.iter().map(property).collect::<Vec<_>>().join(", "),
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
            // The site's own count: distinct objects its feeds found. Summing
            // the feeds counted a story every section feed carries once each.
            let items: u64 = d.object_count;
            let failing = owned.iter().filter(|f| f.status.is_unhealthy()).count();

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

/// `filtered` is whether the caller narrowed the list — see [`print_empty`].
pub fn print_domains(domains: &[Domain], feeds: &[Feed], filtered: bool) {
    if domains.is_empty() {
        print_empty(
            filtered,
            "No domains. Discover one with `rssa domain scan <host>`.",
        );
        return;
    }

    table(
        &["HOST", "FEEDS", "OBJECTS", "FAILING"],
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
                r.objects_found.to_string(),
                r.objects_new.to_string(),
                r.error.clone().unwrap_or_default(),
            ]
        })
        .collect();

    table(
        &["WHEN", "STATUS", "TRIGGER", "FOUND", "NEW", "ERROR"],
        &rows,
    );
}

/// The runnable jobs, then what they accept.
///
/// The arguments go in a second table rather than a column of the first,
/// because a job takes zero to several of them and folding that into one cell
/// makes the row as tall as the longest parameter list — the layout `table`
/// exists to avoid. Keeping them in a table of their own, keyed by job, means
/// the descriptions still line up across every job rather than being indented
/// into a ragged block.
pub fn print_jobs(jobs: &[Job]) {
    if jobs.is_empty() {
        // Jobs are registered at build time, not configured, so this is not an
        // empty database — it is a build with no job plugins compiled in.
        println!("No jobs are registered in this build.");
        return;
    }

    let rows: Vec<[String; _]> = jobs
        .iter()
        .map(|j| [j.name.clone(), j.description.clone()])
        .collect();
    table(&["JOB", "DESCRIPTION"], &rows);

    let params: Vec<[String; 5]> = jobs
        .iter()
        .flat_map(|j| {
            j.params.iter().map(|p| {
                [
                    j.name.clone(),
                    p.name.clone(),
                    if p.required { "yes" } else { "no" }.to_string(),
                    // Shown in full rather than truncated: a pattern with its
                    // tail cut off is not a pattern, and the server rejects a
                    // value against the whole of it.
                    p.pattern.clone().unwrap_or_else(|| "-".to_string()),
                    p.description.clone(),
                ]
            })
        })
        .collect();

    if !params.is_empty() {
        println!();
        table(
            &["JOB", "ARGUMENT", "REQUIRED", "PATTERN", "DESCRIPTION"],
            &params,
        );
    }
}

/// A job's history. `job` names it, for the line printed when there is none.
///
/// A run is recorded before the job starts, so a row with no `TOOK` and a
/// `running` status is a job still in flight rather than a lost one — and one
/// left `running` across a restart is closed at the next start, which is the
/// only moment nothing can be executing.
pub fn print_job_runs(job: &str, runs: &[JobRunSummary]) {
    if runs.is_empty() {
        println!("No runs of `{job}` recorded yet. Start one with `rssa run {job}`.");
        return;
    }

    let rows: Vec<[String; _]> = runs
        .iter()
        .map(|r| {
            [
                ago(Some(r.started_at)),
                r.status.clone(),
                took(r.started_at, r.finished_at),
                // The summary is the job's own sentence about what it did, so
                // it gets the width; the detail map is left to `--json`.
                truncate(r.summary.as_deref().unwrap_or_default(), 60),
                r.error.clone().unwrap_or_default(),
            ]
        })
        .collect();

    table(&["WHEN", "STATUS", "TOOK", "SUMMARY", "ERROR"], &rows);
}

/// How long a finished run took. `-` while it is still going.
///
/// Clamped at zero: the two timestamps are written by separate statements, and
/// a clock stepping backwards between them would otherwise print a negative
/// duration as a run that finished before it started.
fn took(started: DateTime<Utc>, finished: Option<DateTime<Utc>>) -> String {
    match finished {
        Some(at) => short_duration(at.signed_duration_since(started).num_seconds().max(0)),
        None => "-".to_string(),
    }
}

/// One JSON value on one line.
///
/// A string is printed bare. `Value::to_string` would quote it, so a detail map
/// of `{"feeds": "all"}` read as `feeds: "all"` — punctuation the caller did not
/// type, beside numbers that have none.
pub fn compact_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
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

/// The review queue, one row per value.
pub fn print_mappings(rows: &[rssa_core::model::Mapping]) {
    if rows.is_empty() {
        println!("Nothing to review.");
        return;
    }
    let table_rows: Vec<[String; 7]> = rows
        .iter()
        .map(|m| {
            [
                m.id.to_string(),
                m.property.clone(),
                truncate(&m.input, 32),
                m.decision.as_str().to_string(),
                match (&m.target, &m.kind) {
                    (Some(t), Some(k)) => format!("{k} {t}"),
                    (Some(t), None) => t.to_string(),
                    (None, Some(k)) => format!("{k}?"),
                    (None, None) => m
                        .candidates
                        .first()
                        .map(|c| format!("{} {} ({:.2})", c.kind, c.object, c.score))
                        .unwrap_or_else(|| "·".into()),
                },
                format!("{:.2}", m.score),
                match m.valid {
                    Some(true) => "valid".into(),
                    Some(false) => "invalid".into(),
                    None => format!("· ×{}", m.count),
                },
            ]
        })
        .collect();
    table(
        &[
            "ID",
            "PROPERTY",
            "INPUT",
            "DECISION",
            "TARGET / NEAREST",
            "SCORE",
            "REVIEW",
        ],
        &table_rows,
    );
}

/// One mapping, with what a reviewer needs to decide it.
pub fn print_mapping(m: &rssa_core::model::Mapping) {
    println!("{}  {} = {:?}", m.id, m.property, m.input);
    println!();
    let mut facts: Vec<(String, String)> = vec![
        ("decision".into(), m.decision.as_str().into()),
        ("score".into(), format!("{:.2}", m.score)),
        (
            "review".into(),
            match m.valid {
                Some(true) => "valid".into(),
                Some(false) => "invalid".into(),
                None => "unreviewed".into(),
            },
        ),
        (
            "seen".into(),
            format!("{} time(s) on {} object(s)", m.count, m.sources.len()),
        ),
        ("from".into(), m.source_kind.clone()),
    ];
    if let Some(t) = &m.target {
        facts.push(("target".into(), t.to_string()));
    }
    if let Some(k) = &m.kind {
        facts.push(("kind".into(), k.clone()));
    }
    if let Some(r) = &m.relation {
        facts.push(("relation".into(), r.clone()));
    }
    if let Some(u) = &m.uri {
        facts.push(("uri".into(), u.to_string()));
    }
    if !m.topics.is_empty() {
        facts.push((
            "topics".into(),
            m.topics
                .iter()
                .map(|t| format!("{} ×{}", t.name, t.freq))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    let width = facts.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, v) in &facts {
        println!("{k:>width$}  {v}");
    }
    if !m.candidates.is_empty() {
        println!();
        println!("Nearest objects:");
        for c in &m.candidates {
            println!("  {:.2}  {}  {}", c.score, c.kind, c.object);
        }
    }
    println!();
    println!(
        "Review with: rssa mapping review {} --valid --target <object>   (or --kind <type>, or --invalid)",
        m.id
    );
}

pub fn print_classifier(s: &rssa_core::model::ClassifierStatus) {
    println!("vector space   {}", s.space);
    println!(
        "queue          {} unreviewed, {} valid, {} invalid",
        s.unreviewed, s.valid, s.invalid
    );
    if s.unembedded > 0 {
        println!(
            "unembedded     {} object(s) — run `rssa classifier reindex`",
            s.unembedded
        );
    }
    println!();
    let rows: Vec<[String; 5]> = s
        .models
        .iter()
        .map(|m| {
            [
                m.decision.as_str().to_string(),
                if m.is_trained() {
                    "trained".into()
                } else {
                    "untrained".into()
                },
                m.samples.to_string(),
                if m.is_trained() {
                    format!("{:.2}", m.accuracy)
                } else {
                    "·".into()
                },
                if m.is_trained() {
                    format!("{:.2}", m.threshold)
                } else {
                    "·".into()
                },
            ]
        })
        .collect();
    table(
        &["DECISION", "STATE", "SAMPLES", "ACCURACY", "THRESHOLD"],
        &rows,
    );
}

pub fn print_training(r: &rssa_core::model::TrainReport) {
    for o in &r.outcomes {
        match (&o.accuracy, o.promoted) {
            (Some(a), true) => println!(
                "{}: fitted on {} reviewed row(s), held-out accuracy {:.2} — promoted",
                o.decision.as_str(),
                o.samples,
                a
            ),
            (Some(a), false) => println!(
                "{}: fitted on {} row(s), held-out accuracy {:.2} — kept the live model ({})",
                o.decision.as_str(),
                o.samples,
                a,
                o.reason.as_deref().unwrap_or("")
            ),
            (None, _) => println!(
                "{}: not trained — {}",
                o.decision.as_str(),
                o.reason.as_deref().unwrap_or("nothing to learn from")
            ),
        }
    }
}

/// What crawls collected, most recent first.
pub fn print_events(events: &[rssa_core::model::Event]) {
    if events.is_empty() {
        println!("Nothing collected yet.");
        return;
    }
    let rows: Vec<[String; 4]> = events
        .iter()
        .map(|e| {
            [
                ago(Some(e.collected)),
                e.published
                    .map(|p| ago(Some(p)))
                    .unwrap_or_else(|| "·".into()),
                truncate(&e.title, 60),
                truncate(&e.url, 50),
            ]
        })
        .collect();
    table(&["COLLECTED", "PUBLISHED", "TITLE", "URL"], &rows);
}
