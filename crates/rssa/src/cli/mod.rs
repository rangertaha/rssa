//! The command line.
//!
//! The shape is `rssa <noun> <verb> [target] [flags]`, exactly as `README.md`
//! documents it. Every verb is one API call: the CLI holds no logic and never
//! opens the database, so it behaves identically against a local daemon and a
//! remote one.

pub mod domain;
pub mod feed;
pub mod format;
pub mod item;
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

    /// Manage the sites feeds are grouped under.
    #[command(subcommand)]
    Domain(domain::DomainCommand),

    /// Read stored items and change their read and starred flags.
    #[command(subcommand)]
    Item(item::ItemCommand),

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
    /// commands, verbatim — except that a `<id>` placeholder is filled in with
    /// a sample id, since there is no real one to write in prose.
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
            &["rssa", "domain", "list"],
            &["rssa", "domain", "scan", "example.com", "-s", "@hourly"],
            &["rssa", "domain", "remove", "example.com"],
            &["rssa", "item", "list"],
            &["rssa", "item", "list", "--feed", "http://example.com/feed"],
            &["rssa", "item", "list", "--topic", "sports", "--unread"],
            &["rssa", "item", "list", "--starred", "--limit", "10"],
            &["rssa", "item", "show", "item:abc"],
            &["rssa", "item", "read", "item:abc"],
            &["rssa", "item", "unread", "item:abc"],
            &["rssa", "item", "star", "item:abc"],
            &["rssa", "item", "unstar", "item:abc"],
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
    fn item_filters_are_independent_flags() {
        // Each filter narrows the same query, so they have to compose rather
        // than override one another.
        let cli = Cli::try_parse_from([
            "rssa",
            "item",
            "list",
            "--feed",
            "http://example.com/feed",
            "--topic",
            "sports",
            "--unread",
            "--starred",
            "--limit",
            "5",
        ])
        .unwrap();

        match cli.command {
            Some(Command::Item(item::ItemCommand::List {
                feed,
                topic,
                unread,
                starred,
                limit,
            })) => {
                assert_eq!(feed.as_deref(), Some("http://example.com/feed"));
                assert_eq!(topic.as_deref(), Some("sports"));
                assert!(unread && starred);
                assert_eq!(limit, 5);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn listing_items_defaults_to_the_apis_own_page_size() {
        // 50 is what `GET /api/v1/items` uses when given no limit; disagreeing
        // would make the CLI and a raw curl show different amounts.
        let cli = Cli::try_parse_from(["rssa", "item", "list"]).unwrap();
        match cli.command {
            Some(Command::Item(item::ItemCommand::List {
                limit,
                unread,
                starred,
                ..
            })) => {
                assert_eq!(limit, 50);
                assert!(!unread && !starred);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn destructive_domain_removal_takes_a_yes_flag() {
        // Without `-y` the verb must stop and ask, so the flag has to exist and
        // default to false.
        let asking = Cli::try_parse_from(["rssa", "domain", "remove", "example.com"]).unwrap();
        match asking.command {
            Some(Command::Domain(domain::DomainCommand::Remove { yes, host })) => {
                assert!(!yes);
                assert_eq!(host, "example.com");
            }
            other => panic!("unexpected parse: {other:?}"),
        }

        let forced =
            Cli::try_parse_from(["rssa", "domain", "remove", "example.com", "-y"]).unwrap();
        assert!(matches!(
            forced.command,
            Some(Command::Domain(domain::DomainCommand::Remove {
                yes: true,
                ..
            }))
        ));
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
