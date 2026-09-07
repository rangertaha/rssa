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
    pub pipeline: PipelineConfig,
    pub retention: RetentionConfig,
    /// Per-downloader options, keyed by plugin name: `[downloaders.feed]`.
    pub downloaders: BTreeMap<String, PluginSection>,
    /// Per-exporter options, keyed by plugin name: `[exporters.nats]`.
    pub exporters: BTreeMap<String, PluginSection>,
    pub log: LogConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            database: DatabaseConfig::default(),
            scheduler: SchedulerConfig::default(),
            http: HttpConfig::default(),
            engine: Capacities::default(),
            pipeline: PipelineConfig::default(),
            retention: RetentionConfig::default(),
            downloaders: default_downloaders(),
            exporters: default_exporters(),
            log: LogConfig::default(),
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
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".into(),
            token: None,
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
    /// Politeness: simultaneous fetches against one host.
    pub per_host_concurrent: usize,
    /// Spread each source's fire time by up to this much, derived from its id.
    #[serde(with = "humantime_serde")]
    pub jitter: Duration,
    /// How long one downloader gets before it is abandoned.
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
            timeout: Duration::from_secs(30),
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
/// Without this an aggregator grows without bound: a hundred feeds polled
/// hourly is millions of rows a year, and almost none of it is ever read again.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// Delete items older than this. Zero disables item pruning.
    ///
    /// Starred items are never deleted, whatever this says — the user marked
    /// them precisely so they would not go.
    #[serde(with = "humantime_serde")]
    pub items: Duration,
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
            items: Duration::ZERO,
            runs: Duration::from_secs(30 * 86400),
            interval: Duration::from_secs(6 * 3600),
        }
    }
}

impl RetentionConfig {
    pub fn prunes_anything(&self) -> bool {
        !self.items.is_zero() || !self.runs.is_zero()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    pub user_agent: String,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub connect_timeout: Duration,
    pub max_redirects: usize,
    /// Refuse to fetch paths disallowed by the host's robots.txt.
    pub respect_robots: bool,
    /// Cap on a single response body, so one enormous page cannot exhaust memory.
    pub max_body_bytes: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: concat!("rssa/", env!("CARGO_PKG_VERSION")).into(),
            timeout: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(10),
            max_redirects: 5,
            respect_robots: true,
            max_body_bytes: 16 * 1024 * 1024,
        }
    }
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
            stages: ["fields", "normalize", "fingerprint", "dedupe", "language"]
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
    pub level: String,
    pub format: LogFormat,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            format: LogFormat::Text,
        }
    }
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
        if self.scheduler.max_concurrent == 0 {
            return Err(Error::config("scheduler.max_concurrent must be at least 1"));
        }
        if self.scheduler.per_host_concurrent == 0 {
            return Err(Error::config(
                "scheduler.per_host_concurrent must be at least 1",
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
                "no exporters are enabled; items would be fetched and discarded",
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

    pub fn exporter_config(&self, name: &str) -> crate::plugin::PluginConfig {
        self.exporters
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
            user_scoped: false,
        });
    }
    if let Some(user) = user_config_dir() {
        let candidate = user.join(CONFIG_FILE);
        if candidate.is_file() {
            return Ok(Paths {
                config_file: candidate,
                data_dir: default_data_dir(true),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_environment_variables_are_not_read_as_config_keys() {
        // RSSA_CONFIG is the documented way to relocate the config file. With
        // `deny_unknown_fields`, letting the RSSA_ env layer see it would make
        // setting it a startup failure.
        let dir = std::env::temp_dir().join(format!("rssa-env-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        std::fs::write(&file, "[server]\nlisten = \"127.0.0.1:9999\"\n").unwrap();

        std::env::set_var("RSSA_CONFIG", &file);
        std::env::set_var("RSSA_SERVER", "http://example.com");
        std::env::set_var("RSSA_TOKEN", "secret");
        std::env::set_var("RSSA_LOG", "debug");

        let paths = Paths {
            config_file: file,
            data_dir: dir.clone(),
            user_scoped: true,
        };
        let (config, _) = Config::load_from(&paths).expect("reserved vars must be ignored");
        assert_eq!(config.server.listen, "127.0.0.1:9999");

        for var in ["RSSA_CONFIG", "RSSA_SERVER", "RSSA_TOKEN", "RSSA_LOG"] {
            std::env::remove_var(var);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// One config file means one database, however it was reached.
    ///
    /// Both explicit branches — `--config` and `$RSSA_CONFIG` — hard-coded the
    /// system data directory, so `rssa server` finding
    /// `~/.config/rssa/config.toml` on its own stored under
    /// `~/.local/share/rssa` while `rssa server --config <that same file>`
    /// resolved the shipped relative `surrealkv://db` against `/var/lib/rssa`:
    /// a permission failure for a normal user, or a second empty database in
    /// which every feed had vanished.
    #[test]
    fn a_config_file_gets_the_same_data_dir_however_it_is_named() {
        let Some(user_dir) = user_config_dir() else {
            return; // no home directory in this environment
        };

        let named = paths_for(user_dir.join(CONFIG_FILE));
        assert!(
            named.user_scoped,
            "a config in the user's own config directory is user-scoped"
        );
        assert_eq!(
            named.data_dir,
            default_data_dir(true),
            "and its data directory is the user's, exactly as when the same \
             file is found by the search ladder"
        );

        // A path in neither well-known place keeps the system directory.
        let elsewhere = paths_for(PathBuf::from("/tmp/rssa-somewhere/config.toml"));
        assert!(!elsewhere.user_scoped);
        assert_eq!(elsewhere.data_dir, default_data_dir(false));
    }

    /// A relative path to a file inside a directory is inside that directory.
    ///
    /// Tested on `is_inside` rather than by changing the process's working
    /// directory: the version that did chdir was wrapped in three `is_ok()`
    /// guards and skipped itself in silence wherever `$HOME` was unset or
    /// read-only — which is exactly where CI runs — and mutated global state
    /// that an assertion panic would never restore.
    #[test]
    fn a_path_is_inside_a_directory_however_it_is_spelled() {
        let dir = std::env::temp_dir().join(format!("rssa-inside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp directory");
        let file = dir.join(CONFIG_FILE);
        std::fs::write(&file, "").expect("a file to point at");

        assert!(is_inside(&file, &dir), "the obvious case");

        // The case that made this a function: a directory reached through a
        // symlink. `$HOME` is one on plenty of systems — `/home/u` pointing at
        // `/mnt/data/u` — and a component-wise comparison of the two spellings
        // says "not inside", so the same config file got a different data
        // directory depending on which name it was reached by.
        //
        // Unix only: `std::os::unix` does not compile on Windows, which the
        // release workflow builds. It was the one `std::os::unix` reference in
        // the workspace and it was ungated.
        #[cfg(unix)]
        {
            let linked = dir.with_extension("link");
            std::fs::remove_file(&linked).ok();
            std::os::unix::fs::symlink(&dir, &linked).expect("a symlink");
            assert!(
                is_inside(&linked.join(CONFIG_FILE), &dir),
                "a path through a symlink is inside the directory it points at"
            );
            assert!(
                is_inside(&file, &linked),
                "and so is the directory named through one"
            );
            assert!(
                is_inside(&linked.join("not-written-yet.toml"), &dir),
                "including a file that does not exist yet, whose parent is the \
                 symlink — one side canonicalised and the other merely made \
                 absolute is how the two spellings disagreed"
            );
            std::fs::remove_file(&linked).ok();
        }

        assert!(
            is_inside(&file, &dir.join(".")),
            "a directory spelled with a `.` is the same directory"
        );
        assert!(
            !is_inside(Path::new("/nowhere/else/config.toml"), &dir),
            "but not something outside it"
        );

        // A path that does not exist cannot be canonicalised and must still be
        // judged — `absolute` is the fallback.
        assert!(is_inside(&dir.join("not-written-yet.toml"), &dir));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn retention_is_off_for_items_by_default() {
        // Deleting a user's archive because they never read the config would be
        // the wrong surprise; run history is different, it is pure bookkeeping.
        let cfg = Config::default();
        assert!(cfg.retention.items.is_zero());
        assert!(!cfg.retention.runs.is_zero());
        assert!(cfg.retention.prunes_anything());
    }

    #[test]
    fn a_zero_sweep_interval_is_refused_when_something_would_be_pruned() {
        let mut cfg = Config::default();
        cfg.retention.interval = Duration::ZERO;
        assert!(cfg.validate().is_err());

        // With nothing to prune it does not matter.
        cfg.retention.items = Duration::ZERO;
        cfg.retention.runs = Duration::ZERO;
        cfg.validate().unwrap();
    }

    #[test]
    fn a_zero_channel_capacity_is_a_config_error_not_a_panic() {
        // tokio asserts on a zero-capacity channel, so this must be caught by
        // validation rather than crashing the daemon during Engine::start.
        for key in [
            "fetch_jobs",
            "download_results",
            "batches",
            "events",
            "scheduler_cmds",
        ] {
            let toml = format!("[engine]\n{key} = 0\n");
            let cfg: Config = toml::from_str(&toml).unwrap();
            let err = cfg.validate().unwrap_err();
            assert!(err.to_string().contains(key), "{key}: {err}");
        }
    }

    #[test]
    fn a_typo_in_the_engine_table_is_an_error_like_every_other_section() {
        // `fetch_job` used to load fine and silently keep the default, while
        // the user watched jobs being dropped with no diagnostic.
        let err = toml::from_str::<Config>("[engine]\nfetch_job = 8192\n").unwrap_err();
        assert!(err.to_string().contains("fetch_job"), "{err}");
    }

    #[test]
    fn defaults_are_valid() {
        Config::default().validate().unwrap();
    }

    #[test]
    fn the_shipped_default_file_parses_into_the_defaults() {
        // Guards against the commented template drifting from the Rust defaults.
        let parsed: Config =
            toml::from_str(&default_config_toml()).expect("the shipped default config must parse");
        parsed.validate().unwrap();
        assert_eq!(parsed.server.listen, Config::default().server.listen);
        assert_eq!(parsed.pipeline.stages, Config::default().pipeline.stages);
        assert_eq!(
            parsed.scheduler.max_concurrent,
            Config::default().scheduler.max_concurrent
        );
    }

    #[test]
    fn every_option_the_default_file_suggests_actually_exists() {
        // The test above parses the file AS SHIPPED, with every suggestion
        // commented out — so the suggestions themselves were checked by
        // nothing. That is how `url = "..."` came to be recommended under
        // `[downloaders.jsonapi]`, where `deny_unknown_fields` rejects it: the
        // shipped file parsed, the documented example did not, and following
        // the comments made the daemon refuse to start.
        //
        // Uncommenting every line that looks like TOML — a table header or a
        // `key = value` — keeps their order, so a commented sub-table still
        // encloses the keys under it.
        let uncommented: String = default_config_toml()
            .lines()
            .map(|line| {
                let trimmed = line.trim_start();
                let Some(rest) = trimmed.strip_prefix('#') else {
                    return line.to_string();
                };
                let rest = rest.trim_start();
                // ` = ` with the spaces, which is how every option in this
                // file is written, and which a shell example like
                // `RSSA_SCHEDULER__MAX_CONCURRENT=32 rssa server` is not.
                let looks_like_toml = rest.starts_with('[')
                    || rest.split_once(" = ").is_some_and(|(key, _)| {
                        let key = key.trim();
                        !key.is_empty()
                            && key
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    });
                if looks_like_toml {
                    rest.to_string()
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            uncommented != default_config_toml(),
            "nothing was uncommented, so this test is checking the same thing \
             as the one above"
        );

        toml::from_str::<Config>(&uncommented).unwrap_or_else(|e| {
            panic!(
                "a suggestion in config/config.default.toml does not parse — \
                 following the comments would make the daemon refuse to \
                 start:\n{e}"
            )
        });
    }

    #[test]
    fn unknown_keys_are_rejected_so_typos_are_not_silently_ignored() {
        let err = toml::from_str::<Config>("[scheduler]\nmax_concurent = 4\n").unwrap_err();
        assert!(err.to_string().contains("max_concurent"), "{err}");
    }

    #[test]
    fn a_public_listener_without_a_token_is_refused() {
        let mut cfg = Config::default();
        cfg.server.listen = "0.0.0.0:8787".into();
        assert!(cfg.validate().is_err());

        cfg.server.token = Some("a-sufficiently-long-token".into());
        cfg.validate().unwrap();
    }

    #[test]
    fn a_blank_token_does_not_count_as_a_token() {
        // `RSSA_SERVER__TOKEN=` from an unset shell variable used to satisfy
        // the check while `Authorization: Bearer ` authenticated from anywhere.
        let mut cfg = Config::default();
        cfg.server.listen = "0.0.0.0:8787".into();

        for blank in ["", "   ", "\t"] {
            cfg.server.token = Some(blank.into());
            assert!(
                cfg.validate().is_err(),
                "a blank token ({blank:?}) must not open a public listener"
            );
            assert_eq!(cfg.server.token(), None, "and must read as absent");
        }
    }

    #[test]
    fn a_short_token_is_refused_on_a_public_listener_but_fine_on_loopback() {
        let mut cfg = Config::default();
        cfg.server.token = Some("short".into());

        cfg.server.listen = "0.0.0.0:8787".into();
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("at least"), "{err}");

        // A local-only daemon may reasonably use a short one.
        cfg.server.listen = "127.0.0.1:8787".into();
        cfg.validate().unwrap();
    }

    #[test]
    fn a_token_is_trimmed_so_stray_whitespace_cannot_change_it() {
        let mut cfg = Config::default();
        cfg.server.token = Some("  a-sufficiently-long-token  ".into());
        assert_eq!(cfg.server.token(), Some("a-sufficiently-long-token"));
    }

    #[test]
    fn loopback_without_a_token_is_fine() {
        let mut cfg = Config::default();
        cfg.server.listen = "127.0.0.1:9000".into();
        cfg.validate().unwrap();
        cfg.server.listen = "[::1]:9000".into();
        cfg.validate().unwrap();
    }

    #[test]
    fn disabling_every_exporter_is_refused() {
        let mut cfg = Config::default();
        for section in cfg.exporters.values_mut() {
            section.enabled = false;
        }
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("no exporters"), "{err}");
    }

    #[test]
    fn an_unparseable_default_schedule_is_caught_at_startup() {
        let mut cfg = Config::default();
        cfg.scheduler.default_schedules = vec!["@fortnightly".into()];
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn backoff_grows_exponentially_and_is_capped() {
        let b = BackoffConfig {
            base: Duration::from_secs(60),
            max: Duration::from_secs(3600),
            factor: 2.0,
        };
        assert_eq!(b.delay(0), Duration::ZERO);
        assert_eq!(b.delay(1), Duration::from_secs(60));
        assert_eq!(b.delay(2), Duration::from_secs(120));
        assert_eq!(b.delay(3), Duration::from_secs(240));
        assert_eq!(
            b.delay(99),
            Duration::from_secs(3600),
            "must saturate at max"
        );
    }

    #[test]
    fn relative_embedded_database_paths_resolve_against_the_data_dir() {
        let cfg = Config::default();
        let resolved = cfg.database_url(Path::new("/var/lib/rssa"));
        assert_eq!(resolved, "surrealkv:///var/lib/rssa/db");
    }

    #[test]
    fn absolute_and_remote_database_urls_are_left_alone() {
        let mut cfg = Config::default();
        cfg.database.url = "surrealkv:///srv/rssa.db".into();
        assert_eq!(
            cfg.database_url(Path::new("/var/lib/rssa")),
            "surrealkv:///srv/rssa.db"
        );

        cfg.database.url = "ws://db.internal:8000".into();
        assert_eq!(
            cfg.database_url(Path::new("/var/lib/rssa")),
            "ws://db.internal:8000"
        );

        cfg.database.url = "memory".into();
        assert_eq!(cfg.database_url(Path::new("/var/lib/rssa")), "memory");
    }

    #[test]
    fn plugin_sections_keep_unknown_keys_for_the_plugin_to_read() {
        let cfg: Config = toml::from_str(
            r#"
            [downloaders.html]
            enabled = true
            article_selector = "article.post"
            "#,
        )
        .unwrap();
        let html = &cfg.downloaders["html"];
        assert!(html.enabled);
        assert_eq!(
            html.options["article_selector"].as_str(),
            Some("article.post")
        );
    }
}
