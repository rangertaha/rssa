//! The rssa API client, shared by the CLI and the TUI.
//!
//! Both clients are thin: they hold no logic and never open the database. This
//! is the only code that knows the wire format, so the CLI and TUI can never
//! drift apart from each other.

use futures::Stream;
use rssa_core::bus::{Event, Metrics};
use rssa_core::model::{Domain, Item, Run, Topic, TopicRule};
use rssa_core::plugin::{Health, PluginKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// Where the daemon is, in the order the CLI resolves it: `--server`, then
/// `$RSSA_SERVER`, then the default.
pub const DEFAULT_SERVER: &str = "http://127.0.0.1:8787";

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedules: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaders: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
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
/// What a retag visited and changed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetagReport {
    pub scanned: u64,
    pub tagged: u64,
    pub topics: Vec<String>,
}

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
}

impl Client {
    /// Build a client for a server address.
    pub fn new(server: &str, token: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| ClientError::Other(format!("building the HTTP client: {e}")))?;

        Ok(Client {
            base: server.trim_end_matches('/').to_string(),
            token,
            http,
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

    pub async fn fetch_feed(&self, id_or_url: &str) -> Result<()> {
        let _: serde_json::Value = self
            .post(&format!("/api/v1/feeds/{}/fetch", encode(id_or_url)), &())
            .await?;
        Ok(())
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

    pub async fn create_topic(&self, name: &str, rules: Vec<TopicRule>) -> Result<Topic> {
        self.post(
            "/api/v1/topics",
            &serde_json::json!({ "name": name, "rules": rules }),
        )
        .await
    }

    pub async fn update_topic(&self, name: &str, rules: Vec<TopicRule>) -> Result<Topic> {
        self.patch(
            &format!("/api/v1/topics/{}", encode(name)),
            &serde_json::json!({ "rules": rules }),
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

    /// Apply topic rules to items already stored.
    ///
    /// An empty `topics` applies every topic's rules in one pass.
    pub async fn retag(&self, topics: &[String]) -> Result<RetagReport> {
        self.post(
            "/api/v1/items/retag",
            &serde_json::json!({ "topics": topics }),
        )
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
    pub async fn events(&self) -> Result<impl Stream<Item = Event> + Unpin> {
        use futures::StreamExt;

        let mut request = self.http.get(format!("{}/api/v1/events", self.base));
        // No timeout: this stream is meant to stay open.
        request = request.timeout(Duration::from_secs(60 * 60 * 24));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }

        let response = request.send().await.map_err(|e| ClientError::Unreachable {
            server: self.base.clone(),
            source: e,
        })?;

        if !response.status().is_success() {
            return Err(ClientError::Api {
                status: response.status().as_u16(),
                message: format!("subscribing to events failed: {}", response.status()),
            });
        }

        // Minimal SSE framing: accumulate bytes, split on the blank line that
        // terminates an event, and decode the `data:` payload.
        let mut buffer = Vec::new();
        let stream = response.bytes_stream().flat_map(move |chunk| {
            let mut events = Vec::new();
            if let Ok(bytes) = chunk {
                buffer.extend_from_slice(&bytes);
                while let Some(pos) = find_separator(&buffer) {
                    let frame = buffer.drain(..pos.0 + pos.1).collect::<Vec<u8>>();
                    let frame = &frame[..frame.len() - pos.1];
                    if let Some(event) = parse_sse_frame(frame) {
                        events.push(event);
                    }
                }
            }
            futures::stream::iter(events)
        });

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

    async fn send<T: for<'de> Deserialize<'de>>(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<T> {
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }

        let response = request.send().await.map_err(|e| ClientError::Unreachable {
            server: self.base.clone(),
            source: e,
        })?;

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
fn find_separator(buffer: &[u8]) -> Option<(usize, usize)> {
    if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((i, 4));
    }
    buffer.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2))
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
