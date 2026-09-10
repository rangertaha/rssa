//! Configuration: the TOML schema, where it is found, and how it is created.
//!
//! Resolution order, first hit wins:
//!
//! 1. `$RSSA_CONFIG` — used verbatim; an error if it does not exist.
//! 2. `/etc/rssa/config.toml`
//! 3. `~/.config/rssa/config.toml`
//! 4. Nothing found: create one. `/etc/rssa/` is tried first and the XDG path
//!    is the fallback when `/etc` is not writable, which is the ordinary case
//!    for a developer running `cargo run`.
//!
//! Values then layer: built-in defaults, then the file, then `RSSA_*`
//! environment variables, then command-line flags. So
//! `RSSA_SCHEDULER__MAX_CONCURRENT=32` works without touching the file.
//!
//! Feeds are **not** configured here — they live in the database, managed
//! through `rssa feed`. This file configures the daemon.

use crate::bus::Capacities;
use crate::error::{Error, Result};
use figment::providers::{Env, Format, Serialized, Toml};
use figment::Figment;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Environment variables that belong to the *tool*, not to the config file.
///
/// `Env::prefixed("RSSA_")` would otherwise read `RSSA_CONFIG` as a config key
/// named `config`, and `deny_unknown_fields` would turn setting the documented
/// config-path variable into a startup failure.
pub const RESERVED_ENV: &[&str] = &["CONFIG", "SERVER", "TOKEN", "LOG"];

/// The system-wide configuration directory.
pub const SYSTEM_CONFIG_DIR: &str = "/etc/rssa";
/// The system-wide data directory, holding the embedded database.
pub const SYSTEM_DATA_DIR: &str = "/var/lib/rssa";

/// Where a system-wide install writes logs.
pub const SYSTEM_LOG_DIR: &str = "/var/log/rssa";
pub const CONFIG_FILE: &str = "config.toml";

/// The whole of `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub scheduler: SchedulerConfig,
    pub http: HttpConfig,
    pub engine: Capacities,
    /// How an item is identified before it becomes an object. See
    /// [`ItemsConfig`].
    pub items: ItemsConfig,
    pub pipeline: PipelineConfig,
    pub retention: RetentionConfig,
    /// Per-downloader options, keyed by plugin name: `[downloaders.feed]`.
    pub downloaders: BTreeMap<String, PluginSection>,
    /// Per-exporter options, keyed by plugin name: `[exporters.nats]`.
    pub exporters: BTreeMap<String, PluginSection>,
    pub log: LogConfig,
    /// Push delivery. Off by default; see [`WebSubConfig`].
    pub websub: WebSubConfig,
    /// The news sites a fresh install starts with. See [`SeedConfig`].
    pub seed: SeedConfig,
    /// How values an item carries are mapped to objects. See
    /// [`ClassifierConfig`].
    pub classifier: ClassifierConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            database: DatabaseConfig::default(),
            scheduler: SchedulerConfig::default(),
            http: HttpConfig::default(),
            engine: Capacities::default(),
            items: ItemsConfig::default(),
            pipeline: PipelineConfig::default(),
            retention: RetentionConfig::default(),
            downloaders: default_downloaders(),
            exporters: default_exporters(),
            log: LogConfig::default(),
            websub: WebSubConfig::default(),
            seed: SeedConfig::default(),
            classifier: ClassifierConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Loopback by default: the API is unauthenticated unless a token is set.
    pub listen: String,
    /// Optional bearer token. Required if `listen` is not a loopback address.
    pub token: Option<String>,
    /// Serve `GET /metrics` in Prometheus's text format.
    ///
    /// Off by default, and separately from the token, because the route has to
    /// sit **outside** the bearer middleware to be scrapeable: every scraper
    /// expects `/metrics` at the root and Prometheus's bearer support is rarely
    /// configured. What it exposes is eleven integers about rssa's own workload
    /// — fetches in flight, feeds failing, objects stored — and no article
    /// content, feed URLs or tokens. That is a judgement an operator may
    /// disagree with, so it is theirs to make.
    pub metrics: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".into(),
            token: None,
            metrics: false,
        }
    }
}

impl ServerConfig {
    /// The bearer token, treating blank as absent.
    ///
    /// A blank token is not a token. `RSSA_SERVER__TOKEN=` from an unset shell
    /// variable, or `token = ""` in the file, used to be `Some("")` — which
    /// satisfied the "is a token set?" check while `Authorization: Bearer `
    /// authenticated from anywhere, leaving the write API world-open on a
    /// public interface.
    ///
    /// Every caller goes through this, so the rule has exactly one
    /// implementation and cannot drift between the validator and the
    /// middleware that enforces it.
    pub fn token(&self) -> Option<&str> {
        self.token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }
}

/// Below this, a token on a public interface is not worth the name.
///
/// Enforced only off loopback: a local-only daemon may reasonably use a short
/// one, but anything reachable from a network is subject to guessing.
pub const MIN_PUBLIC_TOKEN_LEN: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    /// `surrealkv://<path>` or `rocksdb://<path>` for an embedded database,
    /// `memory` for an ephemeral one, `ws://host:port` to use a remote server.
    /// A relative path resolves against the data directory.
    pub url: String,
    pub namespace: String,
    pub database: String,
    /// Credentials, only meaningful for a remote `ws://` database.
    pub username: Option<String>,
    pub password: Option<String>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: "surrealkv://db".into(),
            namespace: "rssa".into(),
            database: "rssa".into(),
            username: None,
            password: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SchedulerConfig {
    /// Global cap on fetches in flight.
    pub max_concurrent: usize,
    /// Politeness, at the level of **fetch jobs**: how many of a host's URIs
    /// may be in flight at once.
    ///
    /// Not the same limit as [`HttpConfig::per_host_requests`], and both are
    /// needed. This one is **admission**: it is taken before the global permit,
    /// so a task never holds a global slot while queuing for a host slot.
    /// Without it, twenty feeds on one publisher take the whole global budget
    /// and stall every other host behind them — sixteen slots held while two
    /// fetches are actually on the wire.
    ///
    /// It cannot be the politeness limit on its own, because one fetch job is
    /// not one request: the `extract` stage fetches an article per object, and
    /// a crawler will fetch a page per link.
    pub per_host_concurrent: usize,
    /// Spread each URI's fire time by up to this much, derived from its id.
    #[serde(with = "humantime_serde")]
    pub jitter: Duration,
    /// How long one downloader gets before it is abandoned.
    ///
    /// **This must comfortably exceed [`HttpConfig::timeout`], because one
    /// fetch job is several sequential requests.** A cold host costs a
    /// `robots.txt` lookup and then the document — two round trips before
    /// anything is parsed — and a redirect adds another each.
    ///
    /// It defaulted to 30s against a 20s HTTP timeout, so two sequential
    /// requests could not both finish. The job was abandoned, reported as
    /// `transient`, and charged to the PUBLISHER'S backoff curve: a site that
    /// answered every request correctly, in ten seconds each, was marked
    /// failing and progressively stopped being polled — for a configuration
    /// choice of ours. `Config::validate` refuses that arrangement now.
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    /// Schedules given to a feed created without `-s`.
    pub default_schedules: Vec<String>,
    /// Downloaders given to a feed created without `-d`, when none can be
    /// inferred from the URL.
    pub default_downloaders: Vec<String>,
    /// Run sources whose schedule elapsed while the daemon was down.
    pub catch_up_on_start: bool,
    pub backoff: BackoffConfig,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 16,
            per_host_concurrent: 2,
            jitter: Duration::from_secs(30),
            timeout: Duration::from_secs(60),
            default_schedules: vec!["@hourly".into()],
            default_downloaders: vec!["feed".into()],
            catch_up_on_start: true,
            backoff: BackoffConfig::default(),
        }
    }
}

/// Exponential backoff applied to a repeatedly failing source.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackoffConfig {
    #[serde(with = "humantime_serde")]
    pub base: Duration,
    #[serde(with = "humantime_serde")]
    pub max: Duration,
    pub factor: f64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(60),
            max: Duration::from_secs(6 * 3600),
            factor: 2.0,
        }
    }
}

impl BackoffConfig {
    /// How long to wait after `failures` consecutive failures.
    pub fn delay(&self, failures: u32) -> Duration {
        if failures == 0 {
            return Duration::ZERO;
        }
        let exp = self.factor.powi(failures.saturating_sub(1).min(32) as i32);
        let secs = self.base.as_secs_f64() * exp;
        if secs.is_finite() {
            Duration::from_secs_f64(secs.min(self.max.as_secs_f64()))
        } else {
            self.max
        }
    }
}

/// How long history is kept.
///
/// Without this the service grows without bound: a hundred feeds polled
/// hourly is millions of rows a year, and almost none of it is ever read again.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// Delete objects older than this. Zero disables object pruning.
    ///
    /// Starred objects are never deleted, whatever this says — the user marked
    /// them precisely so they would not go.
    #[serde(with = "humantime_serde")]
    pub objects: Duration,
    /// Delete run records older than this. Zero disables run pruning.
    #[serde(with = "humantime_serde")]
    pub runs: Duration,
    /// How often to sweep.
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            // Off by default: silently deleting a user's archive because they
            // never read the config would be the wrong surprise.
            objects: Duration::ZERO,
            runs: Duration::from_secs(30 * 86400),
            interval: Duration::from_secs(6 * 3600),
        }
    }
}

impl RetentionConfig {
    pub fn prunes_anything(&self) -> bool {
        !self.objects.is_zero() || !self.runs.is_zero()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    /// Politeness, at the level of **requests**: how many may be open to one
    /// host at a time, anywhere in the process.
    ///
    /// This is the one that actually bounds what a publisher sees. The
    /// scheduler's limit counts fetch *jobs*, and one job is not one request —
    /// the `extract` stage makes one per object it enriches, and a crawler
    /// makes one per link it follows. Both went straight past the lane's
    /// semaphore, so a single feed could open a hundred connections to one
    /// server while the meter said two.
    ///
    /// Enforced inside the HTTP client, so nothing can route around it by not
    /// being a downloader.
    pub per_host_requests: usize,
    pub user_agent: String,
    /// Browsers to present as instead, one per host.
    ///
    /// Empty — the default — means rssa always sends `user_agent`, which is the
    /// honest behaviour. Set it because a great many publishers reject an
    /// unrecognised `User-Agent` outright, before robots.txt is consulted, and
    /// no amount of politeness elsewhere fixes a 403.
    ///
    /// **robots.txt still matches on `user_agent`.** Only the header rotates,
    /// so a publisher writing a `User-agent: rssa` group still gets it obeyed.
    /// Rotation changes what a server is told, never which rules are followed.
    ///
    /// `["default"]` uses the shipped list — see `rssa_plugins::agents`, and
    /// note that a fixed list ages into a fingerprint of its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_agents: Vec<String>,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub connect_timeout: Duration,
    pub max_redirects: usize,
    /// Refuse to fetch paths disallowed by the host's robots.txt.
    pub respect_robots: bool,
    /// Cap on a single response body, so one enormous page cannot exhaust memory.
    pub max_body_bytes: usize,
    /// Response cache, shared by every downloader and stage that fetches.
    pub cache: HttpCacheConfig,
}

/// The shared HTTP response cache.
///
/// One fetch used to mean one request, so a cache bought little. Crawling
/// changes that: the same article is linked from several index pages, and an
/// hourly crawl of a site re-reaches yesterday's articles every time. Without a
/// cache, every crawl re-downloads every page it can still see.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpCacheConfig {
    pub enabled: bool,
    /// Do not ask the server at all about a URL fetched more recently than
    /// this.
    ///
    /// Revalidation is cheap per request but it is still a request: hourly
    /// crawls of two thousand sites are a hundred thousand conditional
    /// requests an hour whether or not each one returns 304. This window is
    /// what actually reduces the number, and it is the difference between
    /// polite and merely correct.
    ///
    /// It never applies to a caller that supplied its own validators — a
    /// scheduled feed poll is asking on purpose and always reaches the server.
    #[serde(with = "humantime_serde")]
    pub min_refetch: Duration,
    /// Entries to keep. Keys come from other people's markup, so this is
    /// bounded for the same reason the robots cache and the per-host semaphore
    /// map are.
    pub max_entries: usize,
    /// Total size of cached bodies. The stricter of the two limits wins.
    pub max_bytes: usize,
    /// Bodies larger than this are revalidated but never stored, so one huge
    /// page cannot evict everything else.
    pub max_body_bytes: usize,
    /// A directory for the second, durable tier. Absent means memory only.
    ///
    /// Off by default because it writes every fetched page to somebody's disk,
    /// and a daemon polling twenty feeds gains nothing from it — the validators
    /// live on the URI row and the next poll is conditional anyway.
    ///
    /// A crawler is the opposite case. A deep walk is thousands of pages over
    /// hours, and a restart in the middle re-fetches every one of them from a
    /// publisher who did not ask to be crawled twice; the memory tier evicts
    /// its own beginning while the crawl is still running; and writing rules
    /// against a corpus means reading the same pages days apart, which is
    /// exactly what a bounded in-memory cache cannot do.
    ///
    /// Unbounded on purpose. The memory tier has limits because it competes
    /// with the process for RAM; a disk tier competes with nothing, and a cap
    /// that silently discarded the middle of a crawl would be worse than the
    /// space. Point it at a filesystem you can afford, and delete the directory
    /// to clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<std::path::PathBuf>,
}

impl Default for HttpCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_refetch: Duration::from_secs(6 * 60 * 60),
            max_entries: 20_000,
            max_bytes: 256 * 1024 * 1024,
            max_body_bytes: 1024 * 1024,
            dir: None,
        }
    }
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: concat!("rssa/", env!("CARGO_PKG_VERSION")).into(),
            user_agents: Vec::new(),
            timeout: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(10),
            max_redirects: 5,
            respect_robots: true,
            max_body_bytes: 16 * 1024 * 1024,
            per_host_requests: 2,
            cache: HttpCacheConfig::default(),
        }
    }
}

/// What a brand-new database starts with.
///
/// # Why an empty database is a bad first experience
///
/// rssa is a global news service, and the first thing it can do with an empty
/// database is nothing. Somebody has to find a feed URL before anything
/// happens, which is a research task rather than a product.
///
/// So a fresh install arrives knowing about several hundred news sites in over
/// a hundred countries — ingested from a published directory and **verified
/// feed by feed** at build time, because a URL that 404s is worse than no URL:
/// it looks like a tracked feed and fails on every poll for ever.
///
/// # Seeded disabled, and only into an empty database
///
/// Every seeded feed arrives switched off. Nine hundred feeds scheduled at
/// first launch would fire nine hundred requests before the user had chosen
/// anything, and the per-host limiter does not help when every host is
/// different. Enabling one is the deliberate act:
/// `rssa feed update <url> --enable`.
///
/// It runs only when there are **no URIs at all**, so it cannot fight an
/// operator who has curated their own list, and it never re-adds a feed
/// somebody deleted.
/// The classifier that maps values an item carries to the objects they name.
///
/// See `rssa_core::classify` for what it does and how it learns. Nothing here
/// says what maps to what; that comes from reviews.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClassifierConfig {
    /// Look at values at all. Off means no proposals, no mappings and no
    /// review queue; objects are still embedded so turning it on later has
    /// something to search.
    pub enabled: bool,
    /// How many nearest objects to consider per value, and to show a reviewer.
    pub candidates: usize,
    /// How many nearest reviewed rows to learn from per value.
    pub neighbours: usize,
    /// Reviewed rows a model needs before its decisions are applied without a
    /// reviewer. Below this every value is a proposal, however sure the model.
    pub min_samples: u64,
    /// Where vectors come from. See [`EmbedderConfig`].
    pub embedder: EmbedderConfig,
}

impl Default for ClassifierConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            candidates: 5,
            neighbours: 10,
            min_samples: 20,
            embedder: EmbedderConfig::default(),
        }
    }
}

/// What turns text into a vector.
///
/// `hash` is the built-in vectorizer: offline, deterministic, no model. `http`
/// is an OpenAI-compatible embeddings endpoint — what Ollama and most hosted
/// providers serve — which understands meaning where the hash understands
/// spelling. Vectors from two embedders are never compared: switching means
/// `rssa classifier reindex`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmbedderConfig {
    /// `hash` or `http`.
    pub kind: String,
    /// The endpoint, for `http`: e.g. `http://127.0.0.1:11434/v1/embeddings`.
    pub url: Option<String>,
    /// The model name the endpoint expects.
    pub model: Option<String>,
    /// The environment variable holding the bearer token, if the endpoint
    /// wants one. The token itself never goes in a config file.
    pub api_key_env: Option<String>,
    /// How long one embedding call may take. This runs on the crawl's path,
    /// so it is short.
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    /// Ask the endpoint for vectors of the index's width (256). Models with
    /// truncatable embeddings honour it and lose nothing; a model that does
    /// not support the parameter rejects every request, so turn this off for
    /// one and its native width is fitted instead.
    pub dimensions: bool,
}

impl Default for EmbedderConfig {
    fn default() -> Self {
        Self {
            kind: "hash".into(),
            url: None,
            model: None,
            api_key_env: None,
            timeout: Duration::from_secs(5),
            dimensions: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedConfig {
    /// Populate an empty database with the shipped list of news sites.
    pub enabled: bool,
}

impl Default for SeedConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Push delivery over WebSub.
///
/// # Why it is off by default
///
/// A hub can only deliver to a URL it can reach, so this needs rssa to be
/// publicly addressable — which the default deployment deliberately is not.
/// `Config::validate` refuses a non-loopback listener without a token for good
/// reason, and WebSub is the one feature that requires crossing that line. It
/// is opt-in, and turning it on is a decision about exposure rather than a
/// performance setting.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebSubConfig {
    pub enabled: bool,
    /// The public base URL a hub should call back on, e.g.
    /// `https://rssa.example.com`. Callbacks are mounted beneath it at
    /// `/websub/{id}`.
    ///
    /// There is no sensible default: rssa cannot know what address the world
    /// reaches it at, and guessing would produce subscriptions that verify
    /// against nothing. Empty means WebSub stays off however `enabled` is set.
    pub callback_base: String,
    /// How long a lease to ask for. Hubs may grant less, and the renewal timer
    /// uses what was granted rather than what was asked.
    #[serde(with = "humantime_serde")]
    pub lease: Duration,
    /// Renew this long before a lease lapses.
    ///
    /// A lapsed subscription does not fail loudly — it goes quiet — so the
    /// margin is generous. Losing a day of push is worse than a redundant
    /// resubscription.
    #[serde(with = "humantime_serde")]
    pub renew_before: Duration,
}

impl Default for WebSubConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            callback_base: String::new(),
            lease: Duration::from_secs(10 * 24 * 60 * 60),
            renew_before: Duration::from_secs(24 * 60 * 60),
        }
    }
}

impl WebSubConfig {
    /// Whether push is actually usable, as opposed to merely switched on.
    ///
    /// `enabled` without a callback base is a configuration mistake rather than
    /// a state to run in: every subscription would be sent with an address no
    /// hub can reach, verify against nothing, and leave the feed unpolled in the
    /// belief that push had taken over.
    pub fn is_usable(&self) -> bool {
        self.enabled && !self.callback_base.trim().is_empty()
    }
}

/// How an item is identified, and therefore deduplicated.
///
/// An item is keyed and checked against the store BEFORE it becomes an
/// object, which is why this is its own section and not a stage's options:
/// the pipeline's stages process objects, and by the time one exists the
/// question of whether it is new has been answered. The rules — the canonical
/// URL, else the guid, else title and date — are in `docs/pipeline.md`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ItemsConfig {
    /// Include the URI in the key, so the same story syndicated to two feeds
    /// is stored twice, once per feed.
    ///
    /// Off by default: one story should be one object, whichever feed carried
    /// it.
    pub per_source: bool,
    /// Prefer the feed's own guid over the URL. Some publishers rewrite URLs
    /// but keep guids stable; most do the opposite.
    pub prefer_guid: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PipelineConfig {
    /// Stage plugin names, applied in this order. Reordering this list
    /// reorders the pipeline; every name must be a registered stage.
    pub stages: Vec<String>,
    /// Per-stage options, keyed by plugin name.
    pub options: BTreeMap<String, PluginSection>,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            stages: ["normalize", "language"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            options: BTreeMap::new(),
        }
    }
}

/// One `[downloaders.x]` / `[exporters.x]` / `[pipeline.options.x]` table.
///
/// `enabled` is understood by the framework; everything else is passed to the
/// plugin untouched, which is what keeps plugin options out of `rssa-core`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSection {
    #[serde(default = "crate::config::default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub options: toml::Table,
}

impl Default for PluginSection {
    fn default() -> Self {
        Self {
            enabled: true,
            options: toml::Table::new(),
        }
    }
}

impl PluginSection {
    pub fn enabled() -> Self {
        Self::default()
    }

    pub fn disabled() -> Self {
        Self {
            enabled: false,
            options: toml::Table::new(),
        }
    }

    pub fn with(mut self, key: &str, value: toml::Value) -> Self {
        self.options.insert(key.to_string(), value);
        self
    }

    pub fn plugin_config(&self) -> crate::plugin::PluginConfig {
        crate::plugin::PluginConfig::new(toml::Value::Table(self.options.clone()))
    }
}

#[doc(hidden)]
pub fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    /// Turn logging off entirely.
    ///
    /// Off means off: no file, no stderr, nothing. Useful when rssa is embedded
    /// in something with its own subscriber, and honest about the fact that
    /// `level = "off"` is a filter rather than a switch.
    pub enabled: bool,
    /// A tracing filter: a bare level (`info`), or per-target
    /// (`rssa_server=debug,warn`). `RSSA_LOG` overrides it.
    pub level: String,
    pub format: LogFormat,
    /// Also write to this file. Unset means stderr only.
    ///
    /// Stderr is always written, because that is where a service manager
    /// collects logs from — systemd hands it to the journal, Docker to
    /// `docker logs` — and a daemon that logged only to a file it chose would
    /// be invisible to both. A file is what a machine without either wants, and
    /// it is additional rather than instead.
    ///
    /// `path = "default"` resolves to the standard location for how rssa is
    /// installed: `/var/log/rssa` system-wide, `$XDG_STATE_HOME/rssa`
    /// (`~/.local/state/rssa`) for a user install — the XDG directory for state
    /// that persists but is not configuration and not data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// How often to start a new file, when logging to one.
    ///
    /// A log that never rotates is the same defect as a database that never
    /// prunes: it works for a month and then fills the disk.
    pub rotation: LogRotation,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            level: "info".into(),
            format: LogFormat::Text,
            file: None,
            rotation: LogRotation::Daily,
        }
    }
}

/// How often a log file is rolled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogRotation {
    /// One file, never rolled. Fine when something else rotates it — logrotate,
    /// or a container that never keeps a filesystem.
    Never,
    Hourly,
    Daily,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Text,
    Json,
}

fn default_downloaders() -> BTreeMap<String, PluginSection> {
    BTreeMap::from([
        ("feed".into(), PluginSection::enabled()),
        ("html".into(), PluginSection::enabled()),
        ("jsonapi".into(), PluginSection::disabled()),
    ])
}

fn default_exporters() -> BTreeMap<String, PluginSection> {
    BTreeMap::from([
        ("surrealdb".into(), PluginSection::enabled()),
        ("jsonl".into(), PluginSection::disabled()),
        ("nats".into(), PluginSection::disabled()),
        ("webhook".into(), PluginSection::disabled()),
    ])
}

/// Where the config and data directories were resolved to, and whether the
/// process fell back from `/etc` — the daemon logs this at startup so there is
/// never any doubt about which file is in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
    /// Where `log.file = "default"` resolves to.
    ///
    /// `/var/log/rssa` system-wide, `$XDG_STATE_HOME/rssa` for a user install.
    /// Logs are *state*, not data: the XDG spec separates them, and putting
    /// them in the data directory would mean a backup of the database swept up
    /// a month of text nobody wanted.
    pub log_dir: PathBuf,
    /// True when `/etc/rssa` was unavailable and the XDG location is in use.
    pub user_scoped: bool,
}

impl Config {
    /// Load configuration, creating a default file if none exists.
    ///
    /// `explicit` is the `--config` flag, which overrides everything and must
    /// exist.
    pub fn load(explicit: Option<&Path>) -> Result<(Config, Paths)> {
        let paths = resolve_paths(explicit)?;
        Self::load_from(&paths)
    }

    /// Load from already-resolved paths, without touching the filesystem to
    /// find them. Useful in tests.
    pub fn load_from(paths: &Paths) -> Result<(Config, Paths)> {
        let config: Config = Figment::from(Serialized::defaults(Config::default()))
            .merge(Toml::file(&paths.config_file))
            .merge(
                Env::prefixed("RSSA_")
                    .filter(|key| {
                        let key = key.as_str().to_ascii_uppercase();
                        !RESERVED_ENV.contains(&key.as_str())
                    })
                    .split("__"),
            )
            .extract()
            .map_err(|e| Error::config(format!("{}: {e}", paths.config_file.display())))?;

        config.validate()?;
        Ok((config, paths.clone()))
    }

    /// Catch mistakes at startup rather than at the first fetch.
    pub fn validate(&self) -> Result<()> {
        match self.classifier.embedder.kind.as_str() {
            "hash" => {}
            "http" => {
                if self.classifier.embedder.url.is_none() {
                    return Err(Error::config(
                        "classifier.embedder.url is required when kind = \"http\"",
                    ));
                }
            }
            other => {
                return Err(Error::config(format!(
                    "classifier.embedder.kind must be \"hash\" or \"http\", not \"{other}\""
                )))
            }
        }
        if self.classifier.candidates == 0 {
            return Err(Error::config("classifier.candidates must be at least 1"));
        }
        if self.scheduler.max_concurrent == 0 {
            return Err(Error::config("scheduler.max_concurrent must be at least 1"));
        }
        if self.scheduler.per_host_concurrent == 0 {
            return Err(Error::config(
                "scheduler.per_host_concurrent must be at least 1",
            ));
        }
        // A fetch job is several SEQUENTIAL requests: a `robots.txt` lookup on
        // a cold host, then the document, plus one per redirect. A job budget
        // that cannot hold two of them abandons a fetch in which every single
        // request succeeded — and reports it as the publisher's failure, so a
        // site answering correctly in ten seconds a time is marked failing and
        // backed off for a choice we made.
        //
        // Two is the floor, not a recommendation: robots plus the document,
        // with nothing left for a redirect.
        let floor = self.http.timeout.saturating_mul(2);
        if self.scheduler.timeout < floor {
            return Err(Error::config(format!(
                "scheduler.timeout ({:?}) is less than twice http.timeout \
                 ({:?}). One fetch job is several sequential requests — a \
                 robots.txt lookup on a cold host, then the document, plus one \
                 per redirect — so this budget abandons fetches in which every \
                 request succeeded, and charges them to the publisher. Raise \
                 scheduler.timeout to at least {:?}, or lower http.timeout.",
                self.scheduler.timeout, self.http.timeout, floor
            )));
        }

        // Zero here would not disable the limit, it would deadlock every
        // request — a mistake that presents as a hang rather than an error.
        if self.http.per_host_requests == 0 {
            return Err(Error::config(
                "http.per_host_requests must be at least 1 — zero is not \
                 `unlimited`, it is a permit nobody can ever take",
            ));
        }
        // tokio's channel constructors assert on a zero capacity, so without
        // this a `[engine] fetch_jobs = 0` panics at startup instead of being
        // reported as the configuration error it is.
        for (key, capacity) in self.engine.entries() {
            if capacity == 0 {
                return Err(Error::config(format!("engine.{key} must be at least 1")));
            }
        }
        if self.pipeline.stages.is_empty() {
            return Err(Error::config(
                "pipeline.stages must name at least one stage",
            ));
        }
        if self.retention.prunes_anything() && self.retention.interval.is_zero() {
            return Err(Error::config(
                "retention.interval must be greater than zero",
            ));
        }
        if self.scheduler.backoff.factor < 1.0 {
            return Err(Error::config(
                "scheduler.backoff.factor must be at least 1.0",
            ));
        }
        for expr in &self.scheduler.default_schedules {
            crate::schedule::Schedule::parse(expr)?;
        }
        if !self.enabled_exporters().any(|_| true) {
            return Err(Error::config(
                "no exporters are enabled; objects would be fetched and discarded",
            ));
        }
        // A non-loopback listener without a usable token would expose an
        // unauthenticated write API to the network.
        if !self.listens_on_loopback() {
            match self.server.token() {
                None => {
                    return Err(Error::config(format!(
                        "server.listen is {} but server.token is unset or blank; \
                         set a token or listen on 127.0.0.1",
                        self.server.listen
                    )))
                }
                Some(token) if token.len() < MIN_PUBLIC_TOKEN_LEN => {
                    return Err(Error::config(format!(
                        "server.token is only {} characters; a listener on {} needs at \
                         least {MIN_PUBLIC_TOKEN_LEN}. Generate one with \
                         `openssl rand -hex 24`.",
                        token.len(),
                        self.server.listen
                    )))
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    fn listens_on_loopback(&self) -> bool {
        use std::net::{IpAddr, SocketAddr};
        match self.server.listen.parse::<SocketAddr>() {
            Ok(addr) => addr.ip().is_loopback(),
            // Not an address literal (a hostname); treat as non-loopback.
            Err(_) => self
                .server
                .listen
                .rsplit_once(':')
                .map(|(host, _)| host)
                .and_then(|h| h.parse::<IpAddr>().ok())
                .map(|ip| ip.is_loopback())
                .unwrap_or(false),
        }
    }

    pub fn enabled_downloaders(&self) -> impl Iterator<Item = (&String, &PluginSection)> {
        self.downloaders.iter().filter(|(_, s)| s.enabled)
    }

    pub fn enabled_exporters(&self) -> impl Iterator<Item = (&String, &PluginSection)> {
        self.exporters.iter().filter(|(_, s)| s.enabled)
    }

    /// Options for one downloader, or an empty table if it has no section.
    /// Whether this downloader may be used to fetch a source.
    ///
    /// **The one place that answers it.** `enabled = false` used to mean only
    /// "drop this plugin's options": the engine built its `downloader_configs`
    /// map from the enabled sections, and `fetch_one` then ran whatever a
    /// source named with an EMPTY config. So `[downloaders.jsonapi] enabled =
    /// false` — the shipped default, with the documented `items_path` and API
    /// key sitting beneath it — still ran on `rssa feed create … -d jsonapi`,
    /// without the mapping or the key, and the 401 that came back was charged
    /// to the publisher on every poll. An operator switching `html` off kept
    /// scraping, with their selectors silently discarded.
    ///
    /// A downloader the config does not mention takes the shipped default, and
    /// one that is not shipped at all is enabled — a third-party plugin
    /// somebody installed and named on a feed is meant to run. That matters
    /// because a config naming only `[downloaders.jsonapi]` replaces the whole
    /// map, and it must not thereby switch off `feed` and `html`.
    pub fn downloader_enabled(&self, name: &str) -> bool {
        match self.downloaders.get(name) {
            Some(section) => section.enabled,
            None => default_downloaders().get(name).is_none_or(|s| s.enabled),
        }
    }

    pub fn downloader_config(&self, name: &str) -> crate::plugin::PluginConfig {
        self.downloaders
            .get(name)
            .map(|s| s.plugin_config())
            .unwrap_or_default()
    }

    pub fn stage_config(&self, name: &str) -> crate::plugin::PluginConfig {
        self.pipeline
            .options
            .get(name)
            .map(|s| s.plugin_config())
            .unwrap_or_default()
    }

    /// Absolute path or connection string for the database, resolving a
    /// relative embedded path against the data directory.
    pub fn database_url(&self, data_dir: &Path) -> String {
        for scheme in ["surrealkv://", "rocksdb://", "file://"] {
            if let Some(path) = self.database.url.strip_prefix(scheme) {
                let p = Path::new(path);
                if p.is_absolute() {
                    return self.database.url.clone();
                }
                return format!("{scheme}{}", data_dir.join(p).display());
            }
        }
        self.database.url.clone()
    }
}

/// The paths for a config file the user named, wherever it is.
///
/// **The data directory follows the config file, not the way it was reached.**
/// Both explicit branches used to hard-code the system data directory, so one
/// file meant two different databases: `rssa server` found
/// `~/.config/rssa/config.toml` on its own and stored under
/// `~/.local/share/rssa`, while `rssa server --config
/// ~/.config/rssa/config.toml` — the same file — resolved the shipped relative
/// `surrealkv://db` against `/var/lib/rssa` and either failed on permissions or
/// silently opened a second, empty database in which every feed had vanished.
/// `docs/config.md` presents the two as one ladder, and they have to behave
/// like one.
///
/// A path in neither well-known directory keeps the system data directory, as
/// before; such a config can name an absolute `[database].url` and usually
/// does.
fn paths_for(config_file: PathBuf) -> Paths {
    let user_scoped = user_config_dir().is_some_and(|dir| is_inside(&config_file, &dir));
    Paths {
        config_file,
        data_dir: default_data_dir(user_scoped),
        log_dir: default_log_dir(user_scoped),
        user_scoped,
    }
}

/// Whether `path` is inside `dir`, whatever spelling either arrives in.
///
/// `Path::starts_with` compares components of the strings it is given, so
/// `cd ~/.config/rssa && rssa server --config config.toml` compared
/// `config.toml` against the home directory, decided "not the user's", and
/// opened a different database from the one `rssa server` opens on its own for
/// that very file. Both sides are made absolute first — resolving symlinks when
/// the path exists, so a `$HOME` that is a symlink still matches, and falling
/// back to plain absolutisation when it does not.
fn is_inside(path: &Path, dir: &Path) -> bool {
    // A path that does not exist cannot be canonicalised, so its PARENT is
    // canonicalised instead and the file name put back. Canonicalising one side
    // and merely absolutising the other made them disagree wherever a parent is
    // a symlink — `/var` on macOS, `TMPDIR` on plenty of Linux boxes — which is
    // exactly the case this function was written for.
    fn normalise(p: &Path) -> PathBuf {
        if let Ok(real) = p.canonicalize() {
            return real;
        }
        match (p.parent(), p.file_name()) {
            (Some(parent), Some(name)) => normalise(parent).join(name),
            _ => std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()),
        }
    }
    normalise(path).starts_with(normalise(dir))
}

/// Decide which config file and data directory to use, creating them if needed.
pub fn resolve_paths(explicit: Option<&Path>) -> Result<Paths> {
    // 1. An explicit --config must exist; silently creating it elsewhere would
    //    hide a typo in a path the user typed deliberately.
    if let Some(path) = explicit {
        if !path.exists() {
            return Err(Error::config(format!("{}: no such file", path.display())));
        }
        return Ok(paths_for(path.to_path_buf()));
    }

    // 2. $RSSA_CONFIG, same rule.
    if let Some(env_path) = std::env::var_os("RSSA_CONFIG") {
        let path = PathBuf::from(env_path);
        if !path.exists() {
            return Err(Error::config(format!(
                "RSSA_CONFIG={}: no such file",
                path.display()
            )));
        }
        return Ok(paths_for(path));
    }

    // 3. An existing file, system first.
    let system = Path::new(SYSTEM_CONFIG_DIR).join(CONFIG_FILE);
    if system.is_file() {
        return Ok(Paths {
            config_file: system,
            data_dir: default_data_dir(false),
            log_dir: default_log_dir(false),
            user_scoped: false,
        });
    }
    if let Some(user) = user_config_dir() {
        let candidate = user.join(CONFIG_FILE);
        if candidate.is_file() {
            return Ok(Paths {
                config_file: candidate,
                data_dir: default_data_dir(true),
                log_dir: default_log_dir(true),
                user_scoped: true,
            });
        }
    }

    // 4. Nothing exists: create one, preferring /etc and falling back to XDG.
    create_default_config()
}

/// Write a fully commented default config, trying `/etc/rssa` and falling back
/// to the user's config directory when `/etc` is not writable.
fn create_default_config() -> Result<Paths> {
    let template = default_config_toml();

    let system_dir = Path::new(SYSTEM_CONFIG_DIR);
    match write_config_dir(system_dir, &template) {
        Ok(path) => {
            return Ok(Paths {
                config_file: path,
                data_dir: default_data_dir(false),
                log_dir: default_log_dir(false),
                user_scoped: false,
            })
        }
        Err(e) if is_permission_error(&e) => {
            tracing::info!(
                "cannot write {}: {e}; using the per-user config directory instead",
                system_dir.display()
            );
        }
        Err(e) => {
            return Err(Error::config(format!("{}: {e}", system_dir.display())));
        }
    }

    let user_dir = user_config_dir()
        .ok_or_else(|| Error::config("cannot determine a per-user config directory"))?;
    let path = write_config_dir(&user_dir, &template)
        .map_err(|e| Error::config(format!("{}: {e}", user_dir.display())))?;
    Ok(Paths {
        config_file: path,
        data_dir: default_data_dir(true),
        log_dir: default_log_dir(true),
        user_scoped: true,
    })
}

fn write_config_dir(dir: &Path, contents: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(CONFIG_FILE);
    // create_new: never clobber a config that appeared since we last looked.
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(contents.as_bytes())?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(path)
}

fn is_permission_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

fn user_config_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.config_dir().join("rssa"))
}

fn user_data_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.data_dir().join("rssa"))
}

/// Where logs go when `log.file = "default"`.
///
/// The XDG *state* directory for a user install, not the data directory. The
/// spec keeps them apart precisely so that backing up your database does not
/// sweep up a month of log text, and `directories` already knows where it is.
pub fn default_log_dir(user_scoped: bool) -> PathBuf {
    if user_scoped {
        directories::BaseDirs::new()
            .and_then(|d| d.state_dir().map(|p| p.join("rssa")))
            .unwrap_or_else(|| PathBuf::from(SYSTEM_LOG_DIR))
    } else {
        PathBuf::from(SYSTEM_LOG_DIR)
    }
}

/// The data directory matching the chosen config scope.
pub fn default_data_dir(user_scoped: bool) -> PathBuf {
    if user_scoped {
        user_data_dir().unwrap_or_else(|| PathBuf::from(SYSTEM_DATA_DIR))
    } else {
        PathBuf::from(SYSTEM_DATA_DIR)
    }
}

/// The commented default written on first run.
pub fn default_config_toml() -> String {
    include_str!("../../../config/config.default.toml").to_string()
}
