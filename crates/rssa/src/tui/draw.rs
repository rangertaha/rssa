//! Rendering.
//!
//! The layout is htop's: meters at the top, a dense table in the middle, an
//! F-key footer at the bottom.

use super::app::{App, Confirm, ItemsSource, LogLevel, Mode, View};
use crate::cli::format::{ago, status_label, truncate, until};
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Gauge, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::Frame;
use rssa_core::model::{display_status, SourceStatus};

pub fn render(frame: &mut Frame, app: &mut App) {
    let area = frame.area();

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(6), // header meters
            Constraint::Min(3),    // the table
            Constraint::Length(1), // status line
            Constraint::Length(1), // F-key footer
        ])
        .split(area);

    header(frame, app, chunks[0]);
    body(frame, app, chunks[1]);
    status_line(frame, app, chunks[2]);
    footer(frame, app, chunks[3]);

    // The reader is drawn outside the match because it answers back: only the
    // renderer knows how many lines the article wraps to at this width, so it
    // is the renderer that clamps the scroll.
    if let Mode::Reading { scroll, .. } = app.mode {
        let clamped = pager(frame, app, scroll, area);
        if let Mode::Reading { scroll, .. } = &mut app.mode {
            *scroll = clamped;
        }
        return;
    }

    // Same for the help, and for the same reason: clamping only inside the
    // renderer left the mode holding a scroll far past the end, so pressing
    // Space a few times and then PageUp painted identical frames until the
    // stored number came back into range — the keys looked broken.
    if let Mode::Help { scroll } = app.mode {
        let clamped = help_overlay(frame, scroll, area);
        if let Mode::Help { scroll } = &mut app.mode {
            *scroll = clamped;
        }
        return;
    }

    match &app.mode {
        Mode::Confirming(confirm) => confirm_overlay(frame, confirm, area),
        Mode::Prompt(prompt) => prompt_overlay(frame, prompt, area),
        Mode::Tagging { item, cursor, .. } => tag_overlay(frame, app, item, *cursor, area),
        _ => {}
    }
}

/// The htop-style meters.
fn header(frame: &mut Frame, app: &App, area: Rect) {
    let m = &app.metrics;

    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            format!(" rssa {} ", env!("CARGO_PKG_VERSION")),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .title_top(
            Line::from(Span::styled(
                format!(
                    " {} {} — up {} ",
                    if app.connected { "●" } else { "○" },
                    app.client.server(),
                    humanize(app.uptime())
                ),
                Style::default().fg(if app.connected {
                    Color::Green
                } else {
                    Color::Red
                }),
            ))
            .right_aligned(),
        );

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    // Row 1: fetches in flight, and queue depth.
    let cols = split_two(rows[0]);
    meter(
        frame,
        cols[0],
        "Fetch",
        m.fetches_active as f64 / m.fetches_limit.max(1) as f64,
        &format!("{}/{}", m.fetches_active, m.fetches_limit),
        Color::Green,
    );
    // A filling queue is the signal that the engine is undersized, so it turns
    // yellow then red well before it starts dropping jobs.
    let queue_ratio = m.queue_depth as f64 / m.queue_capacity.max(1) as f64;
    meter(
        frame,
        cols[1],
        "Queue",
        queue_ratio,
        &format!("{}/{}", m.queue_depth, m.queue_capacity),
        match queue_ratio {
            r if r > 0.75 => Color::Red,
            r if r > 0.4 => Color::Yellow,
            _ => Color::Blue,
        },
    );

    // Row 2: throughput and error rate.
    let cols = split_two(rows[1]);
    meter(
        frame,
        cols[0],
        "Items/min",
        (m.items_per_min / 100.0).min(1.0),
        &format!("{:.0}", m.items_per_min),
        Color::Magenta,
    );
    meter(
        frame,
        cols[1],
        "Errors",
        m.error_rate,
        &format!("{:.1}%", m.error_rate * 100.0),
        if m.error_rate > 0.1 {
            Color::Red
        } else {
            Color::DarkGray
        },
    );

    // Row 3: the counts.
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Feeds ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                m.sources_total.to_string(),
                Style::default().fg(Color::White),
            ),
            Span::styled(" · ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{} failing", m.sources_failing),
                Style::default().fg(if m.sources_failing > 0 {
                    Color::Red
                } else {
                    Color::DarkGray
                }),
            ),
            Span::styled(" · ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{} backoff", m.sources_backoff),
                Style::default().fg(if m.sources_backoff > 0 {
                    Color::Yellow
                } else {
                    Color::DarkGray
                }),
            ),
            Span::styled("      Items ", Style::default().fg(Color::DarkGray)),
            Span::styled(thousands(m.items_total), Style::default().fg(Color::White)),
        ])),
        rows[2],
    );

    // Row 4: the view tabs.
    let mut spans = Vec::new();
    for view in View::ALL {
        let active = view == app.view;
        spans.push(Span::styled(
            format!(" {} ", view.title()),
            if active {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            },
        ));
    }
    if let Some(scope) = &app.scoped_feed {
        spans.push(Span::styled(
            format!("  scoped to {}  ", truncate(scope, 40)),
            Style::default().fg(Color::Yellow),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), rows[3]);
}

fn split_two(area: Rect) -> std::rc::Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area)
}

fn meter(frame: &mut Frame, area: Rect, label: &str, ratio: f64, value: &str, color: Color) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(11), Constraint::Min(10)])
        .split(area);

    frame.render_widget(
        Paragraph::new(Span::styled(label, Style::default().fg(Color::DarkGray))),
        cols[0],
    );
    frame.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(color))
            .ratio(ratio.clamp(0.0, 1.0))
            .label(Span::styled(value, Style::default().fg(Color::White))),
        cols[1],
    );
}

fn body(frame: &mut Frame, app: &mut App, area: Rect) {
    match app.view {
        View::Feeds => feeds_table(frame, app, area),
        View::Items => items_table(frame, app, area),
        View::Domains => domains_table(frame, app, area),
        View::Topics => topics_table(frame, app, area),
        View::Plugins => plugins_table(frame, app, area),
        View::Log => log_view(frame, app, area),
    }
}

fn table_block(title: String) -> Block<'static> {
    Block::default().borders(Borders::ALL).title(title)
}

fn selected_state(selected: usize) -> TableState {
    let mut state = TableState::default();
    state.select(Some(selected));
    state
}

fn feeds_table(frame: &mut Frame, app: &mut App, area: Rect) {
    let feeds = app.visible_feeds();

    if feeds.is_empty() {
        let message = if app.filter.is_empty() {
            "No feeds tracked.\n\nAdd one with:  rssa feed create <url> -s '@hourly'"
        } else {
            "No feeds match the filter.\n\nPress Esc to clear it."
        };
        frame.render_widget(
            Paragraph::new(message)
                .alignment(Alignment::Center)
                .block(table_block(" Feeds ".into()))
                .style(Style::default().fg(Color::DarkGray)),
            area,
        );
        return;
    }

    // Tree mode reorders the same rows and hands back a depth for each; flat
    // mode is every row at depth zero, which renders exactly as it always did.
    let ordered: Vec<(usize, &rssa_client::Feed)> = if app.tree {
        app.visible_feeds_tree()
    } else {
        feeds.iter().map(|f| (0, *f)).collect()
    };

    let rows: Vec<[Cell; _]> = ordered
        .iter()
        .map(|(depth, f)| {
            let (status_text, status_color) = status_style(display_status(f.enabled, f.status));
            // A discovered child is indented one step under its parent, which is
            // the DOMAIN -> URI -> URI chain made visible. Indenting by the real
            // depth rather than by "has a parent" is what makes a grandchild sit
            // deeper than its parent instead of level with it.
            let indent = if *depth > 0 {
                format!("{}└ ", "  ".repeat(*depth))
            } else {
                String::new()
            };

            [
                Cell::from(f.id.clone()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(format!("{indent}{}", super::app::short_url(&f.url))),
                Cell::from(f.schedules.join(",")).style(Style::default().fg(Color::Blue)),
                Cell::from(ago(f.last_run)).style(Style::default().fg(Color::DarkGray)),
                // For a backed-off feed the useful number is when it returns,
                // not when its schedule would otherwise have fired.
                Cell::from(until(f.backoff_until.or(f.next_run))).style(Style::default().fg(
                    if f.backoff_until.is_some() {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    },
                )),
                Cell::from(f.item_count.to_string()),
                // A fetch in flight outranks the stored status: an
                // htop-shaped display is opened to see what is happening NOW,
                // and the stored status describes the last run, not this one.
                if app.is_running(&f.id) {
                    Cell::from("RUN").style(
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Cell::from(status_text).style(Style::default().fg(status_color))
                },
            ]
        })
        .collect();

    let title = format!(
        " Feeds ({}{})  sort:{}{} ",
        feeds.len(),
        if app.filter.is_empty() {
            String::new()
        } else {
            format!("/{}", app.feeds.len())
        },
        app.sort.label(),
        if app.sort_reversed { "↑" } else { "↓" }
    );

    let table = table(
        rows,
        [
            Constraint::Length(10),
            Constraint::Min(30),
            Constraint::Length(16),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Length(5),
        ],
        ["ID", "FEED", "SCHEDULE", "LAST", "NEXT", "ITEMS", "ST"],
    )
    .block(table_block(title))
    .row_highlight_style(
        Style::default()
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(table, area, &mut selected_state(app.selected));
}

fn items_table(frame: &mut Frame, app: &mut App, area: Rect) {
    let items = app.visible_items();

    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(items_empty_reason(app))
                .alignment(Alignment::Center)
                .block(table_block(" Items ".into()))
                .style(Style::default().fg(Color::DarkGray)),
            area,
        );
        return;
    }

    let rows: Vec<[Cell; _]> = items
        .iter()
        .map(|i| {
            let style = if i.read {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default().fg(Color::White)
            };
            [
                // Mutt's flag column: `N` for a new article, `*` for one
                // you have flagged, both when both. Two characters that tell
                // you the state of a row without reading anything else.
                Cell::from(format!(
                    "{}{}",
                    if i.read { " " } else { "N" },
                    if i.starred { "*" } else { " " }
                ))
                .style(if i.starred {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::Cyan)
                }),
                Cell::from(ago(i.published_at.or(Some(i.fetched_at))))
                    .style(Style::default().fg(Color::DarkGray)),
                Cell::from(i.title.clone()).style(style),
                // The item's tags, resolved to names. Shown because a tag
                // you cannot see is a tag you will apply twice.
                Cell::from(topic_names(app, i)).style(Style::default().fg(Color::Green)),
                Cell::from(i.provenance.join(",")).style(Style::default().fg(Color::DarkGray)),
            ]
        })
        .collect();

    let table = table(
        rows,
        [
            Constraint::Length(2),
            Constraint::Length(6),
            Constraint::Min(30),
            Constraint::Length(16),
            Constraint::Length(12),
        ],
        ["", "WHEN", "TITLE", "TOPICS", "VIA"],
    )
    .block(table_block(index_title(app, items.len())))
    .row_highlight_style(
        Style::default()
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(table, area, &mut selected_state(app.selected));
}

/// What the index is showing, the way mutt names the open mailbox.
///
/// The feed you drilled into, or the search you ran, or everything — with the
/// unread count, which is the number a reader actually looks for.
fn index_title(app: &App, shown: usize) -> String {
    let unread = app.visible_items().iter().filter(|i| !i.read).count();

    let what = match &app.items_showing {
        ItemsSource::Search(q) => format!("search: {q}"),
        ItemsSource::Recent => match app.scoped_feed.as_deref() {
            Some(id) => app
                .feeds
                .iter()
                .find(|f| f.id == id)
                .map(|f| {
                    f.title
                        .clone()
                        .unwrap_or_else(|| super::app::short_url(&f.url))
                })
                .unwrap_or_else(|| "feed".to_string()),
            None => "all feeds".to_string(),
        },
    };

    format!(" {what} — {shown} items, {unread} new ")
}

/// An item's topics as names, in the order the topic list holds them.
///
/// The item stores ids; the names live on `app.topics`, which the same refresh
/// loads. A tag whose topic has been deleted simply does not appear, which is
/// the truth — the delete took it off the item too.
fn topic_names(app: &App, item: &rssa_core::model::Item) -> String {
    app.topics
        .iter()
        .filter(|t| item.topics.contains(&t.id))
        .map(|t| t.name.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

fn domains_table(frame: &mut Frame, app: &mut App, area: Rect) {
    // Grouped by the domain record each feed points at, which is the relation
    // the store already maintains. The aggregate is only as trustworthy as the
    // join, and no rule over URL text reproduces this one.
    let groups = app.domain_groups();

    let rows: Vec<[Cell; _]> = groups
        .iter()
        .map(|(host, feeds)| {
            let items: u64 = feeds.iter().map(|f| f.item_count).sum();
            let failing = feeds
                .iter()
                .filter(|f| matches!(f.status, SourceStatus::Error | SourceStatus::Backoff))
                .count();

            [
                Cell::from(host.clone()),
                Cell::from(feeds.len().to_string()),
                Cell::from(items.to_string()),
                Cell::from(if failing > 0 {
                    failing.to_string()
                } else {
                    "-".into()
                })
                .style(Style::default().fg(if failing > 0 {
                    Color::Red
                } else {
                    Color::DarkGray
                })),
            ]
        })
        .collect();

    let table = table(
        rows,
        [
            Constraint::Min(30),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(8),
        ],
        ["DOMAIN", "FEEDS", "ITEMS", "FAILING"],
    )
    .block(table_block(format!(" Domains ({}) ", groups.len())))
    .row_highlight_style(
        Style::default()
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(table, area, &mut selected_state(app.selected));
}

/// A plugin's health as a short cell and the colour it should be drawn in.
///
/// The reason is not shown here — the column is ten characters wide — but a
/// plugin that is not `ok` is coloured, which is what makes it findable on a
/// screen of thirty. `rssa plugin list` prints the reason.
fn health_cell(health: &rssa_core::plugin::Health) -> (&'static str, Color) {
    use rssa_core::plugin::Health;
    match health {
        Health::Ok => ("ok", Color::Green),
        Health::Degraded { .. } => ("degraded", Color::Yellow),
        Health::Down { .. } => ("down", Color::Red),
    }
}

fn topics_table(frame: &mut Frame, app: &mut App, area: Rect) {
    let rows: Vec<[Cell; _]> = app
        .topics
        .iter()
        .map(|t| {
            [
                Cell::from(t.name.clone()),
                Cell::from(t.slug.clone()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(t.description.clone().unwrap_or_default())
                    .style(Style::default().fg(Color::Gray)),
            ]
        })
        .collect();

    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No topics yet. Press n to add one.")
                .block(table_block(" Topics ".to_string())),
            area,
        );
        return;
    }

    let table = table(
        rows,
        [
            Constraint::Length(24),
            Constraint::Length(24),
            Constraint::Min(20),
        ],
        ["NAME", "SLUG", "DESCRIPTION"],
    )
    .block(table_block(format!(" Topics ({}) ", app.topics.len())))
    .row_highlight_style(
        Style::default()
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(table, area, &mut selected_state(app.selected));
}

fn plugins_table(frame: &mut Frame, app: &mut App, area: Rect) {
    let rows: Vec<[Cell; _]> = app
        .plugins
        .iter()
        .map(|p| {
            [
                Cell::from(p.kind.as_str()).style(Style::default().fg(Color::Blue)),
                Cell::from(p.name.clone()),
                Cell::from(p.version.clone()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(if p.enabled { "on" } else { "off" }).style(Style::default().fg(
                    if p.enabled {
                        Color::Green
                    } else {
                        Color::DarkGray
                    },
                )),
                // Health belongs in the htop-shaped view above all others: a
                // NATS exporter that cannot reach its broker is exactly what
                // this screen is for. `PluginInfo::health` was carried all the
                // way here from `Exporter::health()` and then not drawn.
                {
                    let (text, color) = health_cell(&p.health);
                    Cell::from(text).style(Style::default().fg(color))
                },
                Cell::from(p.description.clone()).style(Style::default().fg(Color::Gray)),
            ]
        })
        .collect();

    let table = table(
        rows,
        [
            Constraint::Length(11),
            Constraint::Length(14),
            Constraint::Length(8),
            Constraint::Length(4),
            Constraint::Length(10),
            Constraint::Min(20),
        ],
        ["KIND", "NAME", "VERSION", "ON", "HEALTH", "DESCRIPTION"],
    )
    .block(table_block(format!(" Plugins ({}) ", app.plugins.len())))
    .row_highlight_style(
        Style::default()
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(table, area, &mut selected_state(app.selected));
}

fn log_view(frame: &mut Frame, app: &mut App, area: Rect) {
    let lines: Vec<Line> = app
        .log
        .iter()
        .map(|line| {
            let color = match line.level {
                LogLevel::Info => Color::Gray,
                LogLevel::Warn => Color::Yellow,
                LogLevel::Error => Color::Red,
            };
            Line::from(vec![
                Span::styled(
                    line.at.format("%H:%M:%S ").to_string(),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(line.text.clone(), Style::default().fg(color)),
            ])
        })
        .collect();

    // A window around the cursor, not an unconditional tail.
    //
    // The tail was all this ever drew, while `row_count` reported `log.len()`
    // — so j/k/g/G/PgUp all moved a selection that was neither shown nor used,
    // and 250 of the 256 buffered lines were unreachable on a 24-row terminal.
    // The help overlay advertises those keys for every view.
    let height = (area.height.saturating_sub(2) as usize).max(1);
    let skip = app
        .selected
        .saturating_sub(height - 1)
        .min(lines.len().saturating_sub(height));

    let cursor = app.selected.saturating_sub(skip);
    let windowed: Vec<Line> = lines
        .into_iter()
        .skip(skip)
        .take(height)
        .enumerate()
        .map(|(i, line)| {
            if i == cursor {
                line.style(
                    Style::default()
                        .bg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                line
            }
        })
        .collect();

    frame.render_widget(
        Paragraph::new(windowed).block(table_block(format!(
            " Log ({}/{}) ",
            (app.selected + 1).min(app.log.len().max(1)),
            app.log.len()
        ))),
        area,
    );
}

/// A table whose rows, widths and headers cannot disagree.
///
/// `N` is the column count, and it is a const parameter for the same reason the
/// CLI's `format::table` takes one: three parallel lists kept in step by
/// remembering is how `rssa plugin list` came to print `ENABLED` over the
/// yes/no column and `DESCRIPTION` over the plugin's health, for the entire
/// life of the health feature, with nothing failing. Ratatui zips cells against
/// widths and silently drops the remainder, so the same mistake here would be
/// just as quiet.
///
/// The CLI half of that feature was fixed by making the arity a compile error.
/// This is the other half, and it is here because the fix was applied to the
/// file the author was editing rather than to the class.
fn table<const N: usize>(
    rows: Vec<[Cell<'static>; N]>,
    widths: [Constraint; N],
    headers: [&str; N],
) -> Table<'static> {
    Table::new(rows.into_iter().map(Row::new), widths).header(header_row(headers))
}

fn header_row<const N: usize>(labels: [&str; N]) -> Row<'static> {
    Row::new(labels.map(|l| Cell::from(l.to_string()))).style(
        Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD),
    )
}

/// Why the Items list is empty, which is not always "there are no items".
///
/// It used to say "No items yet." whichever it was. A search with no hits
/// leaves the list empty and pinned — neither the 30-second resync nor
/// `ItemsStored` reloads it while a search is showing — and the "0 results"
/// status expires after five seconds. What was left on screen told a user with
/// thousands of stored items that the database was empty, with no hint that a
/// search was still in force or that Esc would clear it.
fn items_empty_reason(app: &App) -> String {
    match &app.items_showing {
        ItemsSource::Search(q) => format!("No items match \"{q}\". Esc to clear the search."),
        ItemsSource::Recent if !app.filter.is_empty() => {
            format!(
                "No items match \"{}\". Esc to clear the filter.",
                app.filter
            )
        }
        ItemsSource::Recent => "No items yet.".to_string(),
    }
}

fn status_style(status: SourceStatus) -> (&'static str, Color) {
    match status {
        SourceStatus::Ok => (status_label(status), Color::Green),
        SourceStatus::Error => (status_label(status), Color::Red),
        SourceStatus::Backoff => (status_label(status), Color::Yellow),
        SourceStatus::New => (status_label(status), Color::Blue),
        SourceStatus::Disabled => (status_label(status), Color::DarkGray),
    }
}

fn status_line(frame: &mut Frame, app: &App, area: Rect) {
    let line = match (&app.mode, &app.status) {
        (Mode::Filtering, _) => Line::from(vec![
            Span::styled("Filter: ", Style::default().fg(Color::Yellow)),
            Span::styled(app.filter.clone(), Style::default().fg(Color::White)),
            Span::styled("█", Style::default().fg(Color::Yellow)),
        ]),
        (Mode::Searching, _) => Line::from(vec![
            Span::styled("Search: ", Style::default().fg(Color::Magenta)),
            Span::styled(app.filter.clone(), Style::default().fg(Color::White)),
            Span::styled("█", Style::default().fg(Color::Magenta)),
        ]),
        (_, Some((text, _))) => Line::from(Span::styled(
            text.clone(),
            Style::default().fg(Color::Yellow),
        )),
        _ if !app.filter.is_empty() => Line::from(vec![
            Span::styled("filtered: ", Style::default().fg(Color::DarkGray)),
            Span::styled(app.filter.clone(), Style::default().fg(Color::Yellow)),
            Span::styled("  (Esc clears)", Style::default().fg(Color::DarkGray)),
        ]),
        _ => Line::from(""),
    };

    frame.render_widget(Paragraph::new(line), area);
}

fn footer(frame: &mut Frame, app: &App, area: Rect) {
    // Only the keys that actually act in THIS view.
    //
    // The footer used to advertise F7/F8/F9 everywhere. They were once
    // dispatched everywhere too — and acted on a feed that was not on screen.
    // Gating the actions without gating the footer would have swapped a loud
    // wrong action for a silent dead key, which is not an improvement.
    let keys: &[(&str, &str)] = match app.view {
        View::Feeds => &[
            ("F1", "Help"),
            ("F3", "Search"),
            ("F4", "Filter"),
            ("F5", "Tree"),
            ("F6", "Sort"),
            ("F7", "Fetch"),
            ("F8", "Toggle"),
            ("F9", "Del"),
            ("F10", "Quit"),
        ],
        View::Items => &[
            ("F1", "Help"),
            ("F3", "Search"),
            ("F4", "Filter"),
            ("Enter", "Read"),
            ("t", "Tag"),
            ("m", "Read/Unread"),
            ("*", "Star"),
            ("o", "Open"),
            ("F10", "Quit"),
        ],
        View::Topics => &[
            ("F1", "Help"),
            ("n", "New"),
            ("e", "Describe"),
            ("F9", "Del"),
            ("Tab", "View"),
            ("F10", "Quit"),
        ],
        View::Domains | View::Plugins | View::Log => &[
            ("F1", "Help"),
            ("F3", "Search"),
            ("F4", "Filter"),
            ("Tab", "View"),
            ("F10", "Quit"),
        ],
    };

    let mut spans = Vec::new();
    for (key, label) in keys {
        spans.push(Span::styled(
            *key,
            Style::default().fg(Color::White).bg(Color::Black),
        ));
        spans.push(Span::styled(
            format!("{label} "),
            Style::default().fg(Color::Black).bg(Color::Cyan),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The key list, full screen and scrollable. Returns the scroll it used.
///
/// It used to be an overlay at 70% by 80% of the terminal with no scroll and no
/// cursor, and the text is forty lines: on 80x24 it showed the first dozen keys
/// and silently cut everything else — the Items block, the Topics block, the
/// reader's own keys, and the line telling you how to close it. `log_view` and
/// the tag picker window their content for exactly this reason; help did not.
/// Full screen buys ten more lines, and the scroll covers the rest at any size.
fn help_overlay(frame: &mut Frame, scroll: u16, area: Rect) -> u16 {
    frame.render_widget(Clear, area);

    let text = vec![
        Line::from(Span::styled(
            "rssa — keys",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("  Tab / Shift-Tab   next / previous view"),
        Line::from("  ↑ ↓ / k j         move"),
        Line::from("  PgUp PgDn         page"),
        Line::from("  Home End / g G    first / last"),
        Line::from("  Enter             drill in (feed → its items, item → read)"),
        Line::from("  q / Esc           back out one level (q quits at the top)"),
        Line::from(""),
        Line::from(Span::styled(
            "  Feeds view only",
            Style::default().fg(Color::Green),
        )),
        Line::from("  F5 / t            tree view (domain → uri → uri)"),
        Line::from("  F6 / s            cycle sort column"),
        Line::from("  r                 reverse the sort"),
        Line::from("  F7 / f            fetch now"),
        Line::from("  F8 / e            enable / disable"),
        Line::from("  F9 / d            delete (asks first)"),
        Line::from(""),
        Line::from(Span::styled(
            "  Items view only",
            Style::default().fg(Color::Green),
        )),
        Line::from("  m                 mark read / unread"),
        Line::from("  *                 star"),
        Line::from("  o                 open in $BROWSER"),
        Line::from("  t                 choose this item's topics"),
        Line::from(""),
        Line::from(Span::styled(
            "  Topics view only",
            Style::default().fg(Color::Green),
        )),
        Line::from("  n                 new topic"),
        Line::from("  e                 edit its description"),
        Line::from("  F9 / d            delete (asks first)"),
        Line::from(""),
        Line::from("  F3 / /            search"),
        Line::from("  F4                filter"),
        Line::from("  F1 / ?            this help"),
        Line::from("  F10               quit from anywhere"),
        Line::from(""),
        Line::from(Span::styled(
            "  Reading an item",
            Style::default().fg(Color::Green),
        )),
        Line::from("  Space / -         page down / up"),
        Line::from("  J / K             next / previous article"),
        Line::from("  o                 open in $BROWSER"),
        Line::from("  t                 topics"),
        Line::from(""),
        Line::from(Span::styled(
            "  j/k or Space to scroll · any other key closes",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let paragraph = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(" Help "))
        .wrap(Wrap { trim: false });

    // Clamped by the renderer, for the reason the reader is: only here is the
    // wrapped height at this width known. Measured at the inner width, whose
    // two border rows cancel the two the viewport spends.
    let total = paragraph.line_count(area.width.saturating_sub(2)) as u16;
    let scroll = scroll.min(total.saturating_sub(area.height));

    frame.render_widget(paragraph.scroll((scroll, 0)), area);
    scroll
}

/// The pager: one article, full screen, scrolled.
///
/// Full screen rather than a centred box, because reading is what this view is
/// for and a reader that leaves a fifth of the terminal showing the list behind
/// it is a dialog, not a pager. Mutt gets this right and it is worth copying:
/// the index is a place you are, the pager is a place you go.
/// The full-screen reader. Returns the scroll it actually used.
///
/// It clamps: `Paragraph::scroll` silently drops that many lines, so a Space
/// past the end of a two-line summary left the reader showing a border and a
/// title and nothing else, with no way to tell that from an article whose body
/// was not stored. Only this function knows the wrapped line count for this
/// width, so the clamped value goes back to the caller rather than being
/// guessed at in the key handler.
fn pager(frame: &mut Frame, app: &App, scroll: u16, area: Rect) -> u16 {
    let Some(item) = app.focused_item() else {
        // The item was pruned, or scrolled out of the loaded window, while it
        // was open. Say so rather than rendering an empty box — and above all
        // rather than quietly showing whatever article now occupies this row.
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new("This item is no longer in the list.\n\nq to go back.")
                .block(Block::default().borders(Borders::ALL).title(" Reader "))
                .wrap(Wrap { trim: false }),
            area,
        );
        return 0;
    };
    frame.render_widget(Clear, area);

    let mut text = vec![
        Line::from(Span::styled(
            item.title.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            item.url.clone(),
            Style::default().fg(Color::Blue),
        )),
    ];

    let mut meta = Vec::new();
    if let Some(author) = &item.author {
        meta.push(format!("by {author}"));
    }
    if let Some(published) = item.published_at {
        meta.push(ago(Some(published)));
    }
    if !item.provenance.is_empty() {
        meta.push(format!("via {}", item.provenance.join(", ")));
    }
    if let Some(lang) = &item.lang {
        meta.push(lang.clone());
    }
    if !meta.is_empty() {
        text.push(Line::from(Span::styled(
            meta.join("  ·  "),
            Style::default().fg(Color::DarkGray),
        )));
    }

    text.push(Line::from(""));
    let body = item
        .content
        .as_deref()
        .or(item.summary.as_deref())
        .unwrap_or("(no content stored — press o to open it in a browser)");
    for line in body.lines() {
        text.push(Line::from(line.to_string()));
    }

    // Where in the feed this article is, the way mutt names the message.
    let position = app
        .visible_items()
        .iter()
        .position(|i| i.id == item.id)
        .map(|at| format!(" {}/{} ", at + 1, app.visible_items().len()))
        .unwrap_or_default();

    let paragraph = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(format!(
            "{position}— q back · Space page · J/K next/prev · o open · t tag "
        )))
        .wrap(Wrap { trim: true });

    // The last page, and no further.
    //
    // Measured at the INNER width: `line_count` wraps at the width it is given
    // and only adds the block's two *vertical* rows, while the text is rendered
    // into `block.inner(area)`, two columns narrower. Passing `area.width` made
    // the article measure shorter than it renders — 195 lines against a real
    // 200 — and the clamp then stopped five lines from the end, with no
    // indication the text continued.
    //
    // The two border rows `line_count` adds are the same two the viewport
    // spends, so they cancel: the maximum scroll is the wrapped height less the
    // pane's, and an article shorter than the pane cannot scroll at all.
    let total = paragraph.line_count(area.width.saturating_sub(2)) as u16;
    let scroll = scroll.min(total.saturating_sub(area.height));

    frame.render_widget(paragraph.scroll((scroll, 0)), area);
    scroll
}

/// A one-line question with what has been typed so far.
fn prompt_overlay(frame: &mut Frame, prompt: &super::app::Prompt, area: Rect) {
    let area = centered_fixed(area, 60, 5);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                format!("{}_", prompt.buffer),
                Style::default().fg(Color::White),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Enter to save, Esc to cancel",
                Style::default().fg(Color::DarkGray),
            )),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {} ", prompt.kind.label())),
        ),
        area,
    );
}

/// The topic picker: every topic, with the ones this item carries marked.
///
/// The whole list is shown rather than only what is set, because the question
/// a person has open is "which of my tags belong on this?" — and answering it
/// from a list of what is already there is answering a different one.
/// The topic picker.
///
/// Windowed around the cursor. Without that, a vocabulary longer than the
/// terminal drew the first N topics and nothing else: moving past N moved a
/// highlight that had left the screen, and Space toggled a topic the user
/// could not see. `log_view` windows for the same reason.
fn tag_overlay(frame: &mut Frame, app: &App, item: &str, cursor: usize, area: Rect) {
    let carried: Vec<_> = app
        .items
        .iter()
        .find(|i| i.id.as_ref().is_some_and(|k| k.as_str() == item))
        .map(|i| i.topics.clone())
        .unwrap_or_default();

    let height = (app.topics.len() as u16 + 4).min(area.height.saturating_sub(2));
    let area = centered_fixed(area, 50, height.max(5));
    frame.render_widget(Clear, area);

    // Two rows of the box are its borders and two more are the blank line and
    // the hint below the list, so that is what the topics have left.
    let visible = area.height.saturating_sub(4).max(1) as usize;
    let first = cursor.saturating_sub(visible.saturating_sub(1));

    let mut lines: Vec<Line> = Vec::new();
    for (i, topic) in app.topics.iter().enumerate().skip(first).take(visible) {
        let on = carried.contains(&topic.id);
        let mark = if on { "[x] " } else { "[ ] " };
        let style = if i == cursor {
            Style::default()
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD)
        } else if on {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::Gray)
        };
        lines.push(Line::from(Span::styled(
            format!("{mark}{}", topic.name),
            style,
        )));
    }
    lines.push(Line::from(""));
    let hint = if app.topics.len() > visible {
        format!(
            "{}/{} · Space toggles, Esc closes",
            cursor + 1,
            app.topics.len()
        )
    } else {
        "Space toggles, Esc closes".to_string()
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(Color::DarkGray),
    )));

    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" Topics ")),
        area,
    );
}

fn confirm_overlay(frame: &mut Frame, confirm: &Confirm, area: Rect) {
    let text = match confirm {
        Confirm::DeleteTopic { name } => vec![
            Line::from(Span::styled(
                format!("Delete the topic `{name}`?"),
                Style::default().fg(Color::White),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Items keep their other tags; this one comes off them.",
                Style::default().fg(Color::Gray),
            )),
        ],
        Confirm::DeleteFeed { url, .. } => vec![
            Line::from(Span::styled(
                "Delete this feed and every item it produced?",
                Style::default().fg(Color::White),
            )),
            Line::from(""),
            Line::from(Span::styled(
                url.clone(),
                Style::default().fg(Color::Yellow),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "y to confirm, any other key to cancel",
                Style::default().fg(Color::DarkGray),
            )),
        ],
    };

    // Sized to its content, not to a percentage of the screen: a percentage
    // clips the "y to confirm" line on a short terminal, which is the one line
    // the user needs.
    let area = centered_fixed(area, 62, text.len() as u16 + 2);
    frame.render_widget(Clear, area);

    frame.render_widget(
        Paragraph::new(text).alignment(Alignment::Center).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red))
                .title(" Confirm "),
        ),
        area,
    );
}

/// A centred box of a given size, shrunk to fit if the terminal is smaller.
fn centered_fixed(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

// -------------------------------------------------------------------- helpers

fn humanize(duration: std::time::Duration) -> String {
    let s = duration.as_secs();
    match s {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d {:02}h", s / 86400, (s % 86400) / 3600),
    }
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_reads_naturally_at_every_scale() {
        use std::time::Duration;
        assert_eq!(humanize(Duration::from_secs(45)), "45s");
        assert_eq!(humanize(Duration::from_secs(90)), "1m");
        assert_eq!(humanize(Duration::from_secs(3 * 3600 + 4 * 60)), "3h 04m");
        assert_eq!(
            humanize(Duration::from_secs(3 * 86400 + 4 * 3600)),
            "3d 04h"
        );
    }

    #[test]
    fn large_counts_are_grouped() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;
    use crate::tui::app::{App, LogLevel, View};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use rssa_client::{Client, Feed};
    use rssa_core::bus::Metrics;

    fn feed(id: &str, url: &str, items: u64, status: SourceStatus) -> Feed {
        Feed {
            id: id.into(),
            url: url.into(),
            domain: "d1".into(),
            parent: None,
            title: None,
            downloaders: vec!["feed".into()],
            schedules: vec!["@hourly".into()],
            enabled: true,
            status,
            last_run: Some(chrono::Utc::now() - chrono::Duration::minutes(4)),
            next_run: Some(chrono::Utc::now() + chrono::Duration::minutes(56)),
            last_error: None,
            failure_count: 0,
            backoff_until: None,
            item_count: items,
            extract_rules: Vec::new(),
            config: Default::default(),
        }
    }

    fn app() -> App {
        let mut app = App::new(Client::new("http://127.0.0.1:8787", None).unwrap());
        app.feeds = vec![
            feed(
                "f1",
                "https://news.ycombinator.com/rss",
                30,
                SourceStatus::Ok,
            ),
            feed("f2", "https://lobste.rs/rss", 25, SourceStatus::Ok),
            feed(
                "f3",
                "https://example.com/blog/feed.xml",
                0,
                SourceStatus::Error,
            ),
        ];
        app.metrics = Metrics {
            fetches_active: 12,
            fetches_limit: 16,
            queue_depth: 47,
            queue_capacity: 1024,
            items_per_min: 340.0,
            error_rate: 0.021,
            sources_total: 128,
            sources_failing: 3,
            sources_backoff: 1,
            items_total: 1_200_000,
            uptime_secs: 3 * 86400 + 4 * 3600,
        };
        app
    }

    /// Render one frame and return it as text.
    fn frame_text(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();

        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_header_shows_every_meter_and_the_footer_shows_the_f_keys() {
        let mut app = app();
        let text = frame_text(&mut app, 100, 24);

        for expected in [
            "rssa",
            "Fetch",
            "12/16",
            "Queue",
            "47/1024",
            "Items/min",
            "Errors",
        ] {
            assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
        }
        // The counts row.
        assert!(text.contains("128"), "feed count missing:\n{text}");
        assert!(
            text.contains("1,200,000"),
            "item count must be grouped:\n{text}"
        );
        // The htop-style F-key footer.
        for key in ["F1", "F6", "F7", "F10"] {
            assert!(text.contains(key), "missing `{key}` in:\n{text}");
        }
    }

    #[test]
    fn the_feed_table_shows_its_columns_and_rows() {
        let mut app = app();
        let text = frame_text(&mut app, 100, 24);

        for header in ["FEED", "SCHEDULE", "LAST", "NEXT", "ITEMS", "ST"] {
            assert!(
                text.contains(header),
                "missing column `{header}` in:\n{text}"
            );
        }
        assert!(text.contains("news.ycombinator.com/rss"), "{text}");
        assert!(text.contains("@hourly"), "{text}");
        assert!(
            text.contains("ERR"),
            "a failing feed must be visible:\n{text}"
        );
    }

    #[test]
    fn every_view_renders_without_panicking() {
        for view in View::ALL {
            let mut app = app();
            app.view = view;
            app.log(LogLevel::Warn, "something happened".into());
            let text = frame_text(&mut app, 100, 24);
            assert!(!text.is_empty(), "{view:?} rendered nothing");
        }
    }

    #[test]
    fn an_empty_feed_list_explains_what_to_do_instead_of_showing_a_blank_table() {
        let mut app = app();
        app.feeds.clear();
        let text = frame_text(&mut app, 100, 24);
        assert!(
            text.contains("rssa feed create"),
            "must suggest the next step:\n{text}"
        );
    }

    #[test]
    fn a_filter_that_matches_nothing_says_so_and_says_how_to_clear_it() {
        let mut app = app();
        app.filter = "zzzz".into();
        let text = frame_text(&mut app, 100, 24);
        assert!(text.contains("No feeds match"), "{text}");
        assert!(text.contains("Esc"), "{text}");
    }

    #[test]
    fn the_overlays_render() {
        let mut app = app();

        app.mode = Mode::Help { scroll: 0 };
        let help = frame_text(&mut app, 100, 30);
        assert!(help.contains("Help"), "{help}");

        app.mode = Mode::Confirming(Confirm::DeleteFeed {
            id: "f1".into(),
            url: "https://example.com/feed".into(),
        });
        // The instruction line must survive at every height, including a
        // terminal barely tall enough to hold the dialog.
        for height in [30, 14, 10] {
            let confirm = frame_text(&mut app, 100, height);
            assert!(confirm.contains("Delete"), "at {height} rows:\n{confirm}");
            assert!(
                confirm.contains("y to confirm"),
                "the instruction line was clipped at {height} rows:\n{confirm}"
            );
        }
    }

    /// The domain record a feed's `domain` field points at.
    fn domain(id: &str, host: &str) -> rssa_core::model::Domain {
        rssa_core::model::Domain {
            id: id.into(),
            host: host.into(),
            title: None,
            enabled: true,
            tags: Vec::new(),
            created_at: chrono::Utc::now(),
        }
    }

    /// The column a needle starts at, which is how deep the row is indented.
    fn column_of(text: &str, needle: &str) -> usize {
        let line = text
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no row for `{needle}` in:\n{text}"));
        line.find(needle).unwrap()
    }

    #[test]
    fn a_rendered_domain_row_counts_only_its_own_feeds() {
        let mut app = app();
        let mut own = feed("f1", "https://example.com/rss", 3, SourceStatus::Ok);
        own.domain = "d-example".into();
        let mut other = feed("f2", "https://notexample.com/rss", 7, SourceStatus::Ok);
        other.domain = "d-not".into();
        app.feeds = vec![own, other];
        app.domains = vec![
            domain("d-example", "example.com"),
            domain("d-not", "notexample.com"),
        ];
        app.view = View::Domains;

        let text = frame_text(&mut app, 100, 24);

        // `notexample.com/rss` contains `example.com`, so a substring join put
        // both feeds — and both item counts — on the example.com row.
        // The table's cells, with the block's border characters stripped off.
        let cells_of = |line: &str| -> Vec<String> {
            line.trim_matches(|c| c == '│' || c == ' ')
                .split_whitespace()
                .map(str::to_string)
                .collect()
        };

        for (host, feeds, items) in [("example.com", "1", "3"), ("notexample.com", "1", "7")] {
            let row = text
                .lines()
                .find(|l| cells_of(l).first().is_some_and(|c| c == host))
                .unwrap_or_else(|| panic!("no row for {host} in:\n{text}"));
            let cells = cells_of(row);
            assert_eq!(cells[1], feeds, "{host} FEEDS in:\n{text}");
            assert_eq!(cells[2], items, "{host} ITEMS in:\n{text}");
        }
    }

    #[test]
    fn tree_mode_indents_a_grandchild_deeper_than_its_child() {
        let mut app = app();
        let root = feed("f1", "https://example.com/root.xml", 1, SourceStatus::Ok);
        let mut kid = feed("f2", "https://example.com/child.xml", 1, SourceStatus::Ok);
        kid.parent = Some("f1".into());
        let mut grandkid = feed("f3", "https://example.com/grand.xml", 1, SourceStatus::Ok);
        grandkid.parent = Some("f2".into());
        app.feeds = vec![root, kid, grandkid];

        let flat = frame_text(&mut app, 100, 24);
        assert_eq!(
            column_of(&flat, "example.com/root.xml"),
            column_of(&flat, "example.com/grand.xml"),
            "flat mode indents nothing:\n{flat}"
        );

        app.tree = true;
        let text = frame_text(&mut app, 100, 24);
        let root_at = column_of(&text, "example.com/root.xml");
        let kid_at = column_of(&text, "example.com/child.xml");
        let grand_at = column_of(&text, "example.com/grand.xml");

        assert!(
            root_at < kid_at && kid_at < grand_at,
            "each generation needs its own indent, got {root_at}/{kid_at}/{grand_at}:\n{text}"
        );
    }

    #[test]
    fn a_narrow_terminal_still_renders() {
        // Nothing may panic on a cramped window; ratatui will clip.
        let mut app = app();
        for (w, h) in [(40, 12), (20, 8), (200, 60)] {
            let text = frame_text(&mut app, w, h);
            assert!(!text.is_empty(), "{w}x{h} rendered nothing");
        }
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;
    use crate::tui::app::{App, Mode, View};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use rssa_client::Client;
    use rssa_core::model::{Item, Topic};

    fn app() -> App {
        App::new(Client::new("http://127.0.0.1:1", None).unwrap())
    }

    fn item(id: &str, body: &str) -> Item {
        Item {
            id: Some(rssa_core::model::ItemId::new(id)),
            source: rssa_core::model::SourceId::new("1"),
            domain: rssa_core::model::DomainId::new("d1"),
            url: format!("https://example.com/{id}"),
            guid: None,
            fingerprint: id.into(),
            title: "A short story".into(),
            summary: Some(body.into()),
            content: None,
            author: None,
            lang: None,
            published_at: None,
            fetched_at: chrono::Utc::now(),
            categories: Vec::new(),
            topics: Vec::new(),
            media: Vec::new(),
            provenance: Vec::new(),
            read: false,
            starred: false,
            extra: Default::default(),
        }
    }

    fn topic(name: &str) -> Topic {
        Topic {
            id: rssa_core::model::TopicId::new(name),
            name: name.into(),
            slug: name.into(),
            description: None,
            created_at: chrono::Utc::now(),
        }
    }

    fn frame_text(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The reader cannot be scrolled past the end of the article.
    ///
    /// `Paragraph::scroll` simply drops that many lines, so one Space on a
    /// two-line summary left a bordered box with nothing in it — which looks
    /// exactly like an article whose body was never stored, and only `g` or
    /// several `-` got back.
    #[test]
    fn the_reader_will_not_scroll_past_the_article() {
        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", "One short paragraph, and that is all.")];
        app.mode = Mode::Reading {
            item: "i1".into(),
            scroll: 400,
        };

        let text = frame_text(&mut app, 80, 24);
        assert!(
            text.contains("A short story"),
            "the article must still be on screen:\n{text}"
        );
        match app.mode {
            Mode::Reading { scroll, .. } => assert_eq!(
                scroll, 0,
                "an article shorter than the pane cannot scroll at all"
            ),
            ref other => panic!("still reading, surely: {other:?}"),
        }
    }

    /// The end of a long article can actually be reached.
    ///
    /// The clamp measures the article to know where the end is, and it measured
    /// at the pane's full width while the text renders two columns narrower
    /// inside the border. Narrower wrapping makes more lines, so the measure
    /// came up short and the clamp stopped several lines from the end — with
    /// nothing on screen to say the text continued.
    #[test]
    fn the_last_line_of_a_long_article_can_be_reached() {
        // Lines that fit the pane's full width and NOT the width inside its
        // border, so measuring at the wrong one gives a different answer:
        // seventy-nine characters is one row at 80 columns and two at 78.
        let line = "wo ".repeat(25) + "word";
        assert_eq!(line.len(), 79);
        let body: String = (0..120).map(|_| format!("{line}\n")).collect();
        let ending = "THE-VERY-LAST-LINE";
        let body = format!("{body}{ending}\n");

        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", &body)];
        app.mode = Mode::Reading {
            item: "i1".into(),
            scroll: u16::MAX,
        };

        let text = frame_text(&mut app, 80, 24);
        assert!(
            text.contains(ending),
            "scrolling to the end must show the end of the article:\n{text}"
        );
    }

    /// The topic picker windows around its cursor.
    ///
    /// Without it, a vocabulary longer than the terminal drew the first N
    /// topics only: moving past N moved a highlight that had left the screen,
    /// and Space toggled a topic the user could not see.
    #[test]
    fn the_topic_picker_shows_the_topic_under_the_cursor() {
        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", "body")];
        app.topics = (0..40).map(|i| topic(&format!("topic-{i:02}"))).collect();
        app.mode = Mode::Tagging {
            item: "i1".into(),
            cursor: 37,
            reading: None,
        };

        let text = frame_text(&mut app, 80, 24);
        assert!(
            text.contains("topic-37"),
            "the topic under the cursor must be drawn:\n{text}"
        );
        assert!(
            text.contains("38/40"),
            "and the overlay must say where in the list it is:\n{text}"
        );
    }
}

#[cfg(test)]
mod help_tests {
    use super::*;
    use crate::tui::app::{App, Mode};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use rssa_client::Client;

    fn app() -> App {
        App::new(Client::new("http://127.0.0.1:1", None).unwrap())
    }

    fn frame_text(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every key the help claims to document can actually be read.
    ///
    /// The list is forty lines and it was drawn into an overlay sized to a
    /// fraction of the terminal, with no scroll: on 80x24 it showed the first
    /// dozen keys and cut the rest — the Items block, the Topics block, the
    /// reader's own keys, and the line saying how to close it.
    ///
    /// The test that was supposed to cover this asserted the rendered frame
    /// contained "F10", which the F-key FOOTER also prints, outside the
    /// overlay. It passed for a help screen that showed none of it. This one
    /// scrolls to the bottom and looks for text only the help has.
    #[test]
    fn the_whole_key_list_is_reachable_on_a_small_terminal() {
        let mut app = app();

        app.mode = Mode::Help { scroll: 0 };
        let first_page = frame_text(&mut app, 80, 24);
        assert!(
            first_page.contains("Tab / Shift-Tab"),
            "the top must be on the first page:\n{first_page}"
        );

        // Scroll past the end; the renderer clamps to the last page.
        app.mode = Mode::Help { scroll: u16::MAX };
        let last_page = frame_text(&mut app, 80, 24);
        assert!(
            last_page.contains("scroll"),
            "the closing hint is the last line of the help and must be \
             reachable:\n{last_page}"
        );
        assert!(
            !last_page.contains("Tab / Shift-Tab"),
            "and it must really have scrolled:\n{last_page}"
        );
    }
}
