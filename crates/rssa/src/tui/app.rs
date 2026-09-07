//! TUI state.
//!
//! Kept deliberately separate from rendering and input so the state machine —
//! which view is active, what is selected, how sorting and filtering interact —
//! can be tested without a terminal.

use rssa_client::{Client, Feed, ItemQuery, PluginInfo};
use rssa_core::bus::{Event, Metrics};
use rssa_core::model::{Domain, Item, SourceStatus, Topic};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// The panes, cycled with Tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Feeds,
    Items,
    Domains,
    Topics,
    Plugins,
    Log,
}

impl View {
    pub const ALL: [View; 6] = [
        View::Feeds,
        View::Items,
        View::Domains,
        View::Topics,
        View::Plugins,
        View::Log,
    ];

    pub fn title(self) -> &'static str {
        match self {
            View::Feeds => "Feeds",
            View::Items => "Items",
            View::Domains => "Domains",
            View::Topics => "Topics",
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
    /// The help overlay, scrolled.
    ///
    /// It carries a scroll because it does not fit: forty lines of keys into
    /// an overlay sized to a fraction of the terminal meant that on 80x24
    /// everything from the Items block down — `m`, `*`, `o`, `t`, the Topics
    /// keys, `F10`, the reader's own keys, and even the "any key to close"
    /// line — was drawn off the bottom with no scrollbar, no ellipsis and no
    /// hint that there was more.
    Help { scroll: u16 },
    /// Typing an answer to a question — a new topic's name, a description.
    ///
    /// The prompt carries what it is for, so one input path serves every
    /// question and none of them needs its own mode.
    Prompt(Prompt),
    /// Choosing topics for one item, pinned by its id.
    ///
    /// The cursor moves over the topic list and Space toggles each on or off
    /// for that item, so tagging is a state you can see rather than a command
    /// you have to remember the syntax of.
    ///
    /// **The cursor is the mode's own, not `App::selected`.** It borrowed the
    /// index cursor at first, and `App::selected` belongs to the item list:
    /// every background refresh and every `ItemsStored` event runs
    /// `clamp_selection`, which clamps it to the number of *items*. With three
    /// items on screen and twelve topics, sitting on topic 8 for thirty
    /// seconds moved the highlight to topic 2 on its own, and the next Space
    /// tagged whatever it had landed on. An overlay's cursor indexes the
    /// overlay's list; nothing else may touch it.
    Tagging {
        item: String,
        cursor: usize,
        /// The pager scroll to return to, when the tagger was opened from the
        /// reader. `None` when it was opened from the index.
        ///
        /// Without it, tagging an article you were reading dropped you back to
        /// the top of the index — the article closed by a keystroke that says
        /// nothing about closing it.
        reading: Option<u16>,
    },
    /// The pager: one item, full screen, scrolled.
    ///
    /// Pinned by id, not by the cursor. It used to re-resolve the article from
    /// `selected` on every frame, and the item list is reloaded underneath it —
    /// by `ItemsStored` from the event stream, and by the 30-second refresh. Two
    /// new items arriving while you read meant the pane silently switched to a
    /// different story, and `*` and `o` then starred and opened that one.
    Reading { item: String, scroll: u16 },
    /// Awaiting y/n for a destructive action.
    Confirming(Confirm),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    DeleteFeed { id: String, url: String },
    DeleteTopic { name: String },
}

/// A question the TUI is waiting for an answer to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub kind: PromptKind,
    pub buffer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    /// Create a topic with the name typed.
    NewTopic,
    /// Set this topic's description to the text typed; empty clears it.
    DescribeTopic { name: String },
}

impl PromptKind {
    /// What to put above the input box.
    pub fn label(&self) -> String {
        match self {
            PromptKind::NewTopic => "New topic name".to_string(),
            PromptKind::DescribeTopic { name } => format!("Description for `{name}`"),
        }
    }
}

/// What the Items view is currently displaying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemsSource {
    /// The newest items, optionally scoped to one feed.
    Recent,
    /// The results of a search, which nothing else may overwrite.
    Search(String),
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
    /// The domain records feeds hang off. Held so the Domains view can group by
    /// the real `Feed.domain -> Domain.id` relation instead of guessing from URLs.
    pub domains: Vec<Domain>,
    pub topics: Vec<Topic>,
    pub plugins: Vec<PluginInfo>,
    pub metrics: Metrics,
    pub log: VecDeque<LogLine>,

    /// Selected row in the active view.
    pub selected: usize,
    /// What the Items view is currently showing.
    ///
    /// `items` used to be a bare slot that three writers overwrote — the 30s
    /// resync, every `ItemsStored` event, and a search — with no agreement
    /// about what was in it. So search results were silently replaced by the
    /// scoped feed's newest items a few seconds after they appeared, under a
    /// stationary cursor, with nothing on screen saying the list had changed.
    /// Naming the source lets each writer refuse to clobber the others.
    pub items_showing: ItemsSource,
    /// When set, the Items view is scoped to this feed.
    pub scoped_feed: Option<String>,
    /// Show the DOMAIN -> URI -> URI tree rather than a flat list (F5).
    pub tree: bool,

    /// Feeds with a fetch in flight, so the table can say which.
    ///
    /// Cleared on `RunFinished` and on every refresh — a run whose completion
    /// event was missed (a lagging SSE subscriber drops frames by design) would
    /// otherwise show as running forever.
    pub running: std::collections::HashSet<String>,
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
            domains: Vec::new(),
            topics: Vec::new(),
            plugins: Vec::new(),
            metrics: Metrics::default(),
            log: VecDeque::with_capacity(256),
            selected: 0,
            items_showing: ItemsSource::Recent,
            scoped_feed: None,
            tree: false,
            running: std::collections::HashSet::new(),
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
        // Concurrently, not one after another.
        //
        // This is awaited from inside the event loop's `select!` arms, and an
        // arm's body must return before the loop can draw or read a key again.
        // Six sequential calls against a daemon that accepts the connection and
        // then does not answer is six times the client's 30-second timeout —
        // three minutes with the terminal frozen and `q` unread, since in raw
        // mode `q` is a key event this loop has to read. Concurrently it is one
        // timeout, and on a healthy daemon it is also simply faster.
        //
        // A search is showing what the user asked for, so a periodic resync
        // must not silently swap it for something else.
        let items = (self.items_showing == ItemsSource::Recent).then(|| ItemQuery {
            feed: self.scoped_feed.clone(),
            limit: 200,
            ..Default::default()
        });

        let (feeds, items, domains, topics, plugins, metrics) = tokio::join!(
            self.client.feeds(),
            async {
                match &items {
                    Some(query) => Some(self.client.items(query).await),
                    None => None,
                }
            },
            self.client.domains(),
            self.client.topics(),
            self.client.plugins(),
            self.client.stats(),
        );

        match feeds {
            Ok(feeds) => {
                self.feeds = feeds;
                self.connected = true;
            }
            Err(e) => {
                self.connected = false;
                self.log(LogLevel::Error, format!("could not list feeds: {e}"));
            }
        }
        if let Some(Ok(items)) = items {
            self.items = items;
        }
        if let Ok(domains) = domains {
            self.domains = domains;
        }
        if let Ok(topics) = topics {
            self.topics = topics;
        }
        if let Ok(plugins) = plugins {
            self.plugins = plugins;
        }
        if let Ok(metrics) = metrics {
            self.metrics = metrics;
        }

        // The event bus is lossy by design, so a `RunFinished` can be missed.
        // A full refresh is the moment to stop believing anything is still
        // running, rather than showing a spinner that never stops.
        self.running.clear();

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
                self.running.remove(source.as_str());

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
                    // The breakdown, not just the total: "+3 new" on a feed
                    // that carried forty entries invites the question this
                    // answers.
                    //
                    // Logged whether or not anything was stored, and that is
                    // the point rather than an afterthought. Gating on
                    // `stored > 0` left the steady-state poll — forty entries
                    // arrive, `dedupe` recognises all forty, nothing is new —
                    // logging nothing at all, which is exactly the run whose
                    // outcome looks inexplicable. It also meant `duplicates`
                    // and `merged` still had no reachable reader in the case
                    // they were added for. `RunStarted` already logs a line per
                    // poll, so this does not change the shape of the log.
                    RunStatus::Ok if stats.stored > 0 => self.log(
                        LogLevel::Info,
                        format!(
                            "{} +{} new ({})",
                            self.feed_label(&source.0),
                            stats.stored,
                            stats.describe()
                        ),
                    ),
                    RunStatus::Ok => self.log(
                        LogLevel::Info,
                        format!(
                            "{} nothing new ({})",
                            self.feed_label(&source.0),
                            stats.describe()
                        ),
                    ),
                    RunStatus::Unchanged => self.log(
                        LogLevel::Info,
                        format!("{} unchanged (304)", self.feed_label(&source.0)),
                    ),
                    RunStatus::Skipped | RunStatus::Running => {}
                }
                // The feed's counters and status changed, so re-read them.
                self.refresh_feed(&source.0).await;
            }

            // We fell behind the event stream, so anything derived from it may
            // be stale. Reload rather than guess which parts.
            Event::Lagged { missed, .. } => {
                self.log(
                    LogLevel::Warn,
                    format!("missed {missed} event(s) — refreshing"),
                );
                self.refresh().await;
            }

            Event::ItemsStored { .. } => {
                // Cheaper and simpler than splicing ids into the list, and the
                // item view is only ever a few hundred rows. Skipped while a
                // search is showing, for the same reason `refresh` skips it.
                if self.items_showing == ItemsSource::Recent {
                    let query = ItemQuery {
                        feed: self.scoped_feed.clone(),
                        limit: 200,
                        ..Default::default()
                    };
                    if let Ok(items) = self.client.items(&query).await {
                        self.items = items;
                        // Every other list mutation clamps; this one did not,
                        // stranding the cursor past the end of a shorter list
                        // where k/Up appeared dead and actions silently no-op'd.
                        self.clamp_selection();
                    }
                }
            }

            Event::JobDropped { source, reason, .. } => {
                use rssa_core::bus::DropReason;
                let advice = match reason {
                    DropReason::QueueFull => "fetch queue full — raise engine.fetch_jobs",
                    DropReason::SourceUnreadable => "could not read the feed from the database",
                };
                self.log(
                    LogLevel::Warn,
                    format!("{}: run dropped, {advice}", self.feed_label(&source.0)),
                )
            }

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

    /// Note that a feed is being fetched right now.
    ///
    /// This was an empty function called on every `RunStarted`, so the running
    /// indicator it exists for did not exist. A fetch is the one thing an
    /// htop-shaped display is for — you open it to see what is happening now,
    /// and the answer was always "nothing".
    fn mark_running(&mut self, id: &str) {
        self.running.insert(id.to_string());
    }

    /// Whether a feed is being fetched at this moment.
    pub fn is_running(&self, id: &str) -> bool {
        self.running.contains(id)
    }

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
        // Follow the tail while the cursor is on the newest line, and hold
        // position when the reader has scrolled back to look at something.
        let following = self.view != View::Log || self.selected + 1 >= self.log.len();

        let dropped = if self.log.len() >= 256 {
            self.log.pop_front();
            1
        } else {
            0
        };
        self.log.push_back(LogLine {
            at: chrono::Utc::now(),
            text,
            level,
        });

        if self.view == View::Log {
            self.selected = if following {
                self.log.len().saturating_sub(1)
            } else {
                // The window slid: keep the cursor on the same line.
                self.selected.saturating_sub(dropped)
            };
        }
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

    /// The visible feeds re-ordered as a forest, each row paired with its depth.
    ///
    /// A discovered feed records the feed it was found under, so the flat list
    /// hides the `DOMAIN -> URI -> URI` chain the scan actually walked. Roots
    /// come first in the ordinary sort order and each is followed immediately by
    /// its descendants, depth-first, so a subtree reads as one block.
    ///
    /// Two things it must survive, because both reach the TUI from the store:
    /// a feed whose parent is not in the visible set — filtered out, or deleted
    /// out from under it — still renders, as a root, rather than vanishing; and
    /// a corrupted parent chain that loops back on itself terminates instead of
    /// recursing forever. Every visible feed appears exactly once, which is what
    /// lets `row_count` and `selected_feed` stay in step with what is drawn.
    pub fn visible_feeds_tree(&self) -> Vec<(usize, &Feed)> {
        let feeds = self.visible_feeds();

        let present: HashSet<&str> = feeds.iter().map(|f| f.id.as_str()).collect();
        let mut children: HashMap<&str, Vec<&Feed>> = HashMap::new();
        for &feed in &feeds {
            if let Some(parent) = feed.parent.as_deref() {
                if present.contains(parent) {
                    children.entry(parent).or_default().push(feed);
                }
            }
        }

        let mut out: Vec<(usize, &Feed)> = Vec::with_capacity(feeds.len());
        let mut seen: HashSet<&str> = HashSet::new();

        for &feed in &feeds {
            let is_root = feed
                .parent
                .as_deref()
                .is_none_or(|parent| !present.contains(parent));
            if is_root {
                push_subtree(&mut out, &mut seen, &children, feed);
            }
        }

        // Anything still unvisited sits in a parent cycle, so no root could ever
        // reach it. Promote each to a root in sort order: the nesting it shows is
        // arbitrary, but a corrupt link must not make a feed disappear from the
        // one view the operator uses to find and delete it.
        for &feed in &feeds {
            if !seen.contains(feed.id.as_str()) {
                push_subtree(&mut out, &mut seen, &children, feed);
            }
        }

        out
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

    /// The Domains view's rows: each host with the feeds that belong to it.
    ///
    /// The join is on the domain record id a feed carries, never on its URL
    /// text. Matching hosts by substring looked equivalent and is not: a feed on
    /// `notexample.com` contains the string `example.com`, so it was counted
    /// under both hosts and every FEEDS and ITEMS figure on the row was inflated.
    ///
    /// Sorted by host so the row order is stable between frames, which is what
    /// keeps the cursor pointing at the row it pointed at last frame.
    pub fn domain_groups(&self) -> Vec<(String, Vec<&Feed>)> {
        let mut groups: Vec<(String, Vec<&Feed>)> = self
            .domains
            .iter()
            .map(|d| {
                let feeds = self
                    .feeds
                    .iter()
                    .filter(|f| f.domain == d.id.as_str())
                    .collect();
                (d.host.clone(), feeds)
            })
            .collect();
        groups.sort_by(|a, b| a.0.cmp(&b.0));

        // A feed whose domain record is missing would otherwise be silently
        // dropped, and its items with it, leaving totals that do not add up and
        // no clue why. Collect them into one labelled row instead — the label
        // says the state is unexpected rather than pretending it is a host.
        let orphans: Vec<&Feed> = self
            .feeds
            .iter()
            .filter(|f| !self.domains.iter().any(|d| d.id.as_str() == f.domain))
            .collect();
        if !orphans.is_empty() {
            groups.push(("(no domain record)".to_string(), orphans));
        }

        groups
    }

    /// How many rows the active view has.
    pub fn row_count(&self) -> usize {
        match self.view {
            // Tree mode reorders the feed rows but never adds or drops one, so
            // either ordering gives the same count.
            View::Feeds => self.visible_feeds().len(),
            View::Items => self.visible_items().len(),
            View::Domains => self.domain_groups().len(),
            View::Topics => self.topics.len(),
            View::Plugins => self.plugins.len(),
            View::Log => self.log.len(),
        }
    }

    /// Where the cursor sits when a view is opened.
    ///
    /// The top, except in the Log, where the interesting line is the newest one
    /// — and where leaving the cursor at the top would show the oldest screenful
    /// of a 256-line buffer.
    pub fn select_default(&mut self) {
        self.selected = match self.view {
            View::Log => self.log.len().saturating_sub(1),
            _ => 0,
        };
    }

    pub fn select_next(&mut self) {
        let count = self.row_count();
        if count > 0 {
            self.selected = (self.selected + 1).min(count - 1);
        }
    }

    pub fn select_previous(&mut self) {
        // Clamp first: if the cursor is already past the end (a list shrank
        // under it), moving "up" by one from a stale index would take many
        // keypresses to become visible.
        self.clamp_selection();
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

    /// The feed under the cursor.
    ///
    /// Read through whichever ordering is on screen: tree mode moves rows around
    /// and the cursor is an index into what was drawn, so consulting the flat
    /// list here would hand F7/F8/delete a different feed than the highlighted
    /// row names.
    pub fn selected_feed(&self) -> Option<Feed> {
        if self.tree {
            self.visible_feeds_tree()
                .get(self.selected)
                .map(|(_, f)| (*f).clone())
        } else {
            self.visible_feeds()
                .get(self.selected)
                .map(|f| (*f).clone())
        }
    }

    pub fn selected_item(&self) -> Option<Item> {
        self.visible_items()
            .get(self.selected)
            .map(|i| (*i).clone())
    }

    /// The item an action applies to: the one being read if the reader is open,
    /// and otherwise the one under the cursor.
    ///
    /// Every item action goes through this rather than through
    /// [`selected_item`](Self::selected_item), so an action taken while reading
    /// cannot land on a different article than the one on screen.
    pub fn focused_item(&self) -> Option<Item> {
        match &self.mode {
            Mode::Reading { item: id, .. } => self
                .items
                .iter()
                .find(|i| i.id.as_ref().is_some_and(|k| k.as_str() == id))
                .cloned(),
            _ => self.selected_item(),
        }
    }
}

/// Append one feed and everything below it, depth-first, to `out`.
///
/// Iterative rather than recursive because the depth of the chain is data from
/// the store, not something this code controls. `seen` does double duty: it
/// records what has been emitted, and it is what stops a parent chain that loops
/// back on itself — a feed already emitted is never expanded a second time.
fn push_subtree<'a>(
    out: &mut Vec<(usize, &'a Feed)>,
    seen: &mut HashSet<&'a str>,
    children: &HashMap<&'a str, Vec<&'a Feed>>,
    root: &'a Feed,
) {
    let mut stack = vec![(0usize, root)];
    while let Some((depth, feed)) = stack.pop() {
        if !seen.insert(feed.id.as_str()) {
            continue;
        }
        out.push((depth, feed));
        if let Some(kids) = children.get(feed.id.as_str()) {
            // Reversed on the way in so the stack pops siblings back out in the
            // table's sort order.
            for kid in kids.iter().rev() {
                stack.push((depth + 1, kid));
            }
        }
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
            extract_rules: Vec::new(),
            config: Default::default(),
        }
    }

    /// A feed pinned to a particular domain record and parent.
    fn child(id: &str, url: &str, domain: &str, parent: Option<&str>) -> Feed {
        let mut f = feed(id, url, 0, SourceStatus::Ok);
        f.domain = domain.into();
        f.parent = parent.map(str::to_string);
        f
    }

    fn item(id: &str, title: &str) -> Item {
        Item {
            id: Some(rssa_core::model::ItemId::new(id)),
            source: rssa_core::model::SourceId::new("1"),
            domain: rssa_core::model::DomainId::new("d1"),
            url: format!("https://example.com/{id}"),
            guid: None,
            fingerprint: id.into(),
            title: title.into(),
            summary: None,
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

    fn domain(id: &str, host: &str) -> Domain {
        Domain {
            id: id.into(),
            host: host.into(),
            title: None,
            enabled: true,
            tags: Vec::new(),
            created_at: chrono::Utc::now(),
        }
    }

    /// The tree as `(depth, id)` pairs, which is all the ordering tests care about.
    fn tree_shape(app: &App) -> Vec<(usize, &str)> {
        app.visible_feeds_tree()
            .into_iter()
            .map(|(depth, f)| (depth, f.id.as_str()))
            .collect()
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

    #[tokio::test]
    async fn a_poll_that_stores_nothing_still_says_what_happened() {
        // The run every aggregator does most often: forty entries arrive, all
        // forty are already stored, nothing is new. That outcome used to be
        // logged as nothing at all, because the only `RunFinished` line was
        // gated on `stored > 0` — so the one run whose result looks
        // inexplicable was the one the log stayed silent about.
        //
        // It is also what made `BatchStats::duplicates` and `merged` unread in
        // practice. `handoff_fields_have_consumers` could not see that: it
        // checks that `describe()` names each counter, not that anything ever
        // calls `describe()` on a batch that has any. This test is the other
        // half, and it belongs here, at the call site.
        let mut app = app();
        app.apply(rssa_core::bus::Event::RunFinished {
            run_id: Default::default(),
            source: rssa_core::model::SourceId::new("1"),
            status: rssa_core::model::RunStatus::Ok,
            stats: rssa_core::plugin::BatchStats {
                found: 40,
                duplicates: 40,
                ..Default::default()
            },
            elapsed_ms: 12,
            error: None,
            fault: Default::default(),
            transient: false,
            at: chrono::Utc::now(),
        })
        .await;

        let line = app
            .log
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            line.contains("40 found") && line.contains("40 duplicate"),
            "a completed run must account for itself even when it stored \
             nothing: {line:?}"
        );
    }

    #[test]
    fn the_reader_stays_on_the_article_it_opened() {
        // The list is reloaded under the reader constantly — by `ItemsStored`
        // from the event stream and by the 30-second refresh — and it is
        // newest-first, so two new stories shift every row down by two. The
        // overlay used to re-resolve the article from the cursor on each frame,
        // which silently swapped what you were reading; `*` and `o` then
        // starred and opened the new occupant of that row.
        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", "First"), item("i2", "Second")];
        app.selected = 1;

        let opened = app.selected_item().unwrap();
        assert_eq!(opened.title, "Second");
        app.mode = Mode::Reading {
            item: "i2".into(),
            scroll: 0,
        };

        // Two newer stories arrive and the list is reloaded newest-first.
        app.items = vec![
            item("i3", "Newest"),
            item("i4", "Newer"),
            item("i1", "First"),
            item("i2", "Second"),
        ];

        assert_eq!(
            app.selected_item().map(|i| i.title),
            Some("Newer".to_string()),
            "the cursor really does now point at a different story"
        );
        assert_eq!(
            app.focused_item().map(|i| i.title),
            Some("Second".to_string()),
            "but the reader, and every action taken from it, must still be on \
             the article that was opened"
        );
    }

    #[test]
    fn the_log_follows_new_lines_but_holds_still_once_you_scroll_back() {
        // The Log view drew its tail unconditionally while `row_count` reported
        // `log.len()`, so every movement key moved a cursor that was neither
        // shown nor used and most of the 256-line buffer was unreachable — with
        // the help overlay advertising those keys for every view.
        let mut app = app();
        app.view = View::Log;
        for i in 0..10 {
            app.log(LogLevel::Info, format!("line {i}"));
        }
        assert_eq!(
            app.selected, 9,
            "with the cursor at the end, new lines carry it along"
        );

        // Scroll back to look at something.
        app.select_previous();
        app.select_previous();
        assert_eq!(app.selected, 7);
        app.log(LogLevel::Info, "line 10".into());
        assert_eq!(
            app.selected, 7,
            "a line arriving while you are reading must not yank the view away"
        );

        // And the cursor stays on the same LINE as the buffer slides.
        for i in 0..256 {
            app.log(LogLevel::Info, format!("filler {i}"));
        }
        assert!(
            app.selected < app.log.len(),
            "the cursor must stay inside the buffer as the front is dropped"
        );

        // Opening the view puts you at the newest line, not the oldest.
        app.selected = 0;
        app.select_default();
        assert_eq!(app.selected, app.log.len() - 1);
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
    fn a_domain_counts_only_the_feeds_that_are_actually_its_own() {
        // `notexample.com` contains `example.com`, which is exactly the pair a
        // substring match gets wrong: it folded both feeds into the first row.
        let mut app = app();
        app.feeds = vec![
            child("f1", "https://example.com/rss", "d-example", None),
            child("f2", "https://notexample.com/rss", "d-not", None),
            child("f3", "https://example.com/news", "d-example", None),
        ];
        app.feeds[0].item_count = 3;
        app.feeds[1].item_count = 7;
        app.feeds[2].item_count = 5;
        app.domains = vec![
            domain("d-example", "example.com"),
            domain("d-not", "notexample.com"),
        ];

        let groups = app.domain_groups();
        let hosts: Vec<&str> = groups.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(hosts, vec!["example.com", "notexample.com"]);

        assert_eq!(groups[0].1.len(), 2, "example.com owns f1 and f3, not f2");
        let items: u64 = groups[0].1.iter().map(|f| f.item_count).sum();
        assert_eq!(items, 8, "notexample.com's items leaked into the total");

        assert_eq!(groups[1].1.len(), 1);
        assert_eq!(groups[1].1[0].id, "f2");
        let expected = groups.len();

        app.view = View::Domains;
        assert_eq!(
            app.row_count(),
            expected,
            "the cursor would index rows that are not drawn"
        );
    }

    #[test]
    fn a_feed_with_no_matching_domain_record_is_still_accounted_for() {
        let mut app = app();
        app.feeds = vec![
            child("f1", "https://example.com/rss", "d-example", None),
            child("f2", "https://orphan.test/rss", "d-vanished", None),
        ];
        app.domains = vec![domain("d-example", "example.com")];

        let groups = app.domain_groups();
        let last = groups.last().unwrap();
        assert_eq!(last.0, "(no domain record)");
        assert_eq!(last.1.len(), 1);
        assert_eq!(last.1[0].id, "f2", "a feed must not silently drop out");
    }

    #[test]
    fn the_tree_gives_every_generation_its_own_depth() {
        let mut app = app();
        app.feeds = vec![
            child("f1", "https://example.com/root.xml", "d1", None),
            child("f2", "https://example.com/child.xml", "d1", Some("f1")),
            child("f3", "https://example.com/grand.xml", "d1", Some("f2")),
        ];

        assert_eq!(
            tree_shape(&app),
            vec![(0, "f1"), (1, "f2"), (2, "f3")],
            "a grandchild must sit one step deeper than its parent"
        );
    }

    #[test]
    fn a_looping_parent_chain_terminates_and_keeps_every_row() {
        let mut app = app();
        app.feeds = vec![
            child("a", "https://example.com/a", "d1", Some("b")),
            child("b", "https://example.com/b", "d1", Some("a")),
            child("c", "https://example.com/c", "d1", None),
        ];

        let tree = app.visible_feeds_tree();
        assert_eq!(
            tree.len(),
            3,
            "a corrupt link must not swallow the rows caught in it"
        );
        let mut ids: Vec<&str> = tree.iter().map(|(_, f)| f.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["a", "b", "c"], "each feed appears exactly once");
    }

    #[test]
    fn an_orphan_renders_as_a_root_instead_of_disappearing() {
        let mut app = app();
        app.feeds = vec![child(
            "f1",
            "https://example.com/child.xml",
            "d1",
            Some("deleted-parent"),
        )];

        assert_eq!(
            tree_shape(&app),
            vec![(0, "f1")],
            "a parent that is gone or filtered out must not take the child with it"
        );
    }

    #[test]
    fn the_cursor_in_tree_mode_picks_the_feed_the_highlighted_row_shows() {
        let mut app = app();
        app.feeds = vec![
            child("f1", "https://example.com/a", "d1", None),
            child("f2", "https://example.com/z", "d1", Some("f1")),
            child("f3", "https://example.com/m", "d1", None),
        ];
        app.selected = 1;

        // Sorted flat the middle row is f3; nested it is f1's child, f2. The
        // cursor has to follow whichever ordering is on screen.
        assert_eq!(app.visible_feeds()[1].id, "f3");
        assert_eq!(app.selected_feed().unwrap().id, "f3", "flat mode");

        app.tree = true;
        assert_eq!(tree_shape(&app), vec![(0, "f1"), (1, "f2"), (0, "f3")]);
        assert_eq!(app.selected_feed().unwrap().id, "f2", "tree mode");

        assert_eq!(
            app.row_count(),
            app.visible_feeds_tree().len(),
            "tree mode reorders rows but must never add or lose one"
        );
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
