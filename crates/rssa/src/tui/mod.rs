//! The TUI — `rssa` with no arguments.
//!
//! Shaped after htop deliberately: coloured meters across the top, a dense
//! sortable table below, an F-key footer. htop's idiom fits because the
//! questions are the same ones — what is running right now, what is stuck, and
//! what do I do about it.
//!
//! It is a pure API client. Everything on screen arrives over HTTP, and the
//! meters move because the engine pushes events down the SSE stream, not
//! because the TUI polls.

mod app;
mod draw;
mod input;

use anyhow::{Context, Result};
use app::{App, LogLevel};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture, EventStream};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use rssa_client::Client;
use std::time::Duration;

/// Redraw rate. Fast enough for the meters to feel live, slow enough not to
/// spin a core doing it.
const FRAME: Duration = Duration::from_millis(100);

pub async fn run(client: Client) -> Result<()> {
    // Fail before taking over the screen: an error dialog inside the alternate
    // screen that is then torn down is invisible.
    if !client.healthy().await {
        anyhow::bail!(
            "cannot reach the rssa server at {}\n\n\
             Start it with `rssa server`, or point at another one with --server.",
            client.server()
        );
    }

    let mut terminal = setup().context("preparing the terminal")?;
    let result = event_loop(&mut terminal, client).await;
    restore(&mut terminal).context("restoring the terminal")?;
    result
}

type Terminal = ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>;

fn setup() -> Result<Terminal> {
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    Ok(ratatui::Terminal::new(backend)?)
}

fn restore(terminal: &mut Terminal) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}

/// One `select!` over three sources: keyboard, the engine's event stream, and a
/// redraw timer. No polling anywhere.
async fn event_loop(terminal: &mut Terminal, client: Client) -> Result<()> {
    let mut app = App::new(client.clone());
    app.refresh().await;

    let mut keys = EventStream::new();
    let mut ticker = tokio::time::interval(FRAME);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // The live stream. If it cannot be opened the TUI still works, just without
    // live updates, so this is a warning rather than a failure.
    let mut events = match client.events().await {
        Ok(stream) => Some(stream),
        Err(e) => {
            app.set_status(format!("live updates unavailable: {e}"));
            None
        }
    };

    loop {
        tokio::select! {
            biased;

            Some(Ok(key)) = keys.next() => {
                if input::handle(&mut app, key).await? {
                    return Ok(());
                }
            }

            // `None` here is the stream ENDING, not the absence of an event —
            // the daemon restarted, the connection dropped, a proxy closed it.
            // It used to be indistinguishable from "no event yet", because the
            // `Some(event) = …` pattern simply disabled this arm: live updates
            // stopped for the rest of the session, silently, with the header
            // still showing a connected dot because that is driven by the REST
            // calls in `refresh()`. What was left was the 30-second resync,
            // which is the fallback, not the feature.
            next = async {
                match events.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match next {
                    Some(event) => app.apply(event).await,
                    None => {
                        events = None;
                        app.log(
                            LogLevel::Warn,
                            "the event stream closed; reconnecting".into(),
                        );
                        // Reload now: whatever happened while it was down was
                        // missed, exactly as after a `Lagged`.
                        app.refresh().await;
                    }
                }
            }

            _ = ticker.tick() => {
                // Reopen a stream that has gone. On the frame timer rather than
                // in a tight loop, so a daemon that is down is retried a few
                // times a second at most and the TUI stays usable meanwhile.
                if events.is_none() {
                    if let Ok(stream) = client.events().await {
                        events = Some(stream);
                        app.log(LogLevel::Info, "live updates resumed".into());
                        app.refresh().await;
                    }
                }

                terminal.draw(|frame| draw::render(frame, &mut app))?;
                app.tick().await;
            }
        }
    }
}
