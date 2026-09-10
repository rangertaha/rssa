//! `rssa` — the one binary.
//!
//! With no arguments it opens the TUI. `rssa server` runs the daemon. Every
//! other verb is a CLI call against the API.

mod cli;
mod mcp;
mod tui;

use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command, PluginCommand};
use rssa_client::Client;
use rssa_core::config::{Config, LogFormat, LogRotation, Paths};

fn main() -> Result<()> {
    restore_sigpipe();

    let cli = Cli::parse();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;

    runtime.block_on(run(cli))
}

async fn run(cli: Cli) -> Result<()> {
    // The daemon is the one command that does not use the API client - it *is*
    // the server - so it is split off before one is built.
    if let Some(Command::Server {
        config,
        listen,
        check,
    }) = cli.command
    {
        return serve(config, listen, check).await;
    }

    let client = build_client(cli.server.as_deref(), cli.token.clone())?;

    match cli.command {
        // No subcommand: the TUI.
        None => tui::run(client).await,
        // MCP owns stdout — it is the transport — so it is dispatched before
        // anything that might print to it.
        Some(Command::Mcp { read_only }) => mcp::run(client, read_only).await,
        Some(command) => dispatch(&client, command, cli.json).await,
    }
}

/// Die quietly when a pipe closes, the way every other Unix tool does.
///
/// Rust ignores `SIGPIPE` so that a closed pipe surfaces as an error, and
/// `println!` PANICS on that error. So `rssa plugin list | head` ended in
/// "failed printing to stdout: Broken pipe" and a backtrace, on a command that
/// had done nothing wrong — and `| head`, `| less` and `| grep -q` are how
/// anyone reads a listing.
///
/// Restoring the default handler makes the process exit on the signal instead,
/// which is what the shell and the reader on the other end both expect.
fn restore_sigpipe() {
    #[cfg(unix)]
    // SAFETY: called once, before any thread is spawned, with a valid signal
    // number and the default disposition.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(all(test, unix))]
mod sigpipe_tests {
    /// The default disposition really is restored.
    ///
    /// Tested here rather than through a pipe: a pipeline only panics once a
    /// write actually meets the closed pipe, and a short listing fits inside
    /// the 64 KiB pipe buffer before the reader exits — so the end-to-end test
    /// that pipes into `head` cannot fail on demand, and says so. This can:
    /// `signal` returns the PREVIOUS disposition, so asking twice reveals what
    /// the first call left behind.
    #[test]
    fn sigpipe_is_left_at_its_default() {
        super::restore_sigpipe();

        // SAFETY: a valid signal number and disposition; the value read back is
        // restored immediately.
        let previous = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
        assert_eq!(
            previous,
            libc::SIG_DFL,
            "`restore_sigpipe` must leave SIGPIPE at its default, or a closed \
             pipe surfaces as a write error and `println!` panics on it"
        );
    }
}

fn build_client(server: Option<&str>, token: Option<String>) -> Result<Client> {
    let server = Client::resolve_server(server);
    let token = token.or_else(|| std::env::var("RSSA_TOKEN").ok());
    Client::new(&server, token).context("building the API client")
}

async fn dispatch(client: &Client, command: Command, json: bool) -> Result<()> {
    match command {
        Command::Feed(command) => cli::feed::run(client, command, json).await,

        Command::Domain(command) => cli::domain::run(client, command, json).await,

        Command::Object(command) => cli::object::run(client, command, json).await,

        Command::Topic(command) => cli::topic::run(client, command, json).await,

        Command::Event(command) => cli::event::run(client, command, json).await,

        Command::Mapping(command) => cli::mapping::run(client, command, json).await,

        Command::Classifier(command) => cli::classifier::run(client, command, json).await,

        Command::Run(args) => cli::job::run_job(client, args, json).await,

        Command::Job(command) => cli::job::run(client, command, json).await,

        Command::Export {
            out,
            objects,
            links,
        } => {
            let jsonl = client.export(objects, links).await?;
            match out {
                Some(path) => {
                    std::fs::write(&path, &jsonl)
                        .with_context(|| format!("writing {}", path.display()))?;
                    // To stderr, so `rssa export | gzip` is not corrupted by a
                    // progress line landing in the middle of the data.
                    eprintln!(
                        "wrote {} record(s) to {}",
                        jsonl.lines().count(),
                        path.display()
                    );
                }
                None => print!("{jsonl}"),
            }
            Ok(())
        }

        Command::Seed(args) => cli::seed::run(args).await,

        Command::Import { file } => {
            let jsonl = if file == "-" {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .context("reading standard input")?;
                buf
            } else {
                std::fs::read_to_string(&file).with_context(|| format!("reading {file}"))?
            };

            let report = client.import(&jsonl).await?;
            if json {
                cli::format::print_json(&report)?;
            } else {
                println!("created {}, updated {}", report.created(), report.updated());
                // Named individually, because "created 2000" hides which half
                // of a two-thousand-site list actually arrived. The list comes
                // from the report rather than being written out here — spelling
                // the fields out at the call site is how objects and links came
                // to be counted in the total and missing from the breakdown.
                for (label, n) in report.created_counts() {
                    if n > 0 {
                        println!("  {n} {label}");
                    }
                }
                if !report.skipped.is_empty() {
                    eprintln!("\n{} record(s) skipped:", report.skipped.len());
                    for why in &report.skipped {
                        eprintln!("  {why}");
                    }
                }
            }
            Ok(())
        }

        Command::Search {
            query,
            topic,
            limit,
        } => {
            let hits = client.search(&query, topic.as_deref(), limit).await?;
            if json {
                // The whole hit, not a projection: dropping `score` put the
                // BM25 ranking the table displays out of reach of a script.
                cli::format::print_json(&hits)?;
            } else {
                cli::format::print_search(&hits);
            }
            Ok(())
        }

        Command::Health => {
            if client.healthy().await {
                println!("ok  {}", client.server());
                Ok(())
            } else {
                // Non-zero exit is the point: this is meant for healthchecks
                // and shell conditionals, not just for reading.
                anyhow::bail!("cannot reach the rssa server at {}", client.server())
            }
        }

        Command::Plugin {
            command: PluginCommand::List,
        } => {
            let plugins = client.plugins().await?;
            if json {
                // The whole record. Printing just the names meant
                // `rssa plugin list --json | jq '.[] | select(.enabled)'`
                // failed, while the human table showed all four columns.
                cli::format::print_json(&plugins)?;
            } else {
                cli::format::print_plugins(&plugins);
            }
            Ok(())
        }

        Command::Server { .. } => unreachable!("handled before the client is built"),

        Command::Mcp { .. } => unreachable!("handled before anything can print to stdout"),
    }
}

/// Run the daemon.
async fn serve(
    config_path: Option<std::path::PathBuf>,
    listen: Option<String>,
    check: bool,
) -> Result<()> {
    let (mut config, paths) =
        Config::load(config_path.as_deref()).context("loading the configuration")?;

    if let Some(listen) = listen {
        config.server.listen = listen;
        // A --listen override can turn a loopback config into a public one.
        config.validate().context("validating the configuration")?;
    }

    // Held for the life of the process: dropping it stops the file being
    // flushed, and the last thing written is usually the reason for exiting.
    let _log_guard = init_logging(&config, &paths);

    tracing::info!(
        config = %paths.config_file.display(),
        data = %paths.data_dir.display(),
        scope = if paths.user_scoped { "user" } else { "system" },
        "rssa {}",
        env!("CARGO_PKG_VERSION")
    );

    if check {
        // Everything `Engine::start` would refuse, refused here too — the
        // same function, not a re-implementation of part of it.
        //
        // An earlier version of this block called one of the three checks and
        // claimed to run them all, which is how a config with a mistyped stage
        // name or a webhook exporter missing its `url` passed `--check` with
        // exit 0 and then stopped the daemon at boot. Under systemd with
        // `Restart=on-failure` that is a crash loop the pre-flight check said
        // would not happen. A check that does not check what starting checks is
        // worse than no check.
        //
        // The registry is built over an in-memory store: nothing here touches
        // the real database or binds a port, so `--check` cannot fail for a
        // reason that has nothing to do with the configuration.
        let scratch = rssa_store::Store::memory()
            .await
            .context("preparing to validate the plugin configuration")?;
        let registry = rssa_plugins::builder(scratch)
            .build()
            .context("building the plugin registry")?;
        rssa_server::engine::preflight(&config, &registry)
            .context("this configuration would not start")?;

        println!("config: {}", paths.config_file.display());
        println!("data:   {}", paths.data_dir.display());
        println!();
        println!(
            "{}",
            toml::to_string_pretty(&config).context("rendering the configuration")?
        );
        return Ok(());
    }

    let server = rssa_server::Server::bind(config, &paths.data_dir)
        .await
        .context("starting the server")?;

    println!("rssa listening on http://{}", server.local_addr()?);

    server
        .serve(rssa_server::shutdown_signal())
        .await
        .context("serving")?;

    Ok(())
}

/// Start logging, and return the guard that keeps the file writer alive.
///
/// # Where logs go
///
/// **Always stderr**, when logging is on at all. That is where a service
/// manager collects from — systemd hands it to the journal, Docker to
/// `docker logs`, a terminal to your screen — and a daemon that logged only to
/// a file of its own choosing would be invisible to every one of them.
///
/// **A file as well**, when `log.file` is set. That is what a machine running
/// rssa without either wants. `"default"` resolves to the standard location for
/// how rssa is installed: `/var/log/rssa` system-wide, or the XDG state
/// directory (`~/.local/state/rssa`) for a user install.
///
/// # The guard
///
/// The file writer is non-blocking, so a slow disk cannot stall a lane. That
/// costs a background thread and a buffer, and **the buffer is only flushed
/// while the returned guard is alive** — dropping it at the end of this
/// function would lose whatever had not been written yet, including, most of
/// the time, the message explaining why the process is exiting.
fn init_logging(
    config: &Config,
    paths: &Paths,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{fmt, EnvFilter, Layer};

    if !config.log.enabled {
        // Off means off. `level = "off"` is a filter and still installs a
        // subscriber; this is the switch.
        return None;
    }

    // The environment wins over the file, so a one-off `RSSA_LOG=debug` needs
    // no edit and no restart of anything but the process.
    let filter = || {
        EnvFilter::try_from_env("RSSA_LOG")
            .or_else(|_| EnvFilter::try_new(&config.log.level))
            .unwrap_or_else(|_| EnvFilter::new("info"))
    };

    let json = config.log.format == LogFormat::Json;
    let stderr = if json {
        fmt::layer()
            .json()
            .with_writer(std::io::stderr)
            .with_filter(filter())
            .boxed()
    } else {
        fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(filter())
            .boxed()
    };

    let Some(configured) = config.log.file.as_ref() else {
        tracing_subscriber::registry().with(stderr).init();
        return None;
    };

    let (dir, name) = log_destination(configured, paths);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        // Not fatal. A daemon that refuses to start because it could not open a
        // log file is worse than one that runs and says so on stderr, which is
        // still being written.
        tracing_subscriber::registry().with(stderr).init();
        tracing::error!(dir = %dir.display(), "logging to stderr only: {e}");
        return None;
    }

    let appender = match config.log.rotation {
        LogRotation::Never => tracing_appender::rolling::never(&dir, &name),
        LogRotation::Hourly => tracing_appender::rolling::hourly(&dir, &name),
        LogRotation::Daily => tracing_appender::rolling::daily(&dir, &name),
    };
    let (writer, guard) = tracing_appender::non_blocking(appender);

    // No ANSI in a file: escape codes in a log someone greps months later are
    // noise, and `less` renders them as gibberish.
    let file = if json {
        fmt::layer()
            .json()
            .with_writer(writer)
            .with_filter(filter())
            .boxed()
    } else {
        fmt::layer()
            .with_ansi(false)
            .with_writer(writer)
            .with_filter(filter())
            .boxed()
    };

    tracing_subscriber::registry()
        .with(stderr)
        .with(file)
        .init();
    tracing::info!(file = %dir.join(&name).display(), "also logging to file");
    Some(guard)
}

/// Split `log.file` into the directory and file name the appender wants.
///
/// `"default"` is the spelling for "wherever this installation keeps logs",
/// so a config file can ask for file logging without hard-coding a path that
/// is wrong on the other kind of install.
fn log_destination(configured: &std::path::Path, paths: &Paths) -> (std::path::PathBuf, String) {
    if configured == std::path::Path::new("default") {
        return (paths.log_dir.clone(), "rssa.log".to_string());
    }
    let dir = configured.parent().filter(|p| !p.as_os_str().is_empty());
    let name = configured
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rssa.log".to_string());
    match dir {
        Some(dir) => (dir.to_path_buf(), name),
        None => (paths.log_dir.clone(), name),
    }
}
