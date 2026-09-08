//! Key handling.
//!
//! F-keys as htop has them, with vim keys alongside for people who reach for
//! those first.

use super::app::{App, Confirm, Mode, Prompt, PromptKind, View};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rssa_client::{ObjectQuery, UpdateFeed};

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
        Mode::Reading { object, scroll } => reading(app, key, object, scroll).await,
        Mode::Prompt(prompt) => prompting(app, key, prompt).await,
        Mode::Tagging {
            object,
            cursor,
            reading,
        } => tagging(app, key, object, cursor, reading).await,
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
        // there — which leaves `t` free to mean "tag" in the Objects view, where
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

        KeyCode::Char('m') if app.view == View::Objects => toggle_read(app).await,
        KeyCode::Char('*') if app.view == View::Objects => toggle_star(app).await,
        KeyCode::Char('o') if app.view == View::Objects => open_selected(app),
        KeyCode::Char('t') if app.view == View::Objects => open_tagger(app),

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

/// Enter drills in: a feed scopes the Objects view to it, an object opens to read.
/// Step back one level. Returns false when there was nowhere to go.
///
/// The levels, outermost last: a filter or a search narrowing the list, then a
/// feed's objects, then the feed list itself. `q` at the outermost level quits,
/// which is what makes walking in and out of a feed feel like mutt rather than
/// like a set of tabs that happen to be linked.
async fn back_out(app: &mut App) -> bool {
    if !app.filter.is_empty() {
        app.filter.clear();
        app.clamp_selection();
        return true;
    }

    if app.view == View::Objects
        && (app.scoped_feed.is_some() || app.objects_showing != super::app::ObjectsSource::Recent)
    {
        // The scope and the search go together: both are "what the Objects view
        // is currently narrowed to".
        app.scoped_feed = None;
        app.objects_showing = super::app::ObjectsSource::Recent;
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
                // request, and only the objects were left alone when it failed —
                // so a timeout drilled into the feed and showed the previous
                // list under the new feed's title: two hundred articles
                // belonging to other feeds, headed `example.com/feed — 200
                // objects`, until the thirty-second resync. Drilling in either
                // happens or it does not.
                let query = ObjectQuery {
                    feed: Some(feed.id.clone()),
                    limit: 200,
                    ..Default::default()
                };
                match app.client.objects(&query).await {
                    Ok(objects) => {
                        app.scoped_feed = Some(feed.id);
                        app.objects_showing = super::app::ObjectsSource::Recent;
                        app.view = View::Objects;
                        app.selected = 0;
                        app.objects = objects;
                    }
                    Err(e) => app.set_status(format!("could not load objects: {e}")),
                }
            }
        }
        View::Objects => {
            // Pin the id now, so the reader survives the list being reloaded
            // under it.
            let Some(id) = app.selected_object().and_then(|i| i.id.clone()) else {
                return;
            };
            app.mode = Mode::Reading {
                object: id.as_str().to_string(),
                scroll: 0,
            };
            // Opening an object marks it read, as any reader would.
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
async fn reading(app: &mut App, key: KeyEvent, object: String, scroll: u16) -> Result<bool> {
    /// A page is most of the screen, not all of it: mutt keeps a couple of
    /// lines of overlap so a sentence is never split across a keypress.
    const PAGE: u16 = 20;

    let set_scroll = |app: &mut App, to: u16| {
        app.mode = Mode::Reading {
            object: object.clone(),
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
    let objects = app.visible_objects();
    let count = objects.len();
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
        .focused_object()
        .and_then(|object| object.id.clone())
        .and_then(|id| {
            objects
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
    let Some(id) = objects[next as usize].id.clone() else {
        return;
    };

    // The cursor follows the reader, so leaving the pager puts the index on the
    // article you were last looking at.
    app.selected = next as usize;
    app.mode = Mode::Reading {
        object: id.as_str().to_string(),
        scroll: 0,
    };
    mark_read(app, true).await;
}

/// Open the topic picker for the object under the cursor.
///
/// The cursor is reused for the topic list while it is open, so it starts at
/// the top rather than wherever the object list happened to be.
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
        app.focused_object()
    } else {
        app.selected_object()
    };
    let Some(id) = focused.and_then(|i| i.id.clone()) else {
        return;
    };
    if app.topics.is_empty() {
        app.set_status("no topics yet — add one in the Topics view (Tab)");
        return;
    }
    app.mode = Mode::Tagging {
        object: id.as_str().to_string(),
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
                // The tag comes off every object, so anything showing them is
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

/// Choosing this object's topics.
///
/// The cursor moves over the whole topic list and Space toggles each on or off
/// for the pinned object, so what an object carries is visible while you change it
/// rather than something you have to remember having typed.
async fn tagging(
    app: &mut App,
    key: KeyEvent,
    object: String,
    cursor: usize,
    reading: Option<u16>,
) -> Result<bool> {
    // Every arm that moves the cursor writes the mode back, because the cursor
    // lives in the mode — see `Mode::Tagging`.
    let stay = |app: &mut App, cursor: usize| {
        app.mode = Mode::Tagging {
            object: object.clone(),
            cursor,
            reading,
        };
    };

    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
            // Back to the article when the tagger was opened from it.
            app.mode = match reading {
                Some(scroll) => Mode::Reading {
                    object: object.clone(),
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
                .objects
                .iter()
                .find(|i| i.id.as_ref().is_some_and(|k| k.as_str() == object))
                .is_some_and(|i| i.topics.contains(&topic.id));

            let result = if carried {
                app.client.untag_object(&object, &topic.name).await
            } else {
                app.client.tag_object(&object, &topic.name).await
            };

            match result {
                // Re-read the object so the overlay shows what is actually stored
                // rather than what we assume we just wrote.
                Ok(()) => match app.client.object(&object).await {
                    Ok(fresh) => {
                        if let Some(slot) = app.objects.iter_mut().find(|i| i.id == fresh.id) {
                            *slot = fresh;
                        }
                    }
                    Err(e) => app.set_status(format!("could not re-read the object: {e}")),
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
            app.objects = hits.into_iter().map(|h| h.object).collect();
            app.objects_showing = super::app::ObjectsSource::Search(query.clone());
            app.view = View::Objects;
            app.selected = 0;
            // The results are the server's answer, so the local filter would
            // only narrow them a second time and confuse the count.
            app.filter.clear();
            app.set_status(format!("{} result(s) for `{query}`", app.objects.len()));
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
/// Split out so it can be tested, and taken from `focused_object` — the same
/// article `mark_read` writes to. Reading the current flag from the cursor
/// while writing through the pinned article made half of one action pinned and
/// half of it not: with the reader open on a story the cursor had drifted off,
/// `m` read another story's flag and applied it to the one on screen, which is
/// a no-op when they happen to agree and backwards when they do not.
fn toggle_read_to(app: &App) -> Option<bool> {
    app.focused_object().map(|object| !object.read)
}

async fn mark_read(app: &mut App, read: bool) {
    let Some(object) = app.focused_object() else {
        return;
    };
    let Some(id) = object.id.as_ref() else { return };

    if let Ok(updated) = app
        .client
        .set_object_flags(id.as_str(), Some(read), None)
        .await
    {
        if let Some(existing) = app.objects.iter_mut().find(|i| i.id == updated.id) {
            *existing = updated;
        }
    }
}

async fn toggle_star(app: &mut App) {
    let Some(object) = app.focused_object() else {
        return;
    };
    let Some(id) = object.id.as_ref() else { return };

    match app
        .client
        .set_object_flags(id.as_str(), None, Some(!object.starred))
        .await
    {
        Ok(updated) => {
            let starred = updated.starred;
            if let Some(existing) = app.objects.iter_mut().find(|i| i.id == updated.id) {
                *existing = updated;
            }
            app.set_status(if starred { "starred" } else { "unstarred" });
        }
        Err(e) => app.set_status(format!("could not update the object: {e}")),
    }
}

/// Open the selected object in the user's browser.
fn open_selected(app: &mut App) {
    let Some(object) = app.focused_object() else {
        return;
    };
    if object.url().is_empty() {
        app.set_status("this object has no URL");
        return;
    }

    let browser = std::env::var("BROWSER").unwrap_or_else(|_| "xdg-open".to_string());

    // Detached, with its output silenced: a browser writing to stdout would
    // corrupt the alternate screen.
    match std::process::Command::new(&browser)
        .arg(object.url())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => app.set_status(format!("opened in {browser}")),
        Err(e) => app.set_status(format!("could not run {browser}: {e}")),
    }
}
