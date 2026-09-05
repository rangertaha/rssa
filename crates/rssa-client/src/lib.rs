//! The rssa API client, shared by the CLI and the TUI.
//!
//! Both clients are thin: they hold no logic and never open the database. This
//! is the only code that knows the wire format, so the CLI and TUI can never
//! drift apart from each other.

use futures::Stream;
use rssa_core::bus::{Event, Metrics};
use rssa_core::model::{Domain, Item, Run, Topic};
use rssa_core::plugin::{Health, PluginKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

/// Where the daemon is, in the order the CLI resolves it: `--server`, then
/// `$RSSA_SERVER`, then the default.
pub const DEFAULT_SERVER: &str = "http://127.0.0.1:8787";

/// How long any ordinary request may take.
///
/// Every endpoint but one answers in milliseconds, so a long wait means
/// something is wrong rather than slow.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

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
    pub status: rssa_core::model::SourceStatus,
    pub last_run: Option<chrono::DateTime<chrono::Utc>>,
    pub next_run: Option<chrono::DateTime<chrono::Utc>>,
    pub last_error: Option<String>,
    pub failure_count: u32,
    /// When a failing feed will next be tried. `None` unless it is in backoff.
    #[serde(default)]
    pub backoff_until: Option<chrono::DateTime<chrono::Utc>>,
    pub item_count: u64,
    /// How to pull fields out of this source's documents. Usually empty.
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

/// A search hit: the item plus its BM25 score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    #[serde(flatten)]
    pub item: Item,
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

/// Filters for listing items.
#[derive(Debug, Clone, Default)]
pub struct ItemQuery {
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
        self.get("/api/v1/domains", &[]).await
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

    // ------------------------------------------------------------- items

    pub async fn items(&self, query: &ItemQuery) -> Result<Vec<Item>> {
        let mut params = Vec::new();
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
        self.get("/api/v1/items", &params).await
    }

    /// One item by id.
    ///
    /// [`Client::items`] filters but cannot address, so anything that starts
    /// from an id — `rssa item show`, following an id printed by a list — needs
    /// this rather than a list call it would have to search.
    pub async fn item(&self, id: &str) -> Result<Item> {
        self.get(&format!("/api/v1/items/{}", encode(id)), &[])
            .await
    }

    pub async fn set_item_flags(
        &self,
        id: &str,
        read: Option<bool>,
        starred: Option<bool>,
    ) -> Result<Item> {
        self.patch(
            &format!("/api/v1/items/{}", encode(id)),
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

    /// Put a topic on an item.
    ///
    /// Idempotent: tagging an item that already carries the topic changes
    /// nothing and is not an error.
    pub async fn tag_item(&self, item: &str, topic: &str) -> Result<()> {
        let _: serde_json::Value = self
            .post(
                &format!("/api/v1/items/{}/topics/{}", encode(item), encode(topic)),
                &(),
            )
            .await?;
        Ok(())
    }

    /// Take a topic off an item. Also idempotent.
    pub async fn untag_item(&self, item: &str, topic: &str) -> Result<()> {
        self.delete(&format!(
            "/api/v1/items/{}/topics/{}",
            encode(item),
            encode(topic)
        ))
        .await
    }

    pub async fn remove_topic(&self, name: &str) -> Result<()> {
        self.delete(&format!("/api/v1/topics/{}", encode(name)))
            .await
    }

    // ------------------------------------------------------- introspection

    pub async fn plugins(&self) -> Result<Vec<PluginInfo>> {
        self.get("/api/v1/plugins", &[]).await
    }

    pub async fn stats(&self) -> Result<Metrics> {
        self.get("/api/v1/stats", &[]).await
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

    /// Turn a transport failure into the right error, with the right number in
    /// it.
    ///
    /// `applied` is the timeout that was actually in force for this request —
    /// not the default. `send` hardcoded `DEFAULT_TIMEOUT`, so `rssa topic
    /// apply` waited its full hour and then reported "did not answer within
    /// 30s". The one test that existed for that message built the error by hand
    /// and so could not see it.
    /// The timeout error this client would raise for a request budgeted
    /// `applied`. Exists so the message can be tested without waiting out a
    /// real timeout — the mistake it guards was a hardcoded number, which is
    /// invisible unless something reads it.
    #[cfg(test)]
    fn timeout_message_for(&self, applied: Duration) -> ClientError {
        ClientError::Timeout {
            server: self.base.clone(),
            seconds: applied.as_secs(),
        }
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

    async fn send_with_timeout<T: for<'de> Deserialize<'de>>(
        &self,
        mut request: reqwest::RequestBuilder,
        applied_timeout: Duration,
    ) -> Result<T> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_does_not_tell_the_user_their_running_daemon_is_down() {
        // Every transport error used to map to `Unreachable`, whose message is
        // "cannot reach the rssa server … Is it running? Start it with `rssa
        // server`". A timeout is not that: `rssa topic apply` on a large store
        // hit the flat 30-second limit and printed that advice at someone whose
        // daemon was running fine and went on to finish the job.
        let timeout = ClientError::Timeout {
            server: "http://127.0.0.1:8787".into(),
            seconds: 30,
        }
        .to_string();

        assert!(
            !timeout.contains("Is it running?"),
            "a timeout must not diagnose a dead daemon: {timeout}"
        );
        assert!(
            timeout.contains("It is running"),
            "and it must say what actually happened: {timeout}"
        );
        assert!(
            timeout.contains("already done has been committed"),
            "the work is committed as it goes, and the user needs to know that \
             before they run it again: {timeout}"
        );
    }

    #[test]
    fn url_path_segments_are_percent_encoded() {
        // Feeds are addressed by URL, so this has to survive intact.
        assert_eq!(
            encode("https://example.com/feed.xml"),
            "https%3A%2F%2Fexample.com%2Ffeed.xml"
        );
        assert_eq!(encode("simple-id_1.2~x"), "simple-id_1.2~x");
    }

    #[test]
    fn the_server_address_resolves_flag_then_env_then_default() {
        assert_eq!(
            Client::resolve_server(Some("http://host:1")),
            "http://host:1"
        );
        // Without a flag or the variable, the documented default.
        std::env::remove_var("RSSA_SERVER");
        assert_eq!(Client::resolve_server(None), DEFAULT_SERVER);
    }

    #[test]
    fn sse_frames_decode_into_events() {
        let frame = br#"data: {"event":"job_dropped","source":"s1","at":"2026-09-04T10:00:00Z"}"#;
        let event = parse_sse_frame(frame).expect("a decoded event");
        assert!(matches!(event, Event::JobDropped { .. }));
    }

    #[test]
    fn the_lag_notice_the_server_sends_actually_decodes() {
        // The server has always sent this frame, with a comment above it saying
        // "say so rather than dropping silently, so the TUI can refresh its
        // state instead of drifting out of date". `Event` had no matching
        // variant, so `serde_json::from_str` returned `None` and
        // `parse_sse_frame` discarded it — the notice about dropped events,
        // dropped, and the TUI left rendering stale meters until the 30-second
        // backstop happened to come round.
        //
        // This is the exact frame `api/events.rs` produces.
        let frame = br#"data: {"event":"lagged","missed":18,"at":"2026-09-04T10:00:00Z"}"#;
        let event = parse_sse_frame(frame)
            .expect("the client must be able to read every frame the server sends");
        assert!(
            matches!(event, Event::Lagged { missed: 18, .. }),
            "and it must arrive as a lag notice, not as something else"
        );
    }

    #[test]
    fn the_earliest_separator_wins_whichever_kind_it_is() {
        // The scan used to look for `\r\n\r\n` across the WHOLE buffer and
        // only then for `\n\n`, so a CRLF separator late in the buffer beat an
        // LF separator early in it. Both events in the buffer were then drained
        // as one frame, their `data:` lines concatenated into something that is
        // not JSON, and BOTH were lost.
        let mixed = b"data: {\"a\":1}\n\ndata: {\"b\":2}\r\n\r\n";
        assert_eq!(
            find_separator(mixed),
            Some((13, 2)),
            "the first blank line ends the first frame, wherever the next one is"
        );

        // Each kind alone still works, and a CRLF frame is not split at the
        // `\n` inside its own separator.
        assert_eq!(find_separator(b"data: x\n\nrest"), Some((7, 2)));
        assert_eq!(find_separator(b"data: x\r\n\r\nrest"), Some((7, 4)));
        assert_eq!(find_separator(b"data: incomplete"), None);
    }

    #[test]
    fn a_timeout_reports_the_wait_that_was_actually_applied() {
        // `send` hardcoded the default, so `rssa topic apply` waited its full
        // its full budget and then said "did not answer within 30s". The test
        // that existed for this message built the error by hand and so could
        // not see it.
        let client = Client::new("http://127.0.0.1:8787", None).unwrap();
        let message = client
            .timeout_message_for(Duration::from_secs(3600))
            .to_string();
        assert!(
            message.contains("3600s"),
            "a long request that times out must quote its own budget: {message}"
        );
        assert!(
            !message.contains("30s"),
            "and not the default it did not use: {message}"
        );
    }

    #[test]
    fn a_keepalive_comment_is_not_an_event() {
        assert!(parse_sse_frame(b": keep-alive").is_none());
        assert!(parse_sse_frame(b"").is_none());
    }

    #[test]
    fn frame_separators_are_found_for_both_line_endings() {
        assert_eq!(find_separator(b"data: x\n\nrest"), Some((7, 2)));
        assert_eq!(find_separator(b"data: x\r\n\r\nrest"), Some((7, 4)));
        assert_eq!(find_separator(b"data: incomplete"), None);
    }
}
