//! The command line.
//!
//! The shape is `rssa <noun> <verb> [target] [flags]`, exactly as `README.md`
//! documents it. Every verb is one API call: the CLI holds no logic and never
//! opens the database, so it behaves identically against a local daemon and a
//! remote one.

pub mod feed;
pub mod format;
pub mod topic;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "rssa",
    version,
    about = "RSS aggregator — a modular, plugin-based news aggregation framework",
    long_about = None,
    after_help = "Run `rssa` with no arguments to open the TUI.",
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// API server to talk to.
    #[arg(long, global = true, env = "RSSA_SERVER", value_name = "URL")]
    pub server: Option<String>,

    /// Bearer token, when the server requires one.
    #[arg(
        long,
        global = true,
        env = "RSSA_TOKEN",
        value_name = "TOKEN",
        hide_env_values = true
    )]
    pub token: Option<String>,

    /// Print raw JSON instead of a table.
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the API server daemon.
    Server {
        /// Config file. Defaults to /etc/rssa/config.toml, then
        /// ~/.config/rssa/config.toml, creating one if neither exists.
        #[arg(short, long, value_name = "PATH")]
        config: Option<PathBuf>,

        /// Override the configured listen address.
        #[arg(short, long, value_name = "ADDR")]
        listen: Option<String>,

        /// Print the resolved configuration and exit.
        #[arg(long)]
        check: bool,
    },

    /// Manage feeds and the URIs beneath a domain.
    #[command(subcommand)]
    Feed(feed::FeedCommand),

    /// Manage topics.
    #[command(subcommand)]
    Topic(topic::TopicCommand),

    /// Full-text search across stored items.
    Search {
        /// The query.
        query: String,

        /// Restrict to these topics; space-separated, as in
        /// `--topic 'sports politics'`.
        #[arg(long, value_name = "NAMES")]
        topic: Option<String>,

        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Check that the server is up. Exits non-zero if it is not.
    ///
    /// Hits the unauthenticated health endpoint, so it needs no token — which
    /// is what makes it usable as a container healthcheck.
    Health,

    /// List the plugins this build has installed.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// List registered downloaders, stages and exporters.
    List,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// Every invocation in README.md must parse. These are the documented
    /// commands, verbatim.
    #[test]
    fn every_readme_invocation_parses() {
        let documented: &[&[&str]] = &[
            &["rssa", "server"],
            &["rssa", "feed", "list"],
            &[
                "rssa",
                "feed",
                "create",
                "http://example.com/feed",
                "-s",
                "@hourly",
                "-s",
                "@daily",
            ],
            &[
                "rssa",
                "feed",
                "update",
                "http://example.com/feed",
                "-s",
                "@hourly",
            ],
            &["rssa", "feed", "remove", "http://example.com/rsss"],
            &[
                "rssa",
                "feed",
                "scan",
                "http://example.com",
                "-s",
                "@hourly",
            ],
            &["rssa", "topic", "list"],
            &["rssa", "topic", "create", "sports"],
            &["rssa", "topic", "update", "sports"],
            &["rssa", "topic", "rename", "sports", "politics"],
            &["rssa", "topic", "remove", "sports"],
            &["rssa", "topic", "apply"],
            &["rssa", "topic", "apply", "sports", "politics"],
            &["rssa", "search", "btc news"],
            &["rssa", "search", "btc", "--topic", "sports politics"],
            &["rssa", "health"],
        ];

        for argv in documented {
            Cli::try_parse_from(*argv)
                .unwrap_or_else(|e| panic!("README command {argv:?} does not parse:\n{e}"));
        }
    }

    #[test]
    fn no_subcommand_means_the_tui() {
        let cli = Cli::try_parse_from(["rssa"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn the_schedule_flag_is_repeatable() {
        let cli = Cli::try_parse_from([
            "rssa",
            "feed",
            "create",
            "http://example.com/feed",
            "-s",
            "@hourly",
            "-s",
            "@daily",
            "-s",
            "@every 15m",
        ])
        .unwrap();

        match cli.command {
            Some(Command::Feed(feed::FeedCommand::Create { schedule, .. })) => {
                assert_eq!(schedule, vec!["@hourly", "@daily", "@every 15m"]);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn topic_filters_arrive_as_one_space_separated_string() {
        // `--topic 'sports politics'` is one argument naming two topics.
        let cli =
            Cli::try_parse_from(["rssa", "search", "btc", "--topic", "sports politics"]).unwrap();
        match cli.command {
            Some(Command::Search { topic, query, .. }) => {
                assert_eq!(query, "btc");
                assert_eq!(topic.as_deref(), Some("sports politics"));
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn global_flags_work_after_the_subcommand() {
        let cli = Cli::try_parse_from([
            "rssa",
            "feed",
            "list",
            "--json",
            "--server",
            "http://remote:8787",
        ])
        .unwrap();
        assert!(cli.json);
        assert_eq!(cli.server.as_deref(), Some("http://remote:8787"));
    }
}
