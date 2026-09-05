//! `rssa` — the one binary.
//!
//! With no arguments it opens the TUI. `rssa server` runs the daemon. Every
//! other verb is a CLI call against the API.

mod cli;
mod tui;

use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command, PluginCommand};
use rssa_client::Client;
use rssa_core::config::{Config, LogFormat};

fn main() -> Result<()> {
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
        Some(command) => dispatch(&client, command, cli.json).await,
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

        Command::Item(command) => cli::item::run(client, command, json).await,

        Command::Topic(command) => cli::topic::run(client, command, json).await,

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

    init_logging(&config);

    tracing::info!(
        config = %paths.config_file.display(),
        data = %paths.data_dir.display(),
        scope = if paths.user_scoped { "user" } else { "system" },
        "rssa {}",
        env!("CARGO_PKG_VERSION")
    );

    if check {
        // Everything `Engine::start` would refuse, refused here too.
        //
        // `Config::validate` has already run, but it cannot see the pipeline's
        // stage ORDER — a chain missing `fingerprint` parses perfectly and then
        // stores nothing for the life of the database. That check lived only
        // behind `Server::bind`, so `--check` printed a tidy config and exited
        // 0 for a configuration the daemon then refused to start on: under
        // systemd with `Restart=on-failure`, a crash loop the pre-flight check
        // said would not happen. A check that does not check what starting
        // checks is worse than no check.
        rssa_server::engine::validate_stage_order(&config.pipeline.stages)
            .context("the pipeline configuration is not usable")?;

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

fn init_logging(config: &Config) {
    use tracing_subscriber::{fmt, EnvFilter};

    let filter = EnvFilter::try_from_env("RSSA_LOG")
        .or_else(|_| EnvFilter::try_new(&config.log.level))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let builder = fmt().with_env_filter(filter);
    match config.log.format {
        LogFormat::Json => builder.json().init(),
        LogFormat::Text => builder.init(),
    }
}
