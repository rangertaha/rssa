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

    /// Serve the aggregator to AI agents over MCP, on stdin/stdout.
    ///
    /// Every tool is one call against the same API this CLI uses, so an agent
    /// can do what you can do at the terminal. Point a client at
    /// `rssa mcp`; see `docs/mcp.md`.
    Mcp {
        /// Offer only the tools that read. Nothing can be created, changed or
        /// deleted through the server.
        #[arg(long)]
        read_only: bool,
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

    /// Every subcommand the binary offers must appear in README.md.
    ///
    /// The sibling test below checks the other direction — that everything the
    /// README shows still parses — and having only that one is how eight verbs
    /// and a dozen flags came to be undocumented. A one-directional parity
    /// check reads exactly like a two-directional one, and CI is just as green.
    #[test]
    fn every_command_the_binary_offers_is_in_the_readme() {
        let readme = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .expect("the workspace root is two levels up")
                .join("README.md"),
        )
        .expect("README.md should be readable");

        fn paths(cmd: &clap::Command, prefix: &str, out: &mut Vec<String>) {
            for sub in cmd.get_subcommands() {
                let name = sub.get_name();
                if name == "help" {
                    continue;
                }
                let path = format!("{prefix} {name}");
                out.push(path.clone());
                paths(sub, &path, out);
            }
        }

        let mut all = Vec::new();
        paths(&Cli::command(), "rssa", &mut all);
        assert!(
            all.len() > 10,
            "the walk found only {} commands, so it is not walking the tree",
            all.len()
        );

        let missing: Vec<&String> = all.iter().filter(|p| !readme.contains(*p)).collect();
        assert!(
            missing.is_empty(),
            "these commands work and are not in README.md: {missing:#?}\n\n\
             A command nobody can find is a command that does not exist. Add it \
             to the `## Use` block."
        );
    }

    /// Every `rssa …` line in README.md must parse.
    ///
    /// Read out of the README rather than copied into a list here. A copied
    /// list drifts from the document it claims to check, and this one had: it
    /// held commands the README no longer showed and missed lines it did.
    #[test]
    fn every_readme_invocation_parses() {
        for argv in readme_invocations() {
            let args: Vec<&str> = argv.iter().map(String::as_str).collect();
            Cli::try_parse_from(&args)
                .unwrap_or_else(|e| panic!("README command {args:?} does not parse:\n{e}"));
        }
    }

    /// Every `rssa …` command line in the README, split into argv.
    ///
    /// `<id>` stands in for a real record id in prose, so it is replaced with
    /// one. Single quotes are honoured, because the README uses them for
    /// arguments with spaces, and a `#` starts a trailing comment.
    fn readme_invocations() -> Vec<Vec<String>> {
        let readme = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .expect("the workspace root is two levels up")
                .join("README.md"),
        )
        .expect("README.md should be readable");

        // Only inside a fenced block. A README is prose as well as commands,
        // and "rssa is free software: you can redistribute it…" is a sentence,
        // not an invocation — reading every line that begins with the binary's
        // name made the licence paragraph a parse failure.
        let mut out = Vec::new();
        let mut in_fence = false;
        for line in readme.lines() {
            if line.trim_start().starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if !in_fence {
                continue;
            }

            let line = line.trim();
            if !line.starts_with("rssa ") && line != "rssa" {
                continue;
            }
            // Drop a trailing comment, but not a `#` inside quotes.
            let mut argv: Vec<String> = Vec::new();
            let mut current = String::new();
            let mut quoted = false;
            let mut started = false;
            for c in line.chars() {
                match c {
                    '\'' => quoted = !quoted,
                    '#' if !quoted => break,
                    c if c.is_whitespace() && !quoted => {
                        if started {
                            argv.push(std::mem::take(&mut current));
                            started = false;
                        }
                    }
                    c => {
                        current.push(c);
                        started = true;
                    }
                }
            }
            if started {
                argv.push(current);
            }

            out.push(
                argv.into_iter()
                    .map(|a| a.replace("<id>", "item:abc"))
                    .collect(),
            );
        }

        assert!(
            out.len() > 20,
            "found only {} invocations in the README, so the reader is broken \
             and this test would pass against anything",
            out.len()
        );
        out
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
