//! TUI state.
//!
//! Kept deliberately separate from rendering and input so the state machine —
//! which view is active, what is selected, how sorting and filtering interact —
//! can be tested without a terminal.

use rssa_client::{Client, Feed, ItemQuery, PluginInfo};
use rssa_core::bus::{Event, Metrics};
use rssa_core::model::{Item, SourceStatus, Topic};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The panes, cycled with Tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Feeds,
    Items,
    Domains,
    Plugins,
    Log,
}

impl View {
    pub const ALL: [View; 5] = [
        View::Feeds,
        View::Items,
        View::Domains,
        View::Plugins,
        View::Log,
    ];

    pub fn title(self) -> &'static str {
        match self {
            View::Feeds => "Feeds",
            View::Items => "Items",
            View::Domains => "Domains",
            View::Plugins => "Plugins",
            View::Log => "Log",
        }
    }

    pub fn next(self) -> Self {
        let i = View::ALL.iter().position(|v| *v == self).unwrap_or(0);
        View::ALL[(i + 1) % View::ALL.len()]
    }

    pub fn previous(self) -> Self {
        let i = View::ALL.iter().position(|v| *v == self).unwrap_or(0);
        View::ALL[(i + View::ALL.len() - 1) % View::ALL.len()]
    }
}

/// Sort columns for the feed table, cycled with F6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Url,
    Schedule,
    LastRun,
    NextRun,
    Items,
    Status,
}

impl SortBy {
    pub const ALL: [SortBy; 6] = [
        SortBy::Url,
        SortBy::Schedule,
        SortBy::LastRun,
        SortBy::NextRun,
        SortBy::Items,
        SortBy::Status,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SortBy::Url => "url",
            SortBy::Schedule => "sched",
            SortBy::LastRun => "last",
            SortBy::NextRun => "next",
            SortBy::Items => "items",
            SortBy::Status => "status",
        }
    }

    pub fn next(self) -> Self {
        let i = SortBy::ALL.iter().position(|v| *v == self).unwrap_or(0);
        SortBy::ALL[(i + 1) % SortBy::ALL.len()]
    }
}

/// What the TUI is doing with keyboard input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Normal navigation.
    Normal,
    /// Typing into the filter box.
    Filtering,
    /// Typing a search query.
    Searching,
    /// The help overlay.
    Help,
    /// Reading one item.
    Reading,
    /// Awaiting y/n for a destructive action.
    Confirming(Confirm),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    DeleteFeed { id: String, url: String },
}

/// A line in the Log view.
#[derive(Debug, Clone)]
pub struct LogLine {
    pub at: chrono::DateTime<chrono::Utc>,
    pub text: String,
    pub level: LogLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

pub struct App {
    pub client: Client,
    pub view: View,
    pub mode: Mode,
    pub sort: SortBy,
    pub sort_reversed: bool,
    pub filter: String,

    pub feeds: Vec<Feed>,
    pub items: Vec<Item>,
    pub topics: Vec<Topic>,
    pub plugins: Vec<PluginInfo>,
    pub metrics: Metrics,
    pub log: VecDeque<LogLine>,

    /// Selected row in the active view.
    pub selected: usize,
    /// When set, the Items view is scoped to this feed.
    pub scoped_feed: Option<String>,
    /// Show the DOMAIN -> URI -> URI tree rather than a flat list (F5).
    pub tree: bool,

    pub status: Option<(String, Instant)>,
    pub connected: bool,
    started: Instant,
    last_refresh: Instant,
}

impl App {
    pub fn new(client: Client) -> Self {
        App {
            client,
            view: View::Feeds,
            mode: Mode::Normal,
            sort: SortBy::Url,
            sort_reversed: false,
            filter: String::new(),
            feeds: Vec::new(),
            items: Vec::new(),
            topics: Vec::new(),
            plugins: Vec::new(),
            metrics: Metrics::default(),
            log: VecDeque::with_capacity(256),
            selected: 0,
            scoped_feed: None,
            tree: false,
            status: None,
            connected: true,
            started: Instant::now(),
            last_refresh: Instant::now(),
        }
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Reload everything from the API.
    pub async fn refresh(&mut self) {
        match self.client.feeds().await {
            Ok(feeds) => {
                self.feeds = feeds;
                self.connected = true;
            }
            Err(e) => {
                self.connected = false;
                self.log(LogLevel::Error, format!("could not list feeds: {e}"));
            }
        }

        let query = ItemQuery {
            feed: self.scoped_feed.clone(),
            limit: 200,
            ..Default::default()
        };
        if let Ok(items) = self.client.items(&query).await {
            self.items = items;
        }
        if let Ok(topics) = self.client.topics().await {
            self.topics = topics;
        }
        if let Ok(plugins) = self.client.plugins().await {
            self.plugins = plugins;
        }
        if let Ok(metrics) = self.client.stats().await {
            self.metrics = metrics;
        }

        self.clamp_selection();
        self.last_refresh = Instant::now();
    }

    /// Called every frame. Expires the status line and re-syncs occasionally,
    /// so a missed event cannot leave the display permanently stale.
    pub async fn tick(&mut self) {
        if let Some((_, shown)) = &self.status {
            if shown.elapsed() > Duration::from_secs(5) {
                self.status = None;
            }
        }
        if self.last_refresh.elapsed() > Duration::from_secs(30) {
            self.refresh().await;
        }
    }

    /// Fold one engine event into the state.
    pub async fn apply(&mut self, event: Event) {
        self.connected = true;

        match event {
            Event::Metrics(metrics) => self.metrics = metrics,

            Event::RunStarted { source, url, .. } => {
                self.log(LogLevel::Info, format!("fetching {url}"));
                self.mark_running(&source.0);
            }

            Event::RunFinished {
                source,
                status,
                stats,
                error,
                ..
            } => {
                use rssa_core::model::RunStatus;
                match status {
                    RunStatus::Failed => self.log(
                        LogLevel::Error,
                        format!(
                            "{} failed: {}",
                            self.feed_label(&source.0),
                            error.unwrap_or_else(|| "unknown error".into())
                        ),
                    ),
                    RunStatus::Ok if stats.stored > 0 => self.log(
                        LogLevel::Info,
                        format!("{} +{} new", self.feed_label(&source.0), stats.stored),
                    ),
                    _ => {}
                }
                // The feed's counters and status changed, so re-read them.
                self.refresh_feed(&source.0).await;
            }

            Event::ItemsStored { .. } => {
                // Cheaper and simpler than splicing ids into the list, and the
                // item view is only ever a few hundred rows.
                let query = ItemQuery {
                    feed: self.scoped_feed.clone(),
                    limit: 200,
                    ..Default::default()
                };
                if let Ok(items) = self.client.items(&query).await {
                    self.items = items;
                }
            }

            Event::JobDropped { source, .. } => self.log(
                LogLevel::Warn,
                format!(
                    "{}: fetch queue full, run dropped — raise engine.fetch_jobs",
                    self.feed_label(&source.0)
                ),
            ),

            Event::SourceUpdated { source, .. } => self.refresh_feed(&source.0).await,

            Event::SourceRemoved { source, .. } => {
                self.feeds.retain(|f| f.id != source.0);
                self.clamp_selection();
            }

            Event::SourceDiscovered { url, .. } => {
                self.log(LogLevel::Info, format!("discovered {url}"));
                self.refresh().await;
            }

            Event::PluginHealth { name, health, .. } => {
                if !matches!(health, rssa_core::plugin::Health::Ok) {
                    self.log(LogLevel::Warn, format!("plugin {name}: {health:?}"));
                }
            }
        }
    }

    fn mark_running(&mut self, _id: &str) {}

    async fn refresh_feed(&mut self, id: &str) {
        if let Ok(feed) = self.client.feed(id).await {
            match self.feeds.iter_mut().find(|f| f.id == feed.id) {
                Some(existing) => *existing = feed,
                None => self.feeds.push(feed),
            }
        }
    }

    fn feed_label(&self, id: &str) -> String {
        self.feeds
            .iter()
            .find(|f| f.id == id)
            .map(|f| short_url(&f.url))
            .unwrap_or_else(|| id.to_string())
    }

    pub fn log(&mut self, level: LogLevel, text: String) {
        if self.log.len() >= 256 {
            self.log.pop_front();
        }
        self.log.push_back(LogLine {
            at: chrono::Utc::now(),
            text,
            level,
        });
    }

    pub fn set_status(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), Instant::now()));
    }

    // ------------------------------------------------------------ selection

    /// The rows currently visible, after filtering and sorting.
    pub fn visible_feeds(&self) -> Vec<&Feed> {
        let needle = self.filter.to_lowercase();
        let mut feeds: Vec<&Feed> = self
            .feeds
            .iter()
            .filter(|f| {
                needle.is_empty()
                    || f.url.to_lowercase().contains(&needle)
                    || f.title
                        .as_deref()
                        .is_some_and(|t| t.to_lowercase().contains(&needle))
            })
            .collect();

        feeds.sort_by(|a, b| {
            let ordering = match self.sort {
                SortBy::Url => a.url.cmp(&b.url),
                SortBy::Schedule => a.schedules.join(",").cmp(&b.schedules.join(",")),
                SortBy::LastRun => a.last_run.cmp(&b.last_run),
                SortBy::NextRun => a.next_run.cmp(&b.next_run),
                SortBy::Items => a.item_count.cmp(&b.item_count),
                SortBy::Status => status_rank(a.status).cmp(&status_rank(b.status)),
            };
            // A stable tiebreak, so rows do not swap places between frames when
            // the sort key is equal.
            ordering.then_with(|| a.id.cmp(&b.id))
        });

        if self.sort_reversed {
            feeds.reverse();
        }
        feeds
    }

    pub fn visible_items(&self) -> Vec<&Item> {
        let needle = self.filter.to_lowercase();
        self.items
            .iter()
            .filter(|i| {
                needle.is_empty()
                    || i.title.to_lowercase().contains(&needle)
                    || i.url.to_lowercase().contains(&needle)
            })
            .collect()
    }

    /// How many rows the active view has.
    pub fn row_count(&self) -> usize {
        match self.view {
            View::Feeds => self.visible_feeds().len(),
            View::Items => self.visible_items().len(),
            View::Domains => {
                let mut domains: Vec<&String> = self.feeds.iter().map(|f| &f.domain).collect();
                domains.sort();
                domains.dedup();
                domains.len()
            }
            View::Plugins => self.plugins.len(),
            View::Log => self.log.len(),
        }
    }

    pub fn select_next(&mut self) {
        let count = self.row_count();
        if count > 0 {
            self.selected = (self.selected + 1).min(count - 1);
        }
    }

    pub fn select_previous(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn select_first(&mut self) {
        self.selected = 0;
    }

    pub fn select_last(&mut self) {
        self.selected = self.row_count().saturating_sub(1);
    }

    pub fn page_down(&mut self, page: usize) {
        let count = self.row_count();
        if count > 0 {
            self.selected = (self.selected + page).min(count - 1);
        }
    }

    pub fn page_up(&mut self, page: usize) {
        self.selected = self.selected.saturating_sub(page);
    }

    /// Keep the cursor on a real row after the underlying list changes.
    pub fn clamp_selection(&mut self) {
        let count = self.row_count();
        if count == 0 {
            self.selected = 0;
        } else if self.selected >= count {
            self.selected = count - 1;
        }
    }

    pub fn selected_feed(&self) -> Option<Feed> {
        self.visible_feeds()
            .get(self.selected)
            .map(|f| (*f).clone())
    }

    pub fn selected_item(&self) -> Option<Item> {
        self.visible_items()
            .get(self.selected)
            .map(|i| (*i).clone())
    }
}

fn status_rank(status: SourceStatus) -> u8 {
    // Trouble sorts first: the reason to open the TUI is usually to find it.
    match status {
        SourceStatus::Error => 0,
        SourceStatus::Backoff => 1,
        SourceStatus::New => 2,
        SourceStatus::Ok => 3,
        SourceStatus::Disabled => 4,
    }
}

/// A URL trimmed to what identifies it on screen.
pub fn short_url(url: &str) -> String {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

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
            last_run: None,
            next_run: None,
            last_error: None,
            failure_count: 0,
            backoff_until: None,
            item_count: items,
        }
    }

    fn app() -> App {
        let client = Client::new("http://127.0.0.1:1", None).unwrap();
        let mut app = App::new(client);
        app.feeds = vec![
            feed("1", "https://c.example.com/feed", 5, SourceStatus::Ok),
            feed("2", "https://a.example.com/feed", 30, SourceStatus::Error),
            feed("3", "https://b.example.com/feed", 12, SourceStatus::Ok),
        ];
        app
    }

    #[test]
    fn views_cycle_in_both_directions() {
        assert_eq!(View::Feeds.next(), View::Items);
        assert_eq!(View::Log.next(), View::Feeds, "the cycle wraps");
        assert_eq!(View::Feeds.previous(), View::Log);
    }

    #[test]
    fn feeds_sort_by_the_selected_column() {
        let mut app = app();

        let urls: Vec<&str> = app.visible_feeds().iter().map(|f| f.url.as_str()).collect();
        assert_eq!(
            urls[0], "https://a.example.com/feed",
            "sorted by url by default"
        );

        app.sort = SortBy::Items;
        let counts: Vec<u64> = app.visible_feeds().iter().map(|f| f.item_count).collect();
        assert_eq!(counts, vec![5, 12, 30]);

        app.sort_reversed = true;
        let counts: Vec<u64> = app.visible_feeds().iter().map(|f| f.item_count).collect();
        assert_eq!(counts, vec![30, 12, 5]);
    }

    #[test]
    fn sorting_by_status_puts_trouble_first() {
        let mut app = app();
        app.sort = SortBy::Status;
        assert_eq!(app.visible_feeds()[0].status, SourceStatus::Error);
    }

    #[test]
    fn the_filter_narrows_rows_case_insensitively() {
        let mut app = app();
        app.filter = "A.EXAMPLE".into();
        assert_eq!(app.visible_feeds().len(), 1);

        app.filter = "nothing matches this".into();
        assert!(app.visible_feeds().is_empty());
    }

    #[test]
    fn selection_stays_on_a_real_row_when_the_list_shrinks() {
        let mut app = app();
        app.select_last();
        assert_eq!(app.selected, 2);

        // A filter removes the row the cursor was on.
        app.filter = "a.example".into();
        app.clamp_selection();
        assert_eq!(app.selected, 0);
        assert!(app.selected_feed().is_some());
    }

    #[test]
    fn selection_cannot_run_off_either_end() {
        let mut app = app();
        app.select_previous();
        assert_eq!(app.selected, 0, "cannot go above the first row");

        for _ in 0..20 {
            app.select_next();
        }
        assert_eq!(app.selected, 2, "cannot go past the last row");
    }

    #[test]
    fn an_empty_view_has_no_selection_to_act_on() {
        let mut app = app();
        app.feeds.clear();
        app.clamp_selection();
        assert_eq!(app.row_count(), 0);
        assert!(app.selected_feed().is_none());
    }

    #[test]
    fn paging_moves_by_a_screenful_and_still_clamps() {
        let mut app = app();
        app.page_down(10);
        assert_eq!(app.selected, 2);
        app.page_up(10);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn the_log_is_bounded_so_a_long_session_cannot_grow_forever() {
        let mut app = app();
        for i in 0..400 {
            app.log(LogLevel::Info, format!("line {i}"));
        }
        assert_eq!(app.log.len(), 256);
        assert_eq!(
            app.log.back().unwrap().text,
            "line 399",
            "the newest is kept"
        );
    }

    #[test]
    fn urls_are_shortened_for_display() {
        assert_eq!(
            short_url("https://www.example.com/feed"),
            "example.com/feed"
        );
        assert_eq!(short_url("http://example.com/feed"), "example.com/feed");
    }

    #[test]
    fn sort_columns_cycle() {
        let mut sort = SortBy::Url;
        for _ in 0..SortBy::ALL.len() {
            sort = sort.next();
        }
        assert_eq!(
            sort,
            SortBy::Url,
            "cycling through every column returns to the start"
        );
    }
}
