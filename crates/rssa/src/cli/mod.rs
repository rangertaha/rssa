//! The command line.
//!
//! The shape is `rssa <noun> <verb> [target] [flags]`, exactly as `README.md`
//! documents it. Every verb is one API call: the CLI holds no logic and never
//! opens the database, so it behaves identically against a local daemon and a
//! remote one.

pub mod classifier;
pub mod domain;
pub mod event;
pub mod feed;
pub mod format;
pub mod job;
pub mod mapping;
pub mod object;
pub mod seed;
pub mod topic;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "rssa",
    version,
    about = "A global news service — crawls news sites and builds a typed entity graph",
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

    /// Read stored objects and change their read and starred flags.
    #[command(subcommand)]
    Object(object::ObjectCommand),

    /// Manage topics.
    #[command(subcommand)]
    Topic(topic::TopicCommand),

    /// What crawls collected, as the feeds said it.
    #[command(subcommand)]
    Event(event::EventCommand),

    /// Review what the classifier made of the values items carry.
    ///
    /// Every short value an item carries — a byline, a publisher, a place —
    /// is matched against stored objects. Until reviews have trained it, the
    /// classifier proposes and a reviewer decides; each review is a lesson.
    #[command(subcommand)]
    Mapping(mapping::MappingCommand),

    /// The models behind `rssa mapping`: show, train, reindex.
    #[command(subcommand)]
    Classifier(classifier::ClassifierCommand),

    /// Run a maintenance job now.
    ///
    /// Jobs are the work that is not fetching: folding observations into
    /// objects, re-timing the schedule, crawling deeply, sweeping orphans.
    /// They run IN THE DAEMON — the store is embedded and single-writer, so a
    /// job run from here could not open the database at all — which is why this
    /// returns as soon as the work has started unless `--wait` says otherwise.
    ///
    /// `rssa job list` names them and their arguments.
    Run(job::RunArgs),

    /// Ask about jobs: what there is, and what has been run.
    #[command(subcommand)]
    Job(job::JobCommand),

    /// Write what rssa crawls to a portable file.
    ///
    /// Entity types, sites, URIs and their extraction rules, as JSON Lines in
    /// dependency order. Meant to be read, diffed, kept in version control and
    /// imported elsewhere — importing is an upsert keyed on natural identity
    /// (host, URL, object key, topic name), so a curated list merges into an
    /// installation that already has data.
    ///
    /// `--objects` and `--links` add the extracted graph. Even then this is not
    /// a database backup: it carries no fetch history and no read or starred
    /// flags.
    Export {
        /// Write here instead of standard output.
        #[arg(long, short, value_name = "FILE")]
        out: Option<std::path::PathBuf>,

        /// Include extracted objects. Off by default — the definition is the
        /// small, shareable thing, and objects can be millions of rows.
        #[arg(long)]
        objects: bool,

        /// Include the edges between objects. Implies --objects.
        #[arg(long)]
        links: bool,
    },

    /// Build a portable export from a published feed directory.
    ///
    /// The shipped list of news sites is DATA, ingested from a real directory
    /// rather than written from memory: a generated URL that 404s is worse than
    /// an empty database, because it looks tracked and fails on every poll for
    /// ever. The output is an ordinary export, so `rssa import` applies it
    /// through the one code path there is.
    ///
    /// Reads a country-keyed JSON directory, an OPML file, or a bare list of
    /// URLs, chosen by extension.
    Seed(seed::SeedArgs),

    /// Apply a portable export.
    ///
    /// Upserts by natural key, so running it twice changes nothing the second
    /// time and a shared list merges into what is already here.
    Import {
        /// The file to read, or `-` for standard input.
        file: String,
    },

    /// Full-text search across stored objects.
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

    /// Serve the news service to AI agents over MCP, on stdin/stdout.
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
