//! Key handling.
//!
//! F-keys as htop has them, with vim keys alongside for people who reach for
//! those first.

use super::app::{App, Confirm, EventsSource, Mode, View};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rssa_client::{EventQuery, UpdateFeed};

/// Handle one terminal event. Returns `true` when the TUI should exit.
pub async fn handle(app: &mut App, event: Event) -> Result<bool> {
    let Event::Key(key) = event else {
        return Ok(false);
    };

    // Key *releases* also arrive on some terminals; acting on both would run
    // every action twice.
    if key.kind != KeyEventKind::Press {
        return Ok(false);
    }

    // Ctrl-C quits from ANY mode. Checking it only inside `normal()` meant that
    // in the filter box it was swallowed by the `Char(c)` arm and appended a
    // literal "c" to the query, and in an overlay it merely closed the overlay.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Ok(true);
    }

    match app.mode.clone() {
        Mode::Help { scroll } => {
            // Movement scrolls; anything else closes, which is what the
            // overlay says and what every other help screen does.
            let step = |by: i32| Mode::Help {
                scroll: (scroll as i32 + by).max(0) as u16,
            };
            app.mode = match key.code {
                KeyCode::Down | KeyCode::Char('j') => step(1),
                KeyCode::Up | KeyCode::Char('k') => step(-1),
                KeyCode::PageDown | KeyCode::Char(' ') => step(10),
                KeyCode::PageUp | KeyCode::Char('-') => step(-10),
                KeyCode::Home | KeyCode::Char('g') => Mode::Help { scroll: 0 },
                _ => Mode::Normal,
            };
            Ok(false)
        }
        Mode::Reading { event, scroll } => reading(app, key, event, scroll).await,
        Mode::Confirming(confirm) => confirming(app, key, confirm).await,
        Mode::Filtering => text_entry(app, key, false).await,
        Mode::Searching => text_entry(app, key, true).await,
        Mode::Normal => normal(app, key).await,
    }
}

async fn normal(app: &mut App, key: KeyEvent) -> Result<bool> {
    match key.code {
        // `q` walks you out, one level at a time, and quits only when there is
        // nowhere left to go back to. That is mutt's shape: the index is a
        // place you are, and leaving a feed is not the same gesture as leaving
        // the program. F10 quits from anywhere, for when it is.
        KeyCode::F(10) => return Ok(true),
        KeyCode::Char('q') => {
            if !back_out(app).await {
                return Ok(true);
            }
        }

        KeyCode::F(1) | KeyCode::Char('?') => app.mode = Mode::Help { scroll: 0 },

        KeyCode::Tab => {
            app.view = app.view.next();
            app.select_default();
        }
        KeyCode::BackTab => {
            app.view = app.view.previous();
            app.select_default();
        }

        KeyCode::Down | KeyCode::Char('j') => app.select_next(),
        KeyCode::Up | KeyCode::Char('k') => app.select_previous(),
        KeyCode::PageDown => app.page_down(20),
        KeyCode::PageUp => app.page_up(20),
        KeyCode::Home | KeyCode::Char('g') => app.select_first(),
        KeyCode::End | KeyCode::Char('G') => app.select_last(),

        KeyCode::F(4) => {
            app.filter.clear();
            app.mode = Mode::Filtering;
        }
        KeyCode::F(3) | KeyCode::Char('/') => {
            app.filter.clear();
            app.mode = Mode::Searching;
        }

        // Esc is `q` without the quit: it peels back, and does nothing at the
        // top rather than closing the program on a stray keypress.
        KeyCode::Esc => {
            back_out(app).await;
        }

        // The tree is a property of the FEED list, so the letter is only bound
        // there — which leaves `t` free for the Events view, where
        // that is the obvious thing for it to mean.
        KeyCode::F(5) => {
            app.tree = !app.tree;
            app.set_status(if app.tree { "tree view" } else { "flat view" });
        }
        KeyCode::Char('t') if app.view == View::Feeds => {
            app.tree = !app.tree;
            app.set_status(if app.tree { "tree view" } else { "flat view" });
        }

        KeyCode::F(6) | KeyCode::Char('s') => {
            app.sort = app.sort.next();
            app.set_status(format!("sorted by {}", app.sort.label()));
        }
        KeyCode::Char('r') => {
            app.sort_reversed = !app.sort_reversed;
        }

        // Every action below is gated on the view it belongs to.
        //
        // `app.selected` is a row index into whatever view is showing, so an
        // ungated action reads it against a different list: F8 in the Domains
        // view used to disable `visible_feeds()[selected]` — a feed not on
        // screen and unrelated to the highlighted domain — and report success.
        KeyCode::F(7) | KeyCode::Char('f') if app.view == View::Feeds => fetch_selected(app).await,
        KeyCode::F(8) | KeyCode::Char('e') if app.view == View::Feeds => toggle_selected(app).await,
        KeyCode::F(9) | KeyCode::Char('d') if app.view == View::Feeds => confirm_delete(app),

        KeyCode::Char('m') if app.view == View::Events => toggle_read(app).await,
        KeyCode::Char('*') if app.view == View::Events => toggle_star(app).await,
        KeyCode::Char('o') if app.view == View::Events => open_selected(app),
        KeyCode::Char('!') if app.view == View::Events => toggle_valid(app).await,

        KeyCode::Enter => enter(app).await,

        KeyCode::Char('R') => {
            app.refresh().await;
            app.set_status("refreshed");
        }

        _ => {}
    }

    Ok(false)
}

/// Enter drills in: a feed scopes the Events view to it, an event opens to read.
/// Step back one level. Returns false when there was nowhere to go.
///
/// The levels, outermost last: a filter or a search narrowing the list, then a
/// feed's events, then the feed list itself. `q` at the outermost level quits,
/// which is what makes walking in and out of a feed feel like mutt rather than
/// like a set of tabs that happen to be linked.
async fn back_out(app: &mut App) -> bool {
    if !app.filter.is_empty() {
        app.filter.clear();
        app.clamp_selection();
        return true;
    }

    if app.view == View::Events
        && (app.scoped_feed.is_some() || app.events_showing != EventsSource::Recent)
    {
        // The scope and the search go together: both are "what the Events view
        // is currently narrowed to".
        app.scoped_feed = None;
        app.events_showing = EventsSource::Recent;
        app.view = View::Feeds;
        app.select_default();
        app.refresh().await;
        return true;
    }

    // Any other view is one Tab away from the feed list, so backing out of it
    // means going there rather than leaving.
    if app.view != View::Feeds {
        app.view = View::Feeds;
        app.select_default();
        return true;
    }

    false
}

async fn enter(app: &mut App) {
    match app.view {
        View::Feeds => {
            if let Some(feed) = app.selected_feed() {
                // Fetch FIRST, switch after.
                //
                // The scope, the view and the cursor were committed before the
                // request, and only the events were left alone when it failed —
                // so a timeout drilled into the feed and showed the previous
                // list under the new feed's title: two hundred stories
                // belonging to other feeds, headed `example.com/feed — 200
                // events`, until the thirty-second resync. Drilling in either
                // happens or it does not.
                let query = EventQuery {
                    feed: Some(feed.id.clone()),
                    limit: 200,
                    ..Default::default()
                };
                match app.client.events(&query).await {
                    Ok(events) => {
                        app.scoped_feed = Some(feed.id);
                        app.events_showing = EventsSource::Recent;
                        app.view = View::Events;
                        app.selected = 0;
                        app.events = events;
                    }
                    Err(e) => app.set_status(format!("could not load events: {e}")),
                }
            }
        }
        View::Events => {
            // Pin the URL now, so the reader survives the list being reloaded
            // under it.
            let Some(url) = app.selected_event().map(|e| e.url) else {
                return;
            };
            app.mode = Mode::Reading {
                event: url,
                scroll: 0,
            };
            // Opening an event marks it read, as any reader would.
            mark_read(app, true).await;
        }
        _ => {}
    }
}

/// The pager, with mutt's keys.
///
/// Space pages down, `q` and Esc go back to the index, and `J`/`K` move to the
/// next and previous article without leaving the pager — which is the thing
/// that makes reading a feed feel like reading a mailbox rather than like
/// opening and closing a series of dialogs.
async fn reading(app: &mut App, key: KeyEvent, event: String, scroll: u16) -> Result<bool> {
    /// A page is most of the screen, not all of it: mutt keeps a couple of
    /// lines of overlap so a sentence is never split across a keypress.
    const PAGE: u16 = 20;

    let set_scroll = |app: &mut App, to: u16| {
        app.mode = Mode::Reading {
            event: event.clone(),
            scroll: to,
        };
    };

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.mode = Mode::Normal;
        }

        KeyCode::Char(' ') | KeyCode::PageDown => set_scroll(app, scroll.saturating_add(PAGE)),
        KeyCode::Char('-') | KeyCode::PageUp => set_scroll(app, scroll.saturating_sub(PAGE)),
        KeyCode::Down | KeyCode::Char('j') => set_scroll(app, scroll.saturating_add(1)),
        KeyCode::Up | KeyCode::Char('k') => set_scroll(app, scroll.saturating_sub(1)),
        KeyCode::Home | KeyCode::Char('g') => set_scroll(app, 0),

        // Next and previous article, staying in the pager.
        KeyCode::Enter | KeyCode::Char('J') => move_in_pager(app, 1).await,
        KeyCode::Char('K') => move_in_pager(app, -1).await,

        KeyCode::Char('o') => open_selected(app),
        KeyCode::Char('*') => toggle_star(app).await,
        KeyCode::Char('!') => toggle_valid(app).await,
        _ => {}
    }
    Ok(false)
}

/// Step the index cursor and re-pin the pager to whatever it lands on.
///
/// Reading a feed is a sequence, so the pager moves through it. Stepping past
/// either end simply stops rather than wrapping, because wrapping in a reader
/// means re-reading what you just finished without noticing.
async fn move_in_pager(app: &mut App, delta: isize) {
    let events = app.visible_events();
    let count = events.len();
    if count == 0 {
        return;
    }

    // Stepped from where the ARTICLE is, not from where the cursor is.
    //
    // It used to be `app.selected + delta`, and nothing re-syncs `selected` to
    // the pinned article when the list reloads underneath it. Two new stories
    // arriving while you read shift every row down by two, so `J` ("next")
    // moved to an article two places NEWER than the one on screen — the
    // direction `K` is for — skipped the real successor entirely, and marked
    // the story it landed on as read. Every other reader action was already
    // pinned; this one was not.
    // The article has left the window: close the reader and say so.
    //
    // Three behaviours were tried here and the first two were wrong. Returning
    // early left `J` and `K` dead on the "no longer in the list" screen, with
    // nothing to do but `q`. Falling back to `app.selected` was worse: that
    // cursor is never resynced to the pinned article, so stepping from it
    // landed on a story several places away from the one that had been on
    // screen and marked THAT read — which is the defect the pinning was
    // written to fix, reintroduced for the out-of-window case.
    //
    // There is no next article, because there is no current one. Leaving is the
    // only honest answer, and it marks nothing.
    let Some(current) = app
        .focused_event()
        .and_then(|event| events.iter().position(|e| e.url == event.url))
    else {
        app.mode = Mode::Normal;
        app.set_status("that article is no longer in the list");
        return;
    };

    let next = current as isize + delta;
    if next < 0 || next as usize >= count {
        return;
    }
    let url = events[next as usize].url.clone();

    // The cursor follows the reader, so leaving the pager puts the index on the
    // article you were last looking at.
    app.selected = next as usize;
    app.mode = Mode::Reading {
        event: url,
        scroll: 0,
    };
    mark_read(app, true).await;
}

async fn confirming(app: &mut App, key: KeyEvent, confirm: Confirm) -> Result<bool> {
    // Anything but an explicit `y` cancels.
    if !matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
        app.mode = Mode::Normal;
        app.set_status("cancelled");
        return Ok(false);
    }

    app.mode = Mode::Normal;
    match confirm {
        Confirm::DeleteFeed { id, url } => match app.client.remove_feed(&id).await {
            Ok(()) => {
                app.feeds.retain(|f| f.id != id);
                app.clamp_selection();
                app.set_status(format!("removed {url}"));
            }
            Err(e) => app.set_status(format!("could not remove {url}: {e}")),
        },
    }

    Ok(false)
}

/// The filter and search boxes.
async fn text_entry(app: &mut App, key: KeyEvent, is_search: bool) -> Result<bool> {
    match key.code {
        KeyCode::Esc => {
            app.filter.clear();
            app.mode = Mode::Normal;
            app.clamp_selection();
        }

        KeyCode::Enter => {
            app.mode = Mode::Normal;
            if is_search {
                run_search(app).await;
            }
            app.clamp_selection();
        }

        KeyCode::Backspace => {
            app.filter.pop();
            app.clamp_selection();
        }

        // Modified characters are not text. Without this, Ctrl-D and friends
        // append their bare letter to the query.
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.filter.push(c);
            app.clamp_selection();
        }

        _ => {}
    }

    Ok(false)
}

async fn run_search(app: &mut App) {
    let query = app.filter.clone();
    if query.trim().is_empty() {
        return;
    }

    match app.client.search(&query, 200).await {
        Ok(hits) => {
            app.events = hits.into_iter().map(|h| h.event).collect();
            app.events_showing = EventsSource::Search(query.clone());
            app.view = View::Events;
            app.selected = 0;
            // The results are the server's answer, so the local filter would
            // only narrow them a second time and confuse the count.
            app.filter.clear();
            app.set_status(format!("{} result(s) for `{query}`", app.events.len()));
        }
        Err(e) => app.set_status(format!("search failed: {e}")),
    }
}

async fn fetch_selected(app: &mut App) {
    let Some(feed) = app.selected_feed() else {
        return;
    };
    match app.client.fetch_feed(&feed.id).await {
        Ok(_) => app.set_status(format!(
            "queued a fetch of {}",
            super::app::short_url(&feed.url)
        )),
        Err(e) => app.set_status(format!("could not queue a fetch: {e}")),
    }
}

async fn toggle_selected(app: &mut App) {
    let Some(feed) = app.selected_feed() else {
        return;
    };
    let enabled = !feed.enabled;

    match app
        .client
        .update_feed(
            &feed.id,
            &UpdateFeed {
                enabled: Some(enabled),
                ..Default::default()
            },
        )
        .await
    {
        Ok(updated) => {
            if let Some(existing) = app.feeds.iter_mut().find(|f| f.id == updated.id) {
                *existing = updated;
            }
            app.set_status(format!(
                "{} {}",
                if enabled { "enabled" } else { "disabled" },
                super::app::short_url(&feed.url)
            ));
        }
        Err(e) => app.set_status(format!("could not update the feed: {e}")),
    }
}

fn confirm_delete(app: &mut App) {
    if app.view != View::Feeds {
        return;
    }
    if let Some(feed) = app.selected_feed() {
        app.mode = Mode::Confirming(Confirm::DeleteFeed {
            id: feed.id,
            url: feed.url,
        });
    }
}

async fn toggle_read(app: &mut App) {
    let Some(read) = toggle_read_to(app) else {
        return;
    };
    mark_read(app, read).await;
}

/// What `m` would set the read flag to, or `None` when there is nothing to act
/// on.
///
/// Split out so it can be tested, and taken from `focused_event` — the same
/// story `mark_read` writes to. Reading the current flag from the cursor
/// while writing through the pinned story made half of one action pinned and
/// half of it not: with the reader open on a story the cursor had drifted off,
/// `m` read another story's flag and applied it to the one on screen, which is
/// a no-op when they happen to agree and backwards when they do not.
fn toggle_read_to(app: &App) -> Option<bool> {
    app.focused_event().map(|event| !event.read)
}

async fn mark_read(app: &mut App, read: bool) {
    let Some(event) = app.focused_event() else {
        return;
    };
    if let Ok(updated) = app
        .client
        .set_event_flags(&event.url, Some(read), None, None)
        .await
    {
        app.replace_event(updated);
    }
}

async fn toggle_star(app: &mut App) {
    let Some(event) = app.focused_event() else {
        return;
    };
    match app
        .client
        .set_event_flags(&event.url, None, Some(!event.starred), None)
        .await
    {
        Ok(updated) => {
            let starred = updated.starred;
            app.replace_event(updated);
            app.set_status(if starred { "starred" } else { "unstarred" });
        }
        Err(e) => app.set_status(format!("could not update the event: {e}")),
    }
}

/// `!` records a verdict: this is not a story, or it is after all.
async fn toggle_valid(app: &mut App) {
    let Some(event) = app.focused_event() else {
        return;
    };
    match app
        .client
        .set_event_flags(&event.url, None, None, Some(!event.valid))
        .await
    {
        Ok(updated) => {
            let valid = updated.valid;
            app.replace_event(updated);
            app.set_status(if valid {
                "marked valid"
            } else {
                "marked invalid"
            });
        }
        Err(e) => app.set_status(format!("could not update the event: {e}")),
    }
}

/// Open the focused event in the user's browser.
fn open_selected(app: &mut App) {
    let Some(event) = app.focused_event() else {
        return;
    };

    let browser = std::env::var("BROWSER").unwrap_or_else(|_| "xdg-open".to_string());

    // Detached, with its output silenced: a browser writing to stdout would
    // corrupt the alternate screen.
    match std::process::Command::new(&browser)
        .arg(&event.url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => app.set_status(format!("opened in {browser}")),
        Err(e) => app.set_status(format!("could not run {browser}: {e}")),
    }
}
