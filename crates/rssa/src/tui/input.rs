//! Key handling.
//!
//! F-keys as htop has them, with vim keys alongside for people who reach for
//! those first.

use super::app::{App, Confirm, Mode, Prompt, PromptKind, View};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rssa_client::{ItemQuery, UpdateFeed};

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
        Mode::Reading { item, scroll } => reading(app, key, item, scroll).await,
        Mode::Prompt(prompt) => prompting(app, key, prompt).await,
        Mode::Tagging {
            item,
            cursor,
            reading,
        } => tagging(app, key, item, cursor, reading).await,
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
        // there — which leaves `t` free to mean "tag" in the Items view, where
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

        KeyCode::Char('m') if app.view == View::Items => toggle_read(app).await,
        KeyCode::Char('*') if app.view == View::Items => toggle_star(app).await,
        KeyCode::Char('o') if app.view == View::Items => open_selected(app),
        KeyCode::Char('t') if app.view == View::Items => open_tagger(app),

        // Topics: add, describe, delete.
        KeyCode::Char('n') if app.view == View::Topics => {
            app.mode = Mode::Prompt(Prompt {
                kind: PromptKind::NewTopic,
                buffer: String::new(),
            });
        }
        KeyCode::Char('e') if app.view == View::Topics => {
            if let Some(topic) = app.topics.get(app.selected) {
                app.mode = Mode::Prompt(Prompt {
                    kind: PromptKind::DescribeTopic {
                        name: topic.name.clone(),
                    },
                    // Pre-filled, so `e` is edit rather than retype.
                    buffer: topic.description.clone().unwrap_or_default(),
                });
            }
        }
        KeyCode::F(9) | KeyCode::Char('d') if app.view == View::Topics => {
            if let Some(topic) = app.topics.get(app.selected) {
                app.mode = Mode::Confirming(Confirm::DeleteTopic {
                    name: topic.name.clone(),
                });
            }
        }

        KeyCode::Enter => enter(app).await,

        KeyCode::Char('R') => {
            app.refresh().await;
            app.set_status("refreshed");
        }

        _ => {}
    }

    Ok(false)
}

/// Enter drills in: a feed scopes the Items view to it, an item opens to read.
/// Step back one level. Returns false when there was nowhere to go.
///
/// The levels, outermost last: a filter or a search narrowing the list, then a
/// feed's items, then the feed list itself. `q` at the outermost level quits,
/// which is what makes walking in and out of a feed feel like mutt rather than
/// like a set of tabs that happen to be linked.
async fn back_out(app: &mut App) -> bool {
    if !app.filter.is_empty() {
        app.filter.clear();
        app.clamp_selection();
        return true;
    }

    if app.view == View::Items
        && (app.scoped_feed.is_some() || app.items_showing != super::app::ItemsSource::Recent)
    {
        // The scope and the search go together: both are "what the Items view
        // is currently narrowed to".
        app.scoped_feed = None;
        app.items_showing = super::app::ItemsSource::Recent;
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
                // request, and only the items were left alone when it failed —
                // so a timeout drilled into the feed and showed the previous
                // list under the new feed's title: two hundred articles
                // belonging to other feeds, headed `example.com/feed — 200
                // items`, until the thirty-second resync. Drilling in either
                // happens or it does not.
                let query = ItemQuery {
                    feed: Some(feed.id.clone()),
                    limit: 200,
                    ..Default::default()
                };
                match app.client.items(&query).await {
                    Ok(items) => {
                        app.scoped_feed = Some(feed.id);
                        app.items_showing = super::app::ItemsSource::Recent;
                        app.view = View::Items;
                        app.selected = 0;
                        app.items = items;
                    }
                    Err(e) => app.set_status(format!("could not load items: {e}")),
                }
            }
        }
        View::Items => {
            // Pin the id now, so the reader survives the list being reloaded
            // under it.
            let Some(id) = app.selected_item().and_then(|i| i.id.clone()) else {
                return;
            };
            app.mode = Mode::Reading {
                item: id.as_str().to_string(),
                scroll: 0,
            };
            // Opening an item marks it read, as any reader would.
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
async fn reading(app: &mut App, key: KeyEvent, item: String, scroll: u16) -> Result<bool> {
    /// A page is most of the screen, not all of it: mutt keeps a couple of
    /// lines of overlap so a sentence is never split across a keypress.
    const PAGE: u16 = 20;

    let set_scroll = |app: &mut App, to: u16| {
        app.mode = Mode::Reading {
            item: item.clone(),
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
        KeyCode::Char('t') => open_tagger(app),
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
    let items = app.visible_items();
    let count = items.len();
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
        .focused_item()
        .and_then(|item| item.id.clone())
        .and_then(|id| {
            items
                .iter()
                .position(|i| i.id.as_ref().is_some_and(|k| k == &id))
        })
    else {
        app.mode = Mode::Normal;
        app.set_status("that article is no longer in the list");
        return;
    };

    let next = current as isize + delta;
    if next < 0 || next as usize >= count {
        return;
    }
    let Some(id) = items[next as usize].id.clone() else {
        return;
    };

    // The cursor follows the reader, so leaving the pager puts the index on the
    // article you were last looking at.
    app.selected = next as usize;
    app.mode = Mode::Reading {
        item: id.as_str().to_string(),
        scroll: 0,
    };
    mark_read(app, true).await;
}

/// Open the topic picker for the item under the cursor.
///
/// The cursor is reused for the topic list while it is open, so it starts at
/// the top rather than wherever the item list happened to be.
/// Open the tag picker for the article in hand.
///
/// "In hand" is the pinned one when the pager is open and the selected row
/// otherwise — the same rule `o` and `*` follow. Reading the third story while
/// two new ones arrive moves the cursor off it, and taking the id from the
/// cursor tagged whichever story had slid under it.
fn open_tagger(app: &mut App) {
    let reading = match &app.mode {
        Mode::Reading { scroll, .. } => Some(*scroll),
        _ => None,
    };
    let focused = if reading.is_some() {
        app.focused_item()
    } else {
        app.selected_item()
    };
    let Some(id) = focused.and_then(|i| i.id.clone()) else {
        return;
    };
    if app.topics.is_empty() {
        app.set_status("no topics yet — add one in the Topics view (Tab)");
        return;
    }
    app.mode = Mode::Tagging {
        item: id.as_str().to_string(),
        cursor: 0,
        reading,
    };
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
        Confirm::DeleteTopic { name } => match app.client.remove_topic(&name).await {
            Ok(()) => {
                app.topics.retain(|t| t.name != name);
                app.clamp_selection();
                // The tag comes off every item, so anything showing them is
                // now stale.
                app.refresh().await;
                app.set_status(format!("removed topic `{name}`"));
            }
            Err(e) => app.set_status(format!("could not remove `{name}`: {e}")),
        },
    }

    Ok(false)
}

/// Typing an answer: a topic's name, or its description.
///
/// One handler for every question, because the prompt carries what it is for.
async fn prompting(app: &mut App, key: KeyEvent, mut prompt: Prompt) -> Result<bool> {
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,

        KeyCode::Enter => {
            app.mode = Mode::Normal;
            let answer = prompt.buffer.trim().to_string();
            match prompt.kind {
                PromptKind::NewTopic => {
                    if answer.is_empty() {
                        app.set_status("a topic needs a name");
                        return Ok(false);
                    }
                    match app.client.create_topic(&answer, None).await {
                        Ok(topic) => {
                            app.set_status(format!("created `{}`", topic.name));
                            app.refresh().await;
                        }
                        Err(e) => app.set_status(format!("could not create `{answer}`: {e}")),
                    }
                }
                PromptKind::DescribeTopic { name } => {
                    // An empty answer clears it, which is what backspacing the
                    // whole line plainly means.
                    let description = (!answer.is_empty()).then_some(answer.as_str());
                    match app.client.describe_topic(&name, description).await {
                        Ok(_) => {
                            app.set_status(format!("described `{name}`"));
                            app.refresh().await;
                        }
                        Err(e) => app.set_status(format!("could not describe `{name}`: {e}")),
                    }
                }
            }
        }

        KeyCode::Backspace => {
            prompt.buffer.pop();
            app.mode = Mode::Prompt(prompt);
        }

        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            prompt.buffer.push(c);
            app.mode = Mode::Prompt(prompt);
        }

        _ => {}
    }

    Ok(false)
}

/// Choosing this item's topics.
///
/// The cursor moves over the whole topic list and Space toggles each on or off
/// for the pinned item, so what an item carries is visible while you change it
/// rather than something you have to remember having typed.
async fn tagging(
    app: &mut App,
    key: KeyEvent,
    item: String,
    cursor: usize,
    reading: Option<u16>,
) -> Result<bool> {
    // Every arm that moves the cursor writes the mode back, because the cursor
    // lives in the mode — see `Mode::Tagging`.
    let stay = |app: &mut App, cursor: usize| {
        app.mode = Mode::Tagging {
            item: item.clone(),
            cursor,
            reading,
        };
    };

    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
            // Back to the article when the tagger was opened from it.
            app.mode = match reading {
                Some(scroll) => Mode::Reading {
                    item: item.clone(),
                    scroll,
                },
                None => Mode::Normal,
            };
        }
        KeyCode::Down | KeyCode::Char('j') => {
            let count = app.topics.len();
            if count > 0 {
                stay(app, (cursor + 1).min(count - 1));
            }
        }
        KeyCode::Up | KeyCode::Char('k') => {
            stay(app, cursor.saturating_sub(1));
        }
        KeyCode::Char(' ') => {
            let Some(topic) = app.topics.get(cursor).cloned() else {
                return Ok(false);
            };
            let carried = app
                .items
                .iter()
                .find(|i| i.id.as_ref().is_some_and(|k| k.as_str() == item))
                .is_some_and(|i| i.topics.contains(&topic.id));

            let result = if carried {
                app.client.untag_item(&item, &topic.name).await
            } else {
                app.client.tag_item(&item, &topic.name).await
            };

            match result {
                // Re-read the item so the overlay shows what is actually stored
                // rather than what we assume we just wrote.
                Ok(()) => match app.client.item(&item).await {
                    Ok(fresh) => {
                        if let Some(slot) = app.items.iter_mut().find(|i| i.id == fresh.id) {
                            *slot = fresh;
                        }
                    }
                    Err(e) => app.set_status(format!("could not re-read the item: {e}")),
                },
                Err(e) => app.set_status(format!("could not change `{}`: {e}", topic.name)),
            }
        }
        _ => {}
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

    match app.client.search(&query, None, 200).await {
        Ok(hits) => {
            app.items = hits.into_iter().map(|h| h.item).collect();
            app.items_showing = super::app::ItemsSource::Search(query.clone());
            app.view = View::Items;
            app.selected = 0;
            // The results are the server's answer, so the local filter would
            // only narrow them a second time and confuse the count.
            app.filter.clear();
            app.set_status(format!("{} result(s) for `{query}`", app.items.len()));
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
/// Split out so it can be tested, and taken from `focused_item` — the same
/// article `mark_read` writes to. Reading the current flag from the cursor
/// while writing through the pinned article made half of one action pinned and
/// half of it not: with the reader open on a story the cursor had drifted off,
/// `m` read another story's flag and applied it to the one on screen, which is
/// a no-op when they happen to agree and backwards when they do not.
fn toggle_read_to(app: &App) -> Option<bool> {
    app.focused_item().map(|item| !item.read)
}

async fn mark_read(app: &mut App, read: bool) {
    let Some(item) = app.focused_item() else {
        return;
    };
    let Some(id) = item.id.as_ref() else { return };

    if let Ok(updated) = app
        .client
        .set_item_flags(id.as_str(), Some(read), None)
        .await
    {
        if let Some(existing) = app.items.iter_mut().find(|i| i.id == updated.id) {
            *existing = updated;
        }
    }
}

async fn toggle_star(app: &mut App) {
    let Some(item) = app.focused_item() else {
        return;
    };
    let Some(id) = item.id.as_ref() else { return };

    match app
        .client
        .set_item_flags(id.as_str(), None, Some(!item.starred))
        .await
    {
        Ok(updated) => {
            let starred = updated.starred;
            if let Some(existing) = app.items.iter_mut().find(|i| i.id == updated.id) {
                *existing = updated;
            }
            app.set_status(if starred { "starred" } else { "unstarred" });
        }
        Err(e) => app.set_status(format!("could not update the item: {e}")),
    }
}

/// Open the selected item in the user's browser.
fn open_selected(app: &mut App) {
    let Some(item) = app.focused_item() else {
        return;
    };
    if item.url.is_empty() {
        app.set_status("this item has no URL");
        return;
    }

    let browser = std::env::var("BROWSER").unwrap_or_else(|_| "xdg-open".to_string());

    // Detached, with its output silenced: a browser writing to stdout would
    // corrupt the alternate screen.
    match std::process::Command::new(&browser)
        .arg(&item.url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => app.set_status(format!("opened in {browser}")),
        Err(e) => app.set_status(format!("could not run {browser}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rssa_client::Client;
    use rssa_core::model::{Item, Topic};

    fn app() -> App {
        let client = Client::new("http://127.0.0.1:1", None).expect("a client");
        App::new(client)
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

    fn feed(id: &str, url: &str) -> rssa_client::Feed {
        rssa_client::Feed {
            id: id.into(),
            url: url.into(),
            domain: "d1".into(),
            parent: None,
            title: None,
            downloaders: vec!["feed".into()],
            schedules: vec!["@hourly".into()],
            enabled: true,
            status: rssa_core::model::SourceStatus::Ok,
            last_run: None,
            next_run: None,
            last_error: None,
            failure_count: 0,
            backoff_until: None,
            item_count: 0,
            extract_rules: Vec::new(),
            config: Default::default(),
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

    /// `t` in the reader tags the article being read, not the row under it.
    ///
    /// The list is reloaded under the pager constantly and it is newest-first,
    /// so the cursor drifts off the open article within seconds of two stories
    /// arriving. `o` and `*` were already pinned; the tagger took the id from
    /// the cursor and so put the topic on whichever story had slid underneath.
    #[test]
    fn tagging_from_the_reader_tags_the_article_being_read() {
        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", "First"), item("i2", "Second")];
        app.topics = vec![topic("rust")];
        app.selected = 1;
        app.mode = Mode::Reading {
            item: "i2".into(),
            scroll: 7,
        };

        // Two newer stories arrive; the cursor now points somewhere else.
        app.items = vec![
            item("i3", "Newest"),
            item("i4", "Newer"),
            item("i1", "First"),
            item("i2", "Second"),
        ];
        assert_eq!(
            app.selected_item().map(|i| i.title.clone()),
            Some("Newer".into()),
            "the cursor really has drifted, or this test proves nothing"
        );

        open_tagger(&mut app);
        match &app.mode {
            Mode::Tagging {
                item,
                cursor,
                reading,
            } => {
                assert_eq!(item, "i2", "the tagger must be pinned to the open article");
                assert_eq!(*cursor, 0);
                assert_eq!(
                    *reading,
                    Some(7),
                    "and must remember the page the reader was on"
                );
            }
            other => panic!("expected the tagger to open: {other:?}"),
        }
    }

    /// Closing the tagger returns to the article it was opened from.
    #[tokio::test]
    async fn leaving_the_tagger_goes_back_to_the_reader() {
        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", "First")];
        app.topics = vec![topic("rust"), topic("news")];
        app.mode = Mode::Reading {
            item: "i1".into(),
            scroll: 12,
        };
        open_tagger(&mut app);

        handle(&mut app, key(KeyCode::Esc)).await.unwrap();
        assert_eq!(
            app.mode,
            Mode::Reading {
                item: "i1".into(),
                scroll: 12
            },
            "Esc in the tagger must not close the article as well"
        );
    }

    /// A failed drill-in leaves the view where it was.
    ///
    /// The scope, the view and the cursor were committed before the request and
    /// only `items` was left alone on failure, so a timeout showed the previous
    /// feed's two hundred articles under the new feed's title and count until
    /// the thirty-second resync.
    #[tokio::test]
    async fn drilling_into_a_feed_that_cannot_be_read_changes_nothing() {
        let mut app = app();
        app.view = View::Feeds;
        app.feeds = vec![feed("f1", "https://example.com/feed")];
        app.items = vec![item("i1", "belongs to another feed")];
        app.selected = 0;

        // The client points at a port with nothing on it, so the request fails.
        enter(&mut app).await;

        assert_eq!(
            app.view,
            View::Feeds,
            "a drill-in that could not load must not switch view"
        );
        assert!(
            app.scoped_feed.is_none(),
            "and must not claim a scope it cannot show"
        );
        assert_eq!(
            app.items.len(),
            1,
            "the old list is still the old list, not this feed's"
        );
    }

    /// `J` moves to the article after the one on screen, not after the cursor.
    ///
    /// Nothing re-syncs `selected` to the pinned article when the list reloads
    /// underneath it, so stepping from the cursor moved to an article NEWER
    /// than the one being read — the direction `K` is for — skipped its real
    /// successor, and marked whatever it landed on as read.
    #[tokio::test]
    async fn the_pager_steps_from_the_article_on_screen() {
        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", "First"), item("i2", "Second")];
        app.selected = 1;
        app.mode = Mode::Reading {
            item: "i2".into(),
            scroll: 0,
        };

        // Two newer stories arrive; the list is newest-first, so every row
        // shifts down by two and the cursor now points at "First".
        app.items = vec![
            item("i3", "Newest"),
            item("i4", "Newer"),
            item("i1", "First"),
            item("i2", "Second"),
        ];
        assert_eq!(
            app.selected_item().map(|i| i.title.clone()),
            Some("Newer".into()),
            "the cursor really has drifted off the article being read, or this \
             test proves nothing"
        );

        // `K` is "previous", which from the last item is the one before it.
        move_in_pager(&mut app, -1).await;
        match &app.mode {
            Mode::Reading { item, .. } => assert_eq!(
                item, "i1",
                "stepping back from `i2` must reach `i1`, not whatever is next \
                 to the cursor"
            ),
            other => panic!("still reading, surely: {other:?}"),
        }

        // And forward again returns to where we were.
        move_in_pager(&mut app, 1).await;
        match &app.mode {
            Mode::Reading { item, .. } => assert_eq!(item, "i2"),
            other => panic!("still reading, surely: {other:?}"),
        }
    }

    /// When the article has left the window, the reader closes and says so.
    ///
    /// Stepping from the pinned article returned without moving — `J` and `K`
    /// dead on the "no longer in the list" screen. Falling back to the cursor
    /// instead was worse: `App::selected` is never resynced to the pinned
    /// article, so it landed on a story several places from the one that had
    /// been on screen and marked THAT read, which is the defect the pinning
    /// exists to prevent.
    #[tokio::test]
    async fn the_pager_leaves_when_the_article_has_left_the_list() {
        let mut app = app();
        app.view = View::Items;
        app.items = vec![
            item("i1", "First"),
            item("i2", "Second"),
            item("i3", "Third"),
        ];
        // A cursor several rows from where the article was — the drift that
        // makes falling back to it wrong.
        app.selected = 0;
        app.mode = Mode::Reading {
            item: "gone".into(),
            scroll: 0,
        };
        assert!(
            app.focused_item().is_none(),
            "the pinned article is not in the list, or this test proves nothing"
        );

        move_in_pager(&mut app, 1).await;

        assert_eq!(
            app.mode,
            Mode::Normal,
            "there is no next article when there is no current one"
        );
        assert!(
            app.items.iter().all(|i| !i.read),
            "and nothing may be marked read on the way out"
        );
    }

    /// `m` in the reader marks the article being read, not the row under it.
    ///
    /// It read the current flag from the cursor and wrote through the pinned
    /// article, so half the action was pinned and half was not: with a story
    /// open that the cursor had drifted off, `m` read some other story's flag
    /// and applied it here — sometimes a no-op, sometimes the wrong way round.
    #[tokio::test]
    async fn marking_read_in_the_reader_uses_the_article_being_read() {
        let mut app = app();
        app.view = View::Items;

        let mut read_already = item("i1", "First");
        read_already.read = true;
        let unread = item("i2", "Second");
        app.items = vec![read_already, unread];

        // Reading the unread one, with the cursor on the read one.
        app.selected = 0;
        app.mode = Mode::Reading {
            item: "i2".into(),
            scroll: 0,
        };

        let focused = app.focused_item().expect("the pinned article");
        assert!(!focused.read, "the article being read is unread");
        assert!(
            app.selected_item().expect("the cursor's row").read,
            "and the row under the cursor is not, or this test proves nothing"
        );

        assert_eq!(
            toggle_read_to(&app),
            Some(true),
            "`m` must mark the article being read as READ — taking the flag \
             from the row under the cursor would say `false` here"
        );
    }

    /// The tagger's cursor is its own, and a background refresh cannot move it.
    ///
    /// It used to borrow `App::selected`, which belongs to the item list: every
    /// 30-second refresh and every `ItemsStored` runs `clamp_selection`, so
    /// three items on screen and twelve topics meant the highlight walked back
    /// to topic 3 on its own and the next Space toggled whatever it landed on.
    #[tokio::test]
    async fn a_refresh_cannot_move_the_tag_cursor() {
        let mut app = app();
        app.view = View::Items;
        app.items = vec![item("i1", "a"), item("i2", "b"), item("i3", "c")];
        app.topics = (0..12).map(|i| topic(&format!("t{i}"))).collect();
        app.mode = Mode::Reading {
            item: "i1".into(),
            scroll: 0,
        };
        open_tagger(&mut app);

        for _ in 0..8 {
            handle(&mut app, key(KeyCode::Char('j'))).await.unwrap();
        }
        assert!(matches!(app.mode, Mode::Tagging { cursor: 8, .. }));

        // What the refresh timer does to the item cursor.
        app.clamp_selection();

        assert!(
            matches!(app.mode, Mode::Tagging { cursor: 8, .. }),
            "the tag cursor must not follow the item list: {:?}",
            app.mode
        );
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
}
