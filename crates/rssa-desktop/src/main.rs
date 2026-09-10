//! The rssa desktop app: the news service, running in the background.
//!
//! # What it is
//!
//! One process. The engine — scheduler, downloaders, pipeline, exporters — runs
//! on a tokio task inside the app, and the window is a client of the same HTTP
//! API the CLI and the MCP server use.
//!
//! # Why in-process rather than a bundled daemon
//!
//! Tauri's usual answer for "run a background program" is a sidecar: ship the
//! `rssa` binary alongside the app and spawn it. That means shipping two
//! binaries, agreeing a port between them, noticing when the child dies,
//! killing it when the app quits, and explaining to the operating system why
//! your news reader spawned a server.
//!
//! None of that is necessary here, because `rssa-server` is a library.
//! `Server::bind` returns a value; `serve` is a future. The app binds a
//! loopback port the kernel chooses, spawns the future, and cancels it on the
//! way out — one process to install, one to stop, and the same engine the
//! daemon runs.
//!
//! The window then talks to it through `rssa_client`, the same typed client
//! every other front end uses, rather than reaching into the store. That is
//! deliberate: a second way to read the data is a second thing to keep correct.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rssa_client::Client;
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, State, WindowEvent};
use tokio_util::sync::CancellationToken;

/// What the app holds while the engine is up.
struct Running {
    /// The address the engine bound, for the client and for the window to show.
    addr: String,
    client: Client,
    /// Cancelling this stops the engine we started.
    ///
    /// `None` when the app attached to a daemon that was already running: that
    /// engine belongs to whoever started it, and quitting the window must not
    /// stop the news service the machine was relying on.
    shutdown: Option<CancellationToken>,
}

/// How the engine is doing, as the window shows it.
#[derive(serde::Serialize)]
struct Status {
    address: String,
    feeds: usize,
    /// Feeds that are failing or backed off — the number worth a colour.
    unhealthy: usize,
    objects: u64,
    /// `None` while the engine is answering; `Some` when it is not.
    error: Option<String>,
    /// True when this engine was already running and the app joined it, rather
    /// than starting one. The window says which, because it changes what
    /// quitting does.
    attached: bool,
}

/// What the window can ask for.
///
/// The bodies live here rather than in the `#[tauri::command]` functions
/// because a command can only be called by a webview: nothing in a test can
/// build a `State`. Keeping the commands as one-line delegations means the
/// logic has a caller that is not a window, and the tests below drive exactly
/// what the buttons drive.
impl Running {
    /// Stop the engine, if it is ours to stop.
    fn stop(&self) {
        if let Some(shutdown) = &self.shutdown {
            shutdown.cancel();
        }
    }

    async fn status(&self) -> Status {
        tracing::debug!("window asked for status");
        let address = self.addr.clone();

        let feeds = match self.client.feeds().await {
            Ok(feeds) => feeds,
            // The engine is in the same process, so this is not "the server is
            // down" — it is a fault worth showing rather than an empty window.
            Err(e) => {
                return Status {
                    address,
                    feeds: 0,
                    unhealthy: 0,
                    objects: 0,
                    error: Some(e.to_string()),
                    attached: self.shutdown.is_none(),
                }
            }
        };

        let unhealthy = feeds.iter().filter(|f| f.status.is_unhealthy()).count();
        // The store's own total, not a sum over feeds: a story two feeds
        // carry is one object, and each feed's count says it found it.
        let objects = match self.client.stats().await {
            Ok(metrics) => metrics.objects_total,
            Err(_) => 0,
        };

        Status {
            address,
            feeds: feeds.len(),
            unhealthy,
            objects,
            error: None,
            attached: self.shutdown.is_none(),
        }
    }

    async fn feeds(&self) -> Result<serde_json::Value, String> {
        let feeds = self.client.feeds().await.map_err(|e| e.to_string())?;
        serde_json::to_value(feeds).map_err(|e| e.to_string())
    }

    async fn objects(&self) -> Result<serde_json::Value, String> {
        let objects = self
            .client
            .objects(&rssa_client::ObjectQuery {
                limit: 50,
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?;
        serde_json::to_value(objects).map_err(|e| e.to_string())
    }

    async fn add_feed(&self, url: &str) -> Result<(), String> {
        self.client
            .create_feed(&rssa_client::CreateFeed {
                url: url.trim().to_string(),
                fetch_now: true,
                ..Default::default()
            })
            .await
            .map(|_| ())
            // The API's message is written for a person — an unparseable URL, a
            // feed already tracked — so it is shown as it is.
            .map_err(|e| e.to_string())
    }

    async fn fetch_now(&self, url: &str) -> Result<(), String> {
        self.client
            .fetch_feed(url.trim())
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn remove_feed(&self, url: &str) -> Result<(), String> {
        self.client
            .remove_feed(url.trim())
            .await
            .map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn status(state: State<'_, Arc<Running>>) -> Result<Status, String> {
    Ok(state.status().await)
}

#[tauri::command]
async fn feeds(state: State<'_, Arc<Running>>) -> Result<serde_json::Value, String> {
    state.feeds().await
}

#[tauri::command]
async fn objects(state: State<'_, Arc<Running>>) -> Result<serde_json::Value, String> {
    state.objects().await
}

#[tauri::command]
async fn add_feed(url: String, state: State<'_, Arc<Running>>) -> Result<(), String> {
    state.add_feed(&url).await
}

#[tauri::command]
async fn fetch_now(url: String, state: State<'_, Arc<Running>>) -> Result<(), String> {
    state.fetch_now(&url).await
}

#[tauri::command]
async fn remove_feed(url: String, state: State<'_, Arc<Running>>) -> Result<(), String> {
    state.remove_feed(&url).await
}

fn main() {
    // To stderr, where a desktop app's output belongs: stdout is not a terminal
    // and on Windows there is not one at all.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("RSSA_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    tauri::Builder::default()
        .setup(|app| {
            // Not `?`. Tauri turns an error out of the setup hook into a panic
            // — "Failed to setup app: …" plus a backtrace, no window, exit 101
            // — and the most likely cause here is mundane: another process
            // holds the store lock. Say what happened and what to do about it,
            // then leave quietly.
            let running = match tauri::async_runtime::block_on(start_engine()) {
                Ok(running) => running,
                Err(e) => {
                    eprintln!("rssa could not start: {e:#}");
                    eprintln!(
                        "\nThe data directory takes a single writer. If `rssa server` is \n\
                         running, rssa will normally join it — check that it is answering \n\
                         on the `listen` address in your config. A stale lock left by a \n\
                         process that died can be cleared by removing the `LOCK` file in \n\
                         the data directory."
                    );
                    std::process::exit(1);
                }
            };
            app.manage(Arc::new(running));
            build_tray(app.handle())?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window HIDES it. The whole point of this app is that
            // the service keeps running: a feed on `@hourly` that only polls
            // while you are looking at it is not a news service. Quit from the
            // tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            status,
            feeds,
            objects,
            add_feed,
            fetch_now,
            remove_feed
        ])
        .build(tauri::generate_context!())
        .expect("building the application")
        .run(|app, event| {
            // Stop the engine before the process goes, so the lanes drain and
            // no run row is left saying `running` for ever.
            if let tauri::RunEvent::ExitRequested { .. } = event {
                if let Some(running) = app.try_state::<Arc<Running>>() {
                    running.stop();
                }
            }
        });
}

/// Bind and start the engine on a loopback port the kernel chooses.
///
/// The same config and data directory the daemon would use, so running the app
/// and running `rssa server` are the same installation — the feeds you add here
/// are the feeds `rssa feed list` shows.
async fn start_engine() -> anyhow::Result<Running> {
    let (config, paths) = rssa_core::config::Config::load(None)?;
    attach_or_start(config, &paths.data_dir).await
}

/// Join a running daemon if there is one, otherwise start an engine.
///
/// The order is the whole point, and it is why this is a function rather than
/// two lines inside `start_engine`: `start_engine` reads the user's home, so
/// nothing could test the decision it was making.
async fn attach_or_start(
    config: rssa_core::config::Config,
    data_dir: &std::path::Path,
) -> anyhow::Result<Running> {
    // Ask before binding. The store admits a single writer — surrealkv takes an
    // exclusive lock on the data directory — so if `rssa server` is already
    // running for this installation, starting a second engine cannot work: it
    // fails inside the setup hook with "LOCK is already locked by another
    // process", which Tauri turns into a panic and no window at all.
    //
    // Sharing the daemon is the better answer anyway, and costs nothing here,
    // because the window was never talking to the engine directly — it is an
    // HTTP client either way. So the app joins the running daemon and leaves it
    // running on the way out.
    if let Some(running) = attach(&config).await {
        return Ok(running);
    }

    start(config, data_dir).await
}

/// Join a daemon already serving this installation, if one is.
///
/// `/healthz` needs no token, so this answers even if the configured token is
/// stale — but the client is built with the token regardless, since every other
/// route needs it. A daemon that answers `/healthz` and rejects the rest is a
/// misconfiguration the window will show as an error, which is the truth.
async fn attach(config: &rssa_core::config::Config) -> Option<Running> {
    let listen = config.server.listen.trim();

    // `0.0.0.0:8787` is a listen address, not a destination. Connecting to it
    // happens to work on Linux and does not elsewhere, so ask for loopback.
    let addr = match listen.rsplit_once(':') {
        Some((host, port)) if host.is_empty() || host == "0.0.0.0" || host == "[::]" => {
            format!("127.0.0.1:{port}")
        }
        _ => listen.to_string(),
    };

    let client = Client::new(&format!("http://{addr}"), config.server.token.clone()).ok()?;
    if !client.healthy().await {
        return None;
    }

    tracing::info!(%addr, "joined the daemon already running");
    Some(Running {
        addr,
        client,
        shutdown: None,
    })
}

/// The half of startup that does not read the user's home.
///
/// Split out so the tests can drive the real engine against a temporary
/// directory. Everything the window can do goes through the client this
/// returns, so a test that holds a `Running` is exercising the same path the
/// `#[tauri::command]`s take — which is the only way to cover them without a
/// webview to click in.
async fn start(
    mut config: rssa_core::config::Config,
    data_dir: &std::path::Path,
) -> anyhow::Result<Running> {
    // Port 0: the kernel picks. Nothing else needs to know it, and hard-coding
    // 8787 would collide with a daemon the user is already running.
    config.server.listen = "127.0.0.1:0".into();

    let server = rssa_server::Server::bind(config, data_dir).await?;
    let addr = server.local_addr()?.to_string();
    let token = server.engine.config.server.token.clone();

    let shutdown = CancellationToken::new();
    let stopping = shutdown.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = server
            .serve(async move { stopping.cancelled().await })
            .await
        {
            tracing::error!("the engine stopped: {e}");
        }
    });

    let client = Client::new(&format!("http://{addr}"), token)?;
    tracing::info!(%addr, "engine started");

    Ok(Running {
        addr,
        client,
        shutdown: Some(shutdown),
    })
}

/// A tray icon, because "in the background" has to mean something.
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Show rssa", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    TrayIconBuilder::new()
        .icon(app.default_window_icon().cloned().expect("a bundled icon"))
        .menu(&menu)
        .tooltip("rssa — fetching in the background")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;

    Ok(())
}
