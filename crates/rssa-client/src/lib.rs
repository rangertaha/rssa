//! The rssa API client, shared by the CLI and the TUI.
//!
//! Both clients are thin: they hold no logic and never open the database. This
//! is the only code that knows the wire format, so the CLI and TUI can never
//! drift apart from each other.

use futures::Stream;
use rssa_core::bus::{Event, Metrics};
use rssa_core::model::{
    ClassifierStatus, Domain, Event as Collected, Mapping, MappingFilter, Object, Review, Run,
    Topic, TrainReport,
};
use rssa_core::plugin::{Health, PluginKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

/// Where the daemon is, in the order the CLI resolves it: `--server`, then
/// `$RSSA_SERVER`, then the default.
pub const DEFAULT_SERVER: &str = "http://127.0.0.1:8787";

/// How long any ordinary request may take.
///
/// Ordinary endpoints answer in milliseconds, so a long wait means something is
/// wrong rather than slow. The three whose duration is the DATA's rather than
/// the endpoint's each carry their own: [`IMPORT_TIMEOUT`], [`EXPORT_TIMEOUT`]
/// and [`JOB_WAIT_TIMEOUT`].
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an export may take.
///
/// The mirror of [`IMPORT_TIMEOUT`], and it was missing. `GET /api/v1/export`
/// serialises the whole selection into memory before sending a byte — the
/// module header in `api/portable.rs` claimed it streamed, which is why nobody
/// revisited this — so on a store with a few hundred thousand objects the
/// server is still building the body when the 30-second default fires. The
/// caller is then told the request timed out, and there is no way to take the
/// export at all: unlike a slow import, re-running does not help, because the
/// work is the same work.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How long the event stream may take to connect.
///
/// Short, because the TUI reconnects on a timer and a slow connect is
/// indistinguishable from a dead one at this scale.
const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the event stream may go without a byte before it is considered
/// dead.
///
/// The server sends a keep-alive comment every 15 seconds, so silence for four
/// times that means the peer is gone or something in between is buffering the
/// response. Ending the stream is what lets the TUI notice and reconnect; the
/// alternative is a connection that is alive at TCP level, silent for ever, and
/// indistinguishable from a quiet engine.
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// How long an import may take.
///
/// The one endpoint whose duration is a function of what the CALLER sent. Every
/// other request is a query the server answers in milliseconds, so 30 seconds
/// there means something is wrong; an import of two thousand sites is 3,500
/// records, each its own transaction against a store that fsyncs every commit,
/// and a minute or two is simply what that costs.
///
/// The 30-second default was worse than a slow import. The server keeps going —
/// the work commits — but the client has already given up, so THE REPORT IS
/// LOST: the caller never learns how many domains were created, which records
/// were skipped and why, or even whether it finished. It looks like a failure
/// and is not, and re-running is the natural response to that, which doubles
/// the wait for no change.
///
/// Bounded rather than absent because this is still a request-response call: a
/// wedged server should eventually say so rather than hanging a terminal for
/// ever.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How long a job run asked to `wait` may take.
///
/// The other endpoint whose duration is not the client's to predict: a fold
/// over every observation, or a deep crawl, runs for as long as there is work.
/// The 30-second default would end the request while the daemon carried on, and
/// the outcome the caller waited for would be lost to a timeout that had
/// nothing to do with whether the job succeeded.
///
/// Bounded, not absent, for the reason [`IMPORT_TIMEOUT`] is: a wedged server
/// should eventually say so rather than hang a terminal for ever. Anything
/// likely to outlast this should be started WITHOUT `wait` and read back from
/// `job_runs` — which is what the flag's absence is for.
const JOB_WAIT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The daemon is not running, or is not reachable at this address.
    #[error("cannot reach the rssa server at {server}: {source}\n\nIs it running? Start it with `rssa server`.")]
    Unreachable {
        server: String,
        #[source]
        source: reqwest::Error,
    },

    /// The server answered, with an error.
    /// The daemon answered nothing within the time allowed.
    ///
    /// Distinct from [`Unreachable`](Self::Unreachable) because the advice is
    /// the opposite. A timeout on a long job used to print "Is it running?
    /// Start it with `rssa server`" at someone whose daemon was running fine
    /// and had, in fact, completed the work.
    #[error("the rssa server at {server} did not answer within {seconds}s.\n\nIt is running — this request simply took longer than the client waits. Any work it had already done has been committed.")]
    Timeout { server: String, seconds: u64 },

    #[error("{message}")]
    Api { status: u16, message: String },

    #[error("unexpected response from the server: {0}")]
    Decode(String),

    #[error("{0}")]
    Other(String),
}

impl ClientError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, ClientError::Api { status: 404, .. })
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// The live event stream, boxed so it can be stored and reconnected.
pub type EventStream = std::pin::Pin<Box<dyn Stream<Item = Event> + Send>>;

/// A feed as the API presents it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feed {
    pub id: String,
    pub url: String,
    pub domain: String,
    pub parent: Option<String>,
    pub title: Option<String>,
    pub downloaders: Vec<String>,
    pub schedules: Vec<String>,
    pub enabled: bool,
    pub status: rssa_core::model::UriStatus,
    pub last_run: Option<chrono::DateTime<chrono::Utc>>,
    pub next_run: Option<chrono::DateTime<chrono::Utc>>,
    pub last_error: Option<String>,
    pub failure_count: u32,
    /// When a failing feed will next be tried. `None` unless it is in backoff.
    #[serde(default)]
    pub backoff_until: Option<chrono::DateTime<chrono::Utc>>,
    pub object_count: u64,
    /// How to pull fields out of this URI's documents. Usually empty.
    #[serde(default)]
    pub extract_rules: Vec<rssa_core::model::ExtractRule>,
    /// Per-plugin options for this feed. Defaulted so an older server that does
    /// not send it still deserializes.
    #[serde(default)]
    pub config: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateFeed {
    pub url: String,
    pub schedules: Vec<String>,
    pub downloaders: Vec<String>,
    pub parent: Option<String>,
    pub config: BTreeMap<String, toml::Value>,
    pub fetch_now: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateFeed {
    /// Replaces the whole rule tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract_rules: Option<Vec<rssa_core::model::ExtractRule>>,
    /// Replaces the whole config. An empty map clears it.
    ///
    /// `CreateFeed` had this and `UpdateFeed` did not, so the config a feed was
    /// created with could never be changed from the CLI, the TUI or MCP — only
    /// with `curl`, against an endpoint the documentation already described.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<BTreeMap<String, toml::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedules: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaders: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The feed's name. `Some(None)` sends an explicit `null`, which CLEARS
    /// the stored title and lets the publisher's be adopted again; `None`
    /// leaves it alone. A plain `Option<String>` could not say the difference,
    /// so a title could be set and never removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<Option<String>>,
}

/// A search hit: the object plus its BM25 score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    #[serde(flatten)]
    pub object: Object,
    pub score: f64,
}

/// A registered plugin, as `GET /api/v1/plugins` reports it.
///
/// An owned mirror of `rssa_core::plugin::PluginMeta`, whose `&'static str`
/// fields cannot be deserialized into.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginInfo {
    pub name: String,
    pub kind: PluginKind,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    /// What the running plugin says about itself.
    ///
    /// Defaulted rather than required so an older server that does not send it
    /// still deserializes — but present, because omitting it is how the server
    /// came to compute health that no client could see.
    #[serde(default = "health_ok")]
    pub health: Health,
}

fn health_ok() -> Health {
    Health::Ok
}

/// A runnable job, as `GET /api/v1/jobs` reports it.
///
/// An owned mirror of the server's `JobView` for the same reason
/// [`PluginInfo`] mirrors `PluginMeta`: the registry describes itself in
/// `&'static str`, which nothing can deserialize into, and this crate must not
/// depend on `rssa-server` — the client is what lets a CLI talk to a *remote*
/// daemon, so compiling the daemon in to read its types would defeat the point.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    pub description: String,
    /// What the job accepts. Empty for a job that takes no arguments.
    #[serde(default)]
    pub params: Vec<JobParamInfo>,
}

/// One argument a job accepts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobParamInfo {
    pub name: String,
    pub description: String,
    pub required: bool,
    /// The regex the value must match in full, when the job declares one. The
    /// server checks it before the job starts, so this is here to be *shown* —
    /// a caller told "`depth` does not match ^\d+$" after the fact learns the
    /// rule one failed run later than it could have.
    #[serde(default)]
    pub pattern: Option<String>,
}

/// What `POST /api/v1/jobs/{name}/run` answers.
///
/// `outcome` and `error` are both optional and both meaningful by their
/// absence: without `wait` the server returns as soon as the job is spawned, so
/// neither is known yet and `run` is the only thing worth printing. With `wait`
/// exactly one of them is set. Modelling this as `Result` here would throw away
/// the run id on the failure path, which is the one case where a caller most
/// wants it — the record is written before the job starts, so a failed run is
/// still inspectable through [`Client::job_runs`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRunResult {
    pub job: String,
    /// The `job_run` record's id, always present — see the type's doc comment.
    pub run: String,
    pub started: bool,
    #[serde(default)]
    pub outcome: Option<rssa_core::plugin::JobOutcome>,
    #[serde(default)]
    pub error: Option<String>,
}

/// One past invocation, as `GET /api/v1/jobs/{name}/runs` reports it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRunSummary {
    pub id: String,
    pub job: String,
    /// `running`, `ok` or `failed`. A string rather than an enum because the
    /// server owns the vocabulary: a status added there must not turn every
    /// older client's listing into a decode error for rows it could otherwise
    /// have printed verbatim.
    pub status: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// Absent while the run is still going.
    #[serde(default)]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// The job's structured report. Omitted by the server when empty, so this
    /// is defaulted rather than required.
    #[serde(default)]
    pub detail: BTreeMap<String, serde_json::Value>,
}

/// Filters for listing domains.
#[derive(Debug, Clone, Default)]
pub struct DomainQuery {
    /// A tag every returned domain must carry — `no-feed`, `country:gbr`.
    pub tag: Option<String>,
    /// A substring of the host.
    pub q: Option<String>,
    pub enabled: Option<bool>,
    /// Zero means every match.
    pub limit: usize,
    pub offset: usize,
}

/// Filters for listing objects.
#[derive(Debug, Clone, Default)]
pub struct ObjectQuery {
    /// Which entity type. `None` lists every kind, which is what a timeline
    /// wants; `Some("person")` is what a type-scoped view wants.
    pub kind: Option<String>,
    pub feed: Option<String>,
    pub topic: Option<String>,
    pub unread: bool,
    pub starred: bool,
    pub limit: usize,
    pub offset: usize,
}

/// The API client.
#[derive(Debug, Clone)]
pub struct Client {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
    /// A second client with **no** total timeout, for the event stream.
    ///
    /// reqwest's total timeout covers the response *body*, not just the
    /// headers, so the 30-second default would cut the stream at 30 seconds and
    /// a 24-hour override merely moved the guillotine. A stream that is meant
    /// to stay open needs a client that has no deadline; the read timeout still
    /// applies, and the server's 15-second keep-alive comment satisfies it.
    stream_http: reqwest::Client,
}

impl Client {
    /// Build a client for a server address.
    pub fn new(server: &str, token: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .map_err(|e| ClientError::Other(format!("building the HTTP client: {e}")))?;
        let stream_http = reqwest::Client::builder()
            // No TOTAL timeout — the stream is meant to stay open — but every
            // other bound still applies. reqwest defaults both of these to
            // `None`, so a client built bare has no deadline of any kind:
            // connecting to a host that drops SYNs would block for the
            // kernel's whole retry budget, and a peer that is alive but silent
            // would leave the stream pending for ever, which is the silent
            // death this client exists to avoid.
            .connect_timeout(STREAM_CONNECT_TIMEOUT)
            .read_timeout(STREAM_READ_TIMEOUT)
            .build()
            .map_err(|e| ClientError::Other(format!("building the stream client: {e}")))?;

        Ok(Client {
            base: server.trim_end_matches('/').to_string(),
            token,
            http,
            stream_http,
        })
    }

    /// Resolve the server address the way the CLI documents it: an explicit
    /// flag, then `$RSSA_SERVER`, then the default.
    pub fn resolve_server(explicit: Option<&str>) -> String {
        explicit
            .map(str::to_owned)
            .or_else(|| std::env::var("RSSA_SERVER").ok())
            .unwrap_or_else(|| DEFAULT_SERVER.to_string())
    }

    pub fn server(&self) -> &str {
        &self.base
    }

    /// Whether the daemon is up. Used by the TUI to show a connection state
    /// rather than an error dialog.
    pub async fn healthy(&self) -> bool {
        self.http
            .get(format!("{}/healthz", self.base))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }

    // ------------------------------------------------------------- feeds

    pub async fn feeds(&self) -> Result<Vec<Feed>> {
        self.get("/api/v1/feeds", &[]).await
    }

    pub async fn feeds_filtered(
        &self,
        domain: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
    ) -> Result<Vec<Feed>> {
        let mut params = Vec::new();
        if let Some(d) = domain {
            params.push(("domain", d.to_string()));
        }
        if let Some(s) = status {
            params.push(("status", s.to_string()));
        }
        if let Some(q) = q {
            params.push(("q", q.to_string()));
        }
        self.get("/api/v1/feeds", &params).await
    }

    pub async fn feed(&self, id_or_url: &str) -> Result<Feed> {
        self.get(&format!("/api/v1/feeds/{}", encode(id_or_url)), &[])
            .await
    }

    pub async fn create_feed(&self, request: &CreateFeed) -> Result<Feed> {
        self.post("/api/v1/feeds", request).await
    }

    pub async fn update_feed(&self, id_or_url: &str, request: &UpdateFeed) -> Result<Feed> {
        self.patch(&format!("/api/v1/feeds/{}", encode(id_or_url)), request)
            .await
    }

    pub async fn remove_feed(&self, id_or_url: &str) -> Result<()> {
        self.delete(&format!("/api/v1/feeds/{}", encode(id_or_url)))
            .await
    }

    /// Returns the server's answer, which names the run it queued.
    ///
    /// It used to be discarded, so `rssa feed fetch --json` printed prose and
    /// there was no way to learn the run id a fetch had started.
    pub async fn fetch_feed(&self, id_or_url: &str) -> Result<serde_json::Value> {
        self.post(&format!("/api/v1/feeds/{}/fetch", encode(id_or_url)), &())
            .await
    }

    pub async fn feed_runs(&self, id_or_url: &str, limit: usize) -> Result<Vec<Run>> {
        self.get(
            &format!("/api/v1/feeds/{}/runs", encode(id_or_url)),
            &[("limit", limit.to_string())],
        )
        .await
    }

    // ----------------------------------------------------------- domains

    pub async fn domains(&self) -> Result<Vec<Domain>> {
        self.domains_filtered(&DomainQuery::default()).await
    }

    /// Domains, narrowed by the server.
    ///
    /// A shipped installation knows about sixteen thousand sites, most with no
    /// feed yet, so the unfiltered list is not something to print — and not
    /// something to fetch in order to throw away either.
    pub async fn domains_filtered(&self, query: &DomainQuery) -> Result<Vec<Domain>> {
        let mut params = Vec::new();
        if let Some(tag) = &query.tag {
            params.push(("tag", tag.clone()));
        }
        if let Some(q) = &query.q {
            params.push(("q", q.clone()));
        }
        if let Some(enabled) = query.enabled {
            params.push(("enabled", enabled.to_string()));
        }
        if query.limit > 0 {
            params.push(("limit", query.limit.to_string()));
        }
        if query.offset > 0 {
            params.push(("offset", query.offset.to_string()));
        }
        self.get("/api/v1/domains", &params).await
    }

    /// Switch a domain and every feed beneath it on or off.
    ///
    /// The returned record is the updated one, so a caller can show what it
    /// now says rather than what it said before the call.
    pub async fn set_domain_enabled(&self, id_or_host: &str, enabled: bool) -> Result<Domain> {
        self.patch(
            &format!("/api/v1/domains/{}", encode(id_or_host)),
            &serde_json::json!({ "enabled": enabled }),
        )
        .await
    }

    pub async fn scan(&self, host: &str, schedules: &[String]) -> Result<serde_json::Value> {
        self.post(
            &format!("/api/v1/domains/{}/scan", encode(host)),
            &serde_json::json!({ "schedules": schedules }),
        )
        .await
    }

    /// Delete a domain and every feed beneath it.
    ///
    /// The server reports how many feeds went with it, but there is nothing a
    /// caller can do with that after the fact — the count worth showing is the
    /// one shown *before* confirming — so the body is discarded, exactly as
    /// [`Client::remove_feed`] discards its own.
    pub async fn remove_domain(&self, id_or_host: &str) -> Result<()> {
        self.delete(&format!("/api/v1/domains/{}", encode(id_or_host)))
            .await
    }

    // ----------------------------------------------------------- objects

    pub async fn objects(&self, query: &ObjectQuery) -> Result<Vec<Object>> {
        let mut params = Vec::new();
        if let Some(k) = &query.kind {
            params.push(("kind", k.clone()));
        }
        if let Some(f) = &query.feed {
            params.push(("feed", f.clone()));
        }
        if let Some(t) = &query.topic {
            params.push(("topic", t.clone()));
        }
        if query.unread {
            params.push(("unread", "true".into()));
        }
        if query.starred {
            params.push(("starred", "true".into()));
        }
        if query.limit > 0 {
            params.push(("limit", query.limit.to_string()));
        }
        if query.offset > 0 {
            params.push(("offset", query.offset.to_string()));
        }
        self.get("/api/v1/objects", &params).await
    }

    /// One object by id.
    ///
    /// [`Client::objects`] filters but cannot address, so anything that starts
    /// from an id — `rssa object show`, following an id printed by a list —
    /// needs this rather than a list call it would have to search.
    pub async fn object(&self, id: &str) -> Result<Object> {
        self.get(&format!("/api/v1/objects/{}", encode(id)), &[])
            .await
    }

    pub async fn set_object_flags(
        &self,
        id: &str,
        read: Option<bool>,
        starred: Option<bool>,
    ) -> Result<Object> {
        self.patch(
            &format!("/api/v1/objects/{}", encode(id)),
            &serde_json::json!({ "read": read, "starred": starred }),
        )
        .await
    }

    pub async fn search(
        &self,
        query: &str,
        topics: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let mut params = vec![("q", query.to_string())];
        if let Some(t) = topics {
            params.push(("topic", t.to_string()));
        }
        if limit > 0 {
            params.push(("limit", limit.to_string()));
        }
        self.get("/api/v1/search", &params).await
    }

    // ------------------------------------------------------------ topics

    pub async fn topics(&self) -> Result<Vec<Topic>> {
        self.get("/api/v1/topics", &[]).await
    }

    pub async fn create_topic(&self, name: &str, description: Option<&str>) -> Result<Topic> {
        self.post(
            "/api/v1/topics",
            &serde_json::json!({ "name": name, "description": description }),
        )
        .await
    }

    /// Set or clear a topic's description. `None` clears it.
    pub async fn describe_topic(&self, name: &str, description: Option<&str>) -> Result<Topic> {
        self.patch(
            &format!("/api/v1/topics/{}", encode(name)),
            &serde_json::json!({ "description": description }),
        )
        .await
    }

    pub async fn rename_topic(&self, from: &str, to: &str) -> Result<Topic> {
        self.post(
            &format!("/api/v1/topics/{}/rename", encode(from)),
            &serde_json::json!({ "name": to }),
        )
        .await
    }

    /// Put a topic on an object.
    ///
    /// Idempotent: tagging an object that already carries the topic changes
    /// nothing and is not an error.
    pub async fn tag_object(&self, object: &str, topic: &str) -> Result<()> {
        let _: serde_json::Value = self
            .post(
                &format!(
                    "/api/v1/objects/{}/topics/{}",
                    encode(object),
                    encode(topic)
                ),
                &(),
            )
            .await?;
        Ok(())
    }

    /// Take a topic off an object. Also idempotent.
    pub async fn untag_object(&self, object: &str, topic: &str) -> Result<()> {
        self.delete(&format!(
            "/api/v1/objects/{}/topics/{}",
            encode(object),
            encode(topic)
        ))
        .await
    }

    pub async fn remove_topic(&self, name: &str) -> Result<()> {
        self.delete(&format!("/api/v1/topics/{}", encode(name)))
            .await
    }

    // ---------------------------------------------------------- events

    /// What crawls collected, as the feeds said it, most recent first.
    ///
    /// `collected`, not `events`: that name is the live event stream.
    pub async fn collected(
        &self,
        feed: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Collected>> {
        let mut params = Vec::new();
        if let Some(f) = feed {
            params.push(("feed", f.to_string()));
        }
        if limit > 0 {
            params.push(("limit", limit.to_string()));
        }
        if offset > 0 {
            params.push(("offset", offset.to_string()));
        }
        self.get("/api/v1/event", &params).await
    }

    // ---------------------------------------------------- classification

    /// The review queue: values items carried and what the classifier made
    /// of them, filtered by `status`, `decision` and `property`.
    pub async fn mappings(&self, filter: &MappingFilter) -> Result<Vec<Mapping>> {
        let mut params = Vec::new();
        if let Some(s) = &filter.status {
            params.push(("status", s.clone()));
        }
        if let Some(d) = filter.decision {
            params.push(("decision", d.as_str().to_string()));
        }
        if let Some(p) = &filter.property {
            params.push(("property", p.clone()));
        }
        if filter.limit > 0 {
            params.push(("limit", filter.limit.to_string()));
        }
        if filter.offset > 0 {
            params.push(("offset", filter.offset.to_string()));
        }
        self.get("/api/v1/mappings", &params).await
    }

    pub async fn mapping(&self, id: &str) -> Result<Mapping> {
        self.get(&format!("/api/v1/mappings/{}", encode(id)), &[])
            .await
    }

    /// Record a verdict on a mapping and apply it.
    pub async fn review_mapping(&self, id: &str, review: &Review) -> Result<Mapping> {
        self.post(&format!("/api/v1/mappings/{}/review", encode(id)), review)
            .await
    }

    pub async fn classifier(&self) -> Result<ClassifierStatus> {
        self.get("/api/v1/classifier", &[]).await
    }

    pub async fn train_classifier(&self) -> Result<TrainReport> {
        self.post("/api/v1/classifier/train", &serde_json::json!({}))
            .await
    }

    /// Re-embed everything not in the current embedder's space. Waits.
    pub async fn reindex_classifier(&self) -> Result<serde_json::Value> {
        self.post("/api/v1/classifier/reindex", &serde_json::json!({}))
            .await
    }

    // -------------------------------------------------------------- jobs

    /// Every job this server can run, with the arguments each accepts.
    pub async fn jobs(&self) -> Result<Vec<Job>> {
        self.get("/api/v1/jobs", &[]).await
    }

    /// Ask the daemon to run a job.
    ///
    /// `wait` decides what comes back. Without it the server spawns the work
    /// and answers immediately, so the result carries only the run id; with it
    /// the request is held open until the job finishes and the outcome — or the
    /// failure — is in the response. Only the second can print a summary, and
    /// only the first is safe for a job that might take minutes.
    ///
    /// Unknown or malformed arguments are refused by the server *before* the
    /// job starts, and surface here as [`ClientError::Api`] carrying the
    /// message it wrote. They are deliberately not pre-validated here: this
    /// client cannot see the running registry, so a copy of the rules would
    /// drift and start rejecting arguments the server would have accepted.
    pub async fn run_job(
        &self,
        name: &str,
        args: &BTreeMap<String, String>,
        wait: bool,
    ) -> Result<JobRunResult> {
        let request = self
            .http
            .post(format!("{}/api/v1/jobs/{}/run", self.base, encode(name)))
            .json(&serde_json::json!({ "args": args, "wait": wait }));

        // A waiting run holds the request open for as long as the job takes,
        // which is exactly the shape of the problem `IMPORT_TIMEOUT` documents:
        // at 30 seconds the client gives up while the daemon carries on, so the
        // work still happens and the SUMMARY IS LOST — the one thing `--wait`
        // was asked for. The run id survives in `job_runs` either way, but a
        // caller who waited deserves the answer rather than a lookup.
        let applied = if wait {
            JOB_WAIT_TIMEOUT
        } else {
            DEFAULT_TIMEOUT
        };
        self.send_with_timeout(request.timeout(applied), applied)
            .await
    }

    /// Recent invocations of a job, newest first.
    pub async fn job_runs(&self, name: &str) -> Result<Vec<JobRunSummary>> {
        self.get(&format!("/api/v1/jobs/{}/runs", encode(name)), &[])
            .await
    }

    // ------------------------------------------------------- introspection

    pub async fn plugins(&self) -> Result<Vec<PluginInfo>> {
        self.get("/api/v1/plugins", &[]).await
    }

    pub async fn stats(&self) -> Result<Metrics> {
        self.get("/api/v1/stats", &[]).await
    }

    /// The portable export, as JSON Lines.
    ///
    /// Handed back as a `String` rather than parsed: the caller is usually
    /// writing it to a file or to stdout, and re-serialising records it has no
    /// reason to inspect would only be a chance to change them.
    pub async fn export(&self, objects: bool, links: bool) -> Result<String> {
        // A per-request override, which reqwest lets take precedence over the
        // client's own. See `EXPORT_TIMEOUT`.
        let request = self
            .http
            .get(format!(
                "{}/api/v1/export?objects={objects}&links={links}",
                self.base
            ))
            .timeout(EXPORT_TIMEOUT);
        self.send_text_with_timeout(request, EXPORT_TIMEOUT).await
    }

    /// Apply an export. Returns what changed.
    pub async fn import(&self, jsonl: &str) -> Result<rssa_core::portable::ImportReport> {
        // The ordinary client with a per-request override, which reqwest lets
        // take precedence over the client's own. NOT `stream_http`: that one
        // has a 60-second READ timeout, and an import sends nothing back until
        // it has finished — so it would fail at 60 seconds for the same reason
        // and with a less honest message. See `IMPORT_TIMEOUT`.
        let request = self
            .http
            .post(format!("{}/api/v1/import", self.base))
            .header("content-type", "application/x-ndjson")
            .timeout(IMPORT_TIMEOUT)
            .body(jsonl.to_string());
        self.send_with_timeout(request, IMPORT_TIMEOUT).await
    }

    /// Subscribe to the live event stream. This is what drives the TUI.
    ///
    /// Boxed rather than `impl Stream` so the caller can hold it in a struct
    /// field and reconnect on a background task — which the TUI has to do,
    /// because opening this inline in its event loop froze the terminal for the
    /// whole connect timeout.
    pub async fn events(&self) -> Result<EventStream> {
        use futures::StreamExt;

        // `stream_http`, which has no total timeout — see the field. A 24-hour
        // one was tried and is not the same thing: reqwest's total timeout
        // covers the body, so it ended the stream after a day, silently, and
        // the TUI went quiet for the rest of the session.
        let mut request = self.stream_http.get(format!("{}/api/v1/events", self.base));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }

        let response = request
            .send()
            .await
            .map_err(|e| self.transport_error(e, None))?;

        if !response.status().is_success() {
            return Err(ClientError::Api {
                status: response.status().as_u16(),
                message: format!("subscribing to events failed: {}", response.status()),
            });
        }

        // Minimal SSE framing: accumulate bytes, split on the blank line that
        // terminates an event, and decode the `data:` payload.
        //
        // **A transport error ENDS the stream.** It used to be discarded — `if
        // let Ok(bytes) = chunk` inside a `flat_map` — which is wrong twice
        // over. The stream then never returned `None`, so the caller could not
        // tell a dead connection from a quiet one and never reconnected; and
        // once a read timeout fires, reqwest returns that same error on **every
        // subsequent poll** (its timer is spent and is never reset on the error
        // path), so `flat_map` yielded an empty inner stream, immediately polled
        // the outer one again, got the error again, and span inside a single
        // `poll_next` — a pegged core, and because this arm is `biased` ahead of
        // the frame timer, a TUI stuck on its last painted frame for the rest of
        // the session. Quietly hanging was better than that.
        //
        // Ending on the first error is what the reconnect above is for.
        let stream = futures::stream::unfold(
            (response.bytes_stream(), Vec::new(), VecDeque::new()),
            move |(mut body, mut buffer, mut ready): (_, Vec<u8>, VecDeque<Event>)| async move {
                loop {
                    if let Some(event) = ready.pop_front() {
                        return Some((event, (body, buffer, ready)));
                    }
                    match body.next().await {
                        Some(Ok(bytes)) => {
                            buffer.extend_from_slice(&bytes);
                            while let Some((at, len)) = find_separator(&buffer) {
                                let frame: Vec<u8> = buffer.drain(..at + len).collect();
                                if let Some(event) = parse_sse_frame(&frame[..at]) {
                                    ready.push_back(event);
                                }
                            }
                        }
                        // The connection is done, however it ended.
                        Some(Err(_)) | None => return None,
                    }
                }
            },
        );

        Ok(Box::pin(stream))
    }

    // ------------------------------------------------------------- plumbing

    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T> {
        let mut request = self.http.get(format!("{}{path}", self.base));
        if !params.is_empty() {
            request = request.query(params);
        }
        self.send(request).await
    }

    async fn post<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.send(self.http.post(format!("{}{path}", self.base)).json(body))
            .await
    }

    async fn patch<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.send(self.http.patch(format!("{}{path}", self.base)).json(body))
            .await
    }

    async fn delete(&self, path: &str) -> Result<()> {
        let _: serde_json::Value = self
            .send(self.http.delete(format!("{}{path}", self.base)))
            .await?;
        Ok(())
    }

    fn transport_error(&self, e: reqwest::Error, applied: Option<Duration>) -> ClientError {
        if e.is_timeout() {
            if let Some(applied) = applied {
                return ClientError::Timeout {
                    server: self.base.clone(),
                    seconds: applied.as_secs(),
                };
            }
        }
        ClientError::Unreachable {
            server: self.base.clone(),
            source: e,
        }
    }

    async fn send<T: for<'de> Deserialize<'de>>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        self.send_with_timeout(request, DEFAULT_TIMEOUT).await
    }

    /// The one send: auth header, transport error, HTTP status, body as text.
    ///
    /// Used directly by an endpoint whose response is not JSON — the export is
    /// JSON Lines, a stream of documents rather than one — and underneath
    /// [`Self::send_with_timeout`], which adds the decode.
    ///
    /// # Why everything goes through here
    ///
    /// This and the JSON variant were two copies that differed only in the
    /// final decode — and `send_text`'s own doc comment warned that "a second
    /// copy of 'read the server's `{"error": ...}`' is a second copy that will
    /// eventually say something different". It already had: `send_text` named
    /// `DEFAULT_TIMEOUT` in its transport error whatever timeout the request
    /// actually carried, so an export that overran a 15-minute budget reported
    /// having waited 30 seconds.
    ///
    /// Adding a THIRD copy for the export's timeout is what prompted collapsing
    /// them instead.
    async fn send_text_with_timeout(
        &self,
        mut request: reqwest::RequestBuilder,
        applied_timeout: Duration,
    ) -> Result<String> {
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }

        let response = request
            .send()
            .await
            .map_err(|e| self.transport_error(e, Some(applied_timeout)))?;

        let status = response.status();
        let body = response.text().await.unwrap_or_default();

        if !status.is_success() {
            // The server sends `{"error": "..."}`; show that rather than a
            // status code, since it is written for the user.
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
                .unwrap_or_else(|| format!("server returned {status}"));
            return Err(ClientError::Api {
                status: status.as_u16(),
                message,
            });
        }
        Ok(body)
    }

    async fn send_with_timeout<T: for<'de> Deserialize<'de>>(
        &self,
        request: reqwest::RequestBuilder,
        applied_timeout: Duration,
    ) -> Result<T> {
        let body = self
            .send_text_with_timeout(request, applied_timeout)
            .await?;
        serde_json::from_str(&body).map_err(|e| ClientError::Decode(format!("{e}: {body}")))
    }
}

fn encode(segment: &str) -> String {
    // A feed is addressed by URL, so its slashes and colons must not be read as
    // path structure.
    segment
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Find the blank line that ends an SSE frame, returning its offset and length.
/// The **earliest** frame separator in the buffer, and its length.
///
/// Earliest of either kind, which is not what "look for CRLF first, then LF"
/// does: a `\r\n\r\n` late in the buffer used to win over a `\n\n` early in
/// it, so `data: {A}\n\ndata: {B}\r\n\r\n` was drained as one frame. Both
/// `data:` lines were then concatenated into `{A}\n{B}`, which is not JSON, and
/// *both* events were lost rather than one.
///
/// rssa's own server emits `\n` only, so this cannot fire against it today —
/// but a client that decides which separator to honour by preference rather
/// than by position is wrong in a way that waits for an intermediary to
/// normalise line endings.
fn find_separator(buffer: &[u8]) -> Option<(usize, usize)> {
    let crlf = buffer.windows(4).position(|w| w == b"\r\n\r\n");
    let lf = buffer.windows(2).position(|w| w == b"\n\n");

    match (crlf, lf) {
        // A `\r\n\r\n` contains a `\n` at its second byte, so an LF scan
        // finds nothing inside it — the two positions are never the same frame.
        (Some(c), Some(l)) if c < l => Some((c, 4)),
        (_, Some(l)) => Some((l, 2)),
        (Some(c), None) => Some((c, 4)),
        (None, None) => None,
    }
}

fn parse_sse_frame(frame: &[u8]) -> Option<Event> {
    let text = std::str::from_utf8(frame).ok()?;
    let mut data = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        }
    }
    if data.is_empty() {
        return None;
    }
    serde_json::from_str(&data).ok()
}
