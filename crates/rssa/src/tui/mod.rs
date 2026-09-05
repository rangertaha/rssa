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
/// How often a lost event stream is retried.
///
/// Not every frame: a daemon that is down, or a token the server rejects,
/// would otherwise cost ten requests a second for as long as the TUI is open —
/// and each failed reconnect that is followed by an immediate stream end
/// triggers a full six-call `refresh()` as well.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(3);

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

    // A reconnect in flight, on its own task.
    //
    // Never inline in a `select!` arm. `events()` opens a connection, and an
    // arm's body must return before the loop can poll again — so calling it
    // from the arm that draws and reads keys froze the terminal for the whole
    // connect attempt. Against a host that drops SYNs that is the kernel's
    // entire retry budget, around two minutes, during which the TUI paints
    // nothing and `q` does not work, because in raw mode `q` is a key event
    // this loop has to read rather than a signal.
    let mut reconnecting: Option<
        tokio::task::JoinHandle<rssa_client::Result<rssa_client::EventStream>>,
    > = None;
    let mut next_attempt = tokio::time::Instant::now();
    let mut last_failure: Option<String> = None;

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

            // A reconnect finishing. Only armed while one is in flight.
            Some(joined) = async {
                match reconnecting.as_mut() {
                    Some(handle) => Some(handle.await),
                    None => std::future::pending().await,
                }
            } => {
                reconnecting = None;
                match joined {
                    Ok(Ok(stream)) => {
                        events = Some(stream);
                        last_failure = None;
                        app.log(LogLevel::Info, "live updates resumed".into());
                        app.refresh().await;
                    }
                    Ok(Err(e)) => {
                        // Said once per distinct reason, not once per attempt:
                        // a wrong token would otherwise fill the log with the
                        // same line several times a second.
                        let reason = e.to_string();
                        if last_failure.as_deref() != Some(reason.as_str()) {
                            app.log(
                                LogLevel::Warn,
                                format!("live updates unavailable: {reason}"),
                            );
                            last_failure = Some(reason);
                        }
                    }
                    Err(_) => {} // the task was cancelled; nothing to say
                }
                next_attempt = tokio::time::Instant::now() + RECONNECT_INTERVAL;
            }

            _ = ticker.tick() => {
                // Start a reconnect if one is due. Spawned, so the draw below
                // happens on this frame whatever the network is doing, and
                // spaced by `RECONNECT_INTERVAL` so a daemon that is down or a
                // token that is wrong costs one request every few seconds
                // rather than one per frame.
                if events.is_none()
                    && reconnecting.is_none()
                    && tokio::time::Instant::now() >= next_attempt
                {
                    let client = client.clone();
                    reconnecting = Some(tokio::spawn(async move { client.events().await }));
                }

                terminal.draw(|frame| draw::render(frame, &mut app))?;
                app.tick().await;
            }
        }
    }
}
