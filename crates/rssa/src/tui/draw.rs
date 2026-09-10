//! Rendering.
//!
//! The layout is htop's: meters at the top, a dense table in the middle, an
//! F-key footer at the bottom.

use super::app::{App, Confirm, EventsSource, LogLevel, Mode, View};
use crate::cli::format::{ago, status_label, truncate, until};
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Gauge, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::Frame;
use rssa_core::model::{display_status, UriStatus};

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

    if let Mode::Confirming(confirm) = &app.mode {
        confirm_overlay(frame, confirm, area);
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
        "Events/min",
        (m.events_per_min / 100.0).min(1.0),
        &format!("{:.0}", m.events_per_min),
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
            Span::styled("      Events ", Style::default().fg(Color::DarkGray)),
            Span::styled(thousands(m.events_total), Style::default().fg(Color::White)),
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
        View::Events => events_table(frame, app, area),
        View::Domains => domains_table(frame, app, area),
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
                Cell::from(f.event_count.to_string()),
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
            Constraint::Length(8),
            Constraint::Length(5),
        ],
        ["ID", "FEED", "SCHEDULE", "LAST", "NEXT", "EVENTS", "ST"],
    )
    .block(table_block(title))
    .row_highlight_style(
        Style::default()
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(table, area, &mut selected_state(app.selected));
}

fn events_table(frame: &mut Frame, app: &mut App, area: Rect) {
    let events = app.visible_events();

    if events.is_empty() {
        frame.render_widget(
            Paragraph::new(events_empty_reason(app))
                .alignment(Alignment::Center)
                .block(table_block(" Events ".into()))
                .style(Style::default().fg(Color::DarkGray)),
            area,
        );
        return;
    }

    let rows: Vec<[Cell; _]> = events
        .iter()
        .map(|e| {
            let style = if !e.valid {
                Style::default().fg(Color::Red)
            } else if e.read {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default().fg(Color::White)
            };
            [
                // Mutt's flag column: `N` for a new story, `*` for one you
                // have flagged, `!` for one doubted. Three characters that
                // tell you the state of a row without reading anything else.
                Cell::from(format!(
                    "{}{}{}",
                    if e.read { " " } else { "N" },
                    if e.starred { "*" } else { " " },
                    if e.valid { " " } else { "!" }
                ))
                .style(if e.starred {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::Cyan)
                }),
                Cell::from(ago(e.published.or(Some(e.collected))))
                    .style(Style::default().fg(Color::DarkGray)),
                Cell::from(e.title.clone()).style(style),
                Cell::from(super::app::short_url(&e.url)).style(Style::default().fg(Color::Blue)),
                Cell::from(e.provenance.join(",")).style(Style::default().fg(Color::DarkGray)),
            ]
        })
        .collect();

    let table = table(
        rows,
        [
            Constraint::Length(3),
            Constraint::Length(6),
            Constraint::Min(30),
            Constraint::Length(28),
            Constraint::Length(12),
        ],
        ["", "WHEN", "TITLE", "URL", "VIA"],
    )
    .block(table_block(index_title(app, events.len())))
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
    let unread = app.visible_events().iter().filter(|e| !e.read).count();

    let what = match &app.events_showing {
        EventsSource::Search(q) => format!("search: {q}"),
        EventsSource::Recent => match app.scoped_feed.as_deref() {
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

    format!(" {what} — {shown} events, {unread} new ")
}

fn domains_table(frame: &mut Frame, app: &mut App, area: Rect) {
    // Grouped by the domain record each feed points at, which is the relation
    // the store already maintains. The aggregate is only as trustworthy as the
    // join, and no rule over URL text reproduces this one.
    let groups = app.domain_groups();

    let rows: Vec<[Cell; _]> = groups
        .iter()
        .map(|(host, feeds)| {
            // The site's own count where there is a site record. The orphan
            // row has no record, and the sum of its feeds is the best it can
            // say.
            let events: u64 = app
                .domains
                .iter()
                .find(|d| d.host == *host)
                .map(|d| d.event_count)
                .unwrap_or_else(|| feeds.iter().map(|f| f.event_count).sum());
            let failing = feeds.iter().filter(|f| f.status.is_unhealthy()).count();

            [
                Cell::from(host.clone()),
                Cell::from(feeds.len().to_string()),
                Cell::from(events.to_string()),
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
        ["DOMAIN", "FEEDS", "EVENTS", "FAILING"],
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

/// Why the Events list is empty, which is not always "there are no events".
///
/// It used to say "No events yet." whichever it was. A search with no hits
/// leaves the list empty and pinned — neither the 30-second resync nor
/// `EventsStored` reloads it while a search is showing — and the "0 results"
/// status expires after five seconds. What was left on screen told a user with
/// thousands of stored events that the database was empty, with no hint that a
/// search was still in force or that Esc would clear it.
fn events_empty_reason(app: &App) -> String {
    match &app.events_showing {
        EventsSource::Search(q) => format!("No events match \"{q}\". Esc to clear the search."),
        EventsSource::Recent if !app.filter.is_empty() => {
            format!(
                "No events match \"{}\". Esc to clear the filter.",
                app.filter
            )
        }
        EventsSource::Recent => "No events yet.".to_string(),
    }
}

fn status_style(status: UriStatus) -> (&'static str, Color) {
    match status {
        UriStatus::Ok => (status_label(status), Color::Green),
        UriStatus::Error => (status_label(status), Color::Red),
        UriStatus::Backoff => (status_label(status), Color::Yellow),
        UriStatus::New => (status_label(status), Color::Blue),
        UriStatus::Disabled => (status_label(status), Color::DarkGray),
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
        View::Events => &[
            ("F1", "Help"),
            ("F3", "Search"),
            ("F4", "Filter"),
            ("Enter", "Read"),
            ("m", "Read/Unread"),
            ("*", "Star"),
            ("!", "Valid"),
            ("o", "Open"),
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
/// and silently cut everything else — the Events block, the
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
        Line::from("  Enter             drill in (feed → its events, event → read)"),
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
            "  Events view only",
            Style::default().fg(Color::Green),
        )),
        Line::from("  m                 mark read / unread"),
        Line::from("  *                 star"),
        Line::from("  !                 mark valid / invalid"),
        Line::from("  o                 open in $BROWSER"),
        Line::from(""),
        Line::from("  F3 / /            search"),
        Line::from("  F4                filter"),
        Line::from("  F1 / ?            this help"),
        Line::from("  F10               quit from anywhere"),
        Line::from(""),
        Line::from(Span::styled(
            "  Reading an event",
            Style::default().fg(Color::Green),
        )),
        Line::from("  Space / -         page down / up"),
        Line::from("  J / K             next / previous article"),
        Line::from("  o                 open in $BROWSER"),
        Line::from("  !                 mark valid / invalid"),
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
    let Some(event) = app.focused_event() else {
        // The event was pruned, or scrolled out of the loaded window, while it
        // was open. Say so rather than rendering an empty box — and above all
        // rather than quietly showing whatever story now occupies this row.
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new("This event is no longer in the list.\n\nq to go back.")
                .block(Block::default().borders(Borders::ALL).title(" Reader "))
                .wrap(Wrap { trim: false }),
            area,
        );
        return 0;
    };
    frame.render_widget(Clear, area);

    let mut text = vec![
        Line::from(Span::styled(
            event.title.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            event.url.clone(),
            Style::default().fg(Color::Blue),
        )),
    ];

    let mut meta = Vec::new();
    if let Some(author) = event.author() {
        meta.push(format!("by {author}"));
    }
    if let Some(published) = event.published {
        meta.push(ago(Some(published)));
    }
    if let Some(modified) = event.modified {
        meta.push(format!("updated {}", ago(Some(modified))));
    }
    if !event.provenance.is_empty() {
        meta.push(format!("via {}", event.provenance.join(", ")));
    }
    if let Some(lang) = event.lang() {
        meta.push(lang.to_string());
    }
    if !event.valid {
        meta.push("marked invalid".to_string());
    }
    if !meta.is_empty() {
        text.push(Line::from(Span::styled(
            meta.join("  ·  "),
            Style::default().fg(Color::DarkGray),
        )));
    }

    text.push(Line::from(""));
    let body = event
        .content()
        .or(event.summary.as_deref())
        .unwrap_or("(no content stored — press o to open it in a browser)");
    for line in body.lines() {
        text.push(Line::from(line.to_string()));
    }

    // Where in the feed this article is, the way mutt names the message.
    let position = app
        .visible_events()
        .iter()
        .position(|e| e.url == event.url)
        .map(|at| format!(" {}/{} ", at + 1, app.visible_events().len()))
        .unwrap_or_default();

    let paragraph = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(format!(
            "{position}— q back · Space page · J/K next/prev · o open · ! valid "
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

fn confirm_overlay(frame: &mut Frame, confirm: &Confirm, area: Rect) {
    let text = match confirm {
        Confirm::DeleteFeed { url, .. } => vec![
            Line::from(Span::styled(
                "Delete this feed and every event it collected?",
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
