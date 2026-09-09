//! TUI state.
//!
//! Kept deliberately separate from rendering and input so the state machine —
//! which view is active, what is selected, how sorting and filtering interact —
//! can be tested without a terminal.

use rssa_client::{Client, Feed, ObjectQuery, PluginInfo};
use rssa_core::bus::{Event, Metrics};
use rssa_core::model::{Domain, Object, Topic, UriStatus};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// The panes, cycled with Tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Feeds,
    Objects,
    Domains,
    Topics,
    Plugins,
    Log,
}

impl View {
    pub const ALL: [View; 6] = [
        View::Feeds,
        View::Objects,
        View::Domains,
        View::Topics,
        View::Plugins,
        View::Log,
    ];

    pub fn title(self) -> &'static str {
        match self {
            View::Feeds => "Feeds",
            View::Objects => "Objects",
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
    Objects,
    Status,
}

impl SortBy {
    pub const ALL: [SortBy; 6] = [
        SortBy::Url,
        SortBy::Schedule,
        SortBy::LastRun,
        SortBy::NextRun,
        SortBy::Objects,
        SortBy::Status,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SortBy::Url => "url",
            SortBy::Schedule => "sched",
            SortBy::LastRun => "last",
            SortBy::NextRun => "next",
            SortBy::Objects => "objects",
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
    /// everything from the Objects block down — `m`, `*`, `o`, `t`, the Topics
    /// keys, `F10`, the reader's own keys, and even the "any key to close"
    /// line — was drawn off the bottom with no scrollbar, no ellipsis and no
    /// hint that there was more.
    Help { scroll: u16 },
    /// Typing an answer to a question — a new topic's name, a description.
    ///
    /// The prompt carries what it is for, so one input path serves every
    /// question and none of them needs its own mode.
    Prompt(Prompt),
    /// Choosing topics for one object, pinned by its id.
    ///
    /// The cursor moves over the topic list and Space toggles each on or off
    /// for that object, so tagging is a state you can see rather than a command
    /// you have to remember the syntax of.
    ///
    /// **The cursor is the mode's own, not `App::selected`.** It borrowed the
    /// index cursor at first, and `App::selected` belongs to the object list:
    /// every background refresh and every `ObjectsStored` event runs
    /// `clamp_selection`, which clamps it to the number of *objects*. With three
    /// objects on screen and twelve topics, sitting on topic 8 for thirty
    /// seconds moved the highlight to topic 2 on its own, and the next Space
    /// tagged whatever it had landed on. An overlay's cursor indexes the
    /// overlay's list; nothing else may touch it.
    Tagging {
        object: String,
        cursor: usize,
        /// The pager scroll to return to, when the tagger was opened from the
        /// reader. `None` when it was opened from the index.
        ///
        /// Without it, tagging an article you were reading dropped you back to
        /// the top of the index — the article closed by a keystroke that says
        /// nothing about closing it.
        reading: Option<u16>,
    },
    /// The pager: one object, full screen, scrolled.
    ///
    /// Pinned by id, not by the cursor. It used to re-resolve the article from
    /// `selected` on every frame, and the object list is reloaded underneath it —
    /// by `ObjectsStored` from the event stream, and by the 30-second refresh. Two
    /// new objects arriving while you read meant the pane silently switched to a
    /// different story, and `*` and `o` then starred and opened that one.
    Reading { object: String, scroll: u16 },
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

/// What the Objects view is currently displaying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectsSource {
    /// The newest objects, optionally scoped to one feed.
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
    pub objects: Vec<Object>,
    /// The domain records feeds hang off. Held so the Domains view can group by
    /// the real `Feed.domain -> Domain.id` relation instead of guessing from URLs.
    pub domains: Vec<Domain>,
    pub topics: Vec<Topic>,
    pub plugins: Vec<PluginInfo>,
    pub metrics: Metrics,
    pub log: VecDeque<LogLine>,

    /// Selected row in the active view.
    pub selected: usize,
    /// What the Objects view is currently showing.
    ///
    /// `objects` used to be a bare slot that three writers overwrote — the 30s
    /// resync, every `ObjectsStored` event, and a search — with no agreement
    /// about what was in it. So search results were silently replaced by the
    /// scoped feed's newest objects a few seconds after they appeared, under a
    /// stationary cursor, with nothing on screen saying the list had changed.
    /// Naming the source lets each writer refuse to clobber the others.
    pub objects_showing: ObjectsSource,
    /// When set, the Objects view is scoped to this feed.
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
            objects: Vec::new(),
            domains: Vec::new(),
            topics: Vec::new(),
            plugins: Vec::new(),
            metrics: Metrics::default(),
            log: VecDeque::with_capacity(256),
            selected: 0,
            objects_showing: ObjectsSource::Recent,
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
        let objects = (self.objects_showing == ObjectsSource::Recent).then(|| ObjectQuery {
            feed: self.scoped_feed.clone(),
            limit: 200,
            ..Default::default()
        });

        let (feeds, objects, domains, topics, plugins, metrics) = tokio::join!(
            self.client.feeds(),
            async {
                match &objects {
                    Some(query) => Some(self.client.objects(query).await),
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
        if let Some(Ok(objects)) = objects {
            self.objects = objects;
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

            Event::RunStarted {
                uri: source, url, ..
            } => {
                self.log(LogLevel::Info, format!("fetching {url}"));
                self.mark_running(&source.0);
            }

            Event::RunFinished {
                uri: source,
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

            Event::ObjectsStored { .. } => {
                // Cheaper and simpler than splicing ids into the list, and the
                // object view is only ever a few hundred rows. Skipped while a
                // search is showing, for the same reason `refresh` skips it.
                if self.objects_showing == ObjectsSource::Recent {
                    let query = ObjectQuery {
                        feed: self.scoped_feed.clone(),
                        limit: 200,
                        ..Default::default()
                    };
                    if let Ok(objects) = self.client.objects(&query).await {
                        self.objects = objects;
                        // Every other list mutation clamps; this one did not,
                        // stranding the cursor past the end of a shorter list
                        // where k/Up appeared dead and actions silently no-op'd.
                        self.clamp_selection();
                    }
                }
            }

            Event::JobDropped {
                uri: source,
                reason,
                ..
            } => {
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

            Event::UriUpdated { uri: source, .. } => self.refresh_feed(&source.0).await,

            Event::UriRemoved { uri: source, .. } => {
                self.feeds.retain(|f| f.id != source.0);
                self.clamp_selection();
            }

            Event::UriDiscovered { url, .. } => {
                self.log(LogLevel::Info, format!("discovered {url}"));
                self.refresh().await;
            }

            // Progress goes to the status line, not the log. A deep crawl
            // reports once per page and would otherwise push everything else
            // out of a scrollback the user is reading for feed outcomes; the
            // status line is exactly the transient surface this wants.
            Event::JobProgress {
                job,
                done,
                total,
                note,
                ..
            } => {
                let scale = if total > 0 {
                    format!("{done}/{total}")
                } else {
                    done.to_string()
                };
                self.set_status(if note.is_empty() {
                    format!("{job}: {scale}")
                } else {
                    format!("{job}: {scale} — {note}")
                });
            }

            // The outcome does go to the log: it is the one line that answers
            // "did that job work?" after the run is over.
            Event::JobFinished {
                job,
                status,
                summary,
                error,
                ..
            } => {
                let detail = summary
                    .or(error)
                    .unwrap_or_else(|| "no detail reported".into());
                let level = if status == "ok" {
                    LogLevel::Info
                } else {
                    LogLevel::Warn
                };
                self.log(level, format!("job {job} {status}: {detail}"));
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
                SortBy::Objects => a.object_count.cmp(&b.object_count),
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

    pub fn visible_objects(&self) -> Vec<&Object> {
        let needle = self.filter.to_lowercase();
        self.objects
            .iter()
            .filter(|i| {
                needle.is_empty()
                    || i.title().to_lowercase().contains(&needle)
                    || i.url().to_lowercase().contains(&needle)
            })
            .collect()
    }

    /// The Domains view's rows: each host with the feeds that belong to it.
    ///
    /// The join is on the domain record id a feed carries, never on its URL
    /// text. Matching hosts by substring looked equivalent and is not: a feed on
    /// `notexample.com` contains the string `example.com`, so it was counted
    /// under both hosts and every FEEDS and OBJECTS figure on the row was inflated.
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
        // dropped, and its objects with it, leaving totals that do not add up and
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
            View::Objects => self.visible_objects().len(),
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

    pub fn selected_object(&self) -> Option<Object> {
        self.visible_objects()
            .get(self.selected)
            .map(|i| (*i).clone())
    }

    /// The object an action applies to: the one being read if the reader is open,
    /// and otherwise the one under the cursor.
    ///
    /// Every object action goes through this rather than through
    /// [`selected_object`](Self::selected_object), so an action taken while reading
    /// cannot land on a different article than the one on screen.
    pub fn focused_object(&self) -> Option<Object> {
        match &self.mode {
            Mode::Reading { object: id, .. } => self
                .objects
                .iter()
                .find(|i| i.id.as_ref().is_some_and(|k| k.as_str() == id))
                .cloned(),
            _ => self.selected_object(),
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

fn status_rank(status: UriStatus) -> u8 {
    // Trouble sorts first: the reason to open the TUI is usually to find it.
    match status {
        UriStatus::Error => 0,
        UriStatus::Backoff => 1,
        UriStatus::New => 2,
        UriStatus::Ok => 3,
        UriStatus::Disabled => 4,
    }
}

/// A URL trimmed to what identifies it on screen.
pub fn short_url(url: &str) -> String {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .to_string()
}
