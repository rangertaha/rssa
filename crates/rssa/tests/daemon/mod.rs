// Each integration test binary compiles this module separately, so whichever
// half it does not use looks dead to that binary — `cli_end_to_end` never
// speaks MCP and `mcp_end_to_end` runs few CLI verbs.
#![allow(dead_code)]

//! A real `rssa server` process, for tests that drive the real client.
//!
//! # Why a subprocess
//!
//! Everything else in this workspace tests the daemon in-process:
//! `rssa-server`'s e2e suite calls `Server::bind` directly and talks to it with
//! the typed client. That covers the engine and the API thoroughly and leaves
//! two things completely uncovered — the parts a user actually invokes.
//!
//! - **`main.rs`'s `serve`**: resolving the config, creating the data
//!   directory, initialising logging, binding, printing the address. Nothing
//!   exercised it, which is how `rssa server --check` came to exit 0 for a
//!   configuration the daemon then refused to start on.
//! - **The client binaries end to end**: `rssa feed create` and the MCP tools
//!   are argument parsing, an HTTP call, and rendering — three layers whose
//!   seams have produced defect after defect (verbs that ignored `--json`, an
//!   empty list that told a user with fifty thousand items to create their
//!   first feed, an MCP tool that wiped a rule set on an empty array). Every
//!   one of those was found by reading the code, because no test ran the
//!   binary.
//!
//! So these tests spawn the daemon the way a user does, on a port the kernel
//! picks, and drive it with the same binary a user types.
//!
//! # The config
//!
//! Written to a temp directory with an **absolute** `surrealkv://` URL. That
//! matters: a config file in neither `/etc/rssa` nor the user's config
//! directory gets the system data directory, and a relative `db` would resolve
//! against `/var/lib/rssa`, which a test (or any non-root user) cannot write.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub struct Daemon {
    /// `host:port` the daemon actually bound.
    pub addr: String,
    dir: PathBuf,
    child: Child,
}

impl Daemon {
    /// Start `rssa server` on an ephemeral port and wait until it says so.
    pub fn start() -> Daemon {
        Self::build("", "")
    }

    /// Start it with a bearer token configured.
    ///
    /// Separate from [`with_config`](Self::with_config) because the token lives
    /// inside `[server]`, which the generated config already opens — appending
    /// a second `[server]` table is a TOML error, and the daemon's message for
    /// that is about loading the configuration rather than about the test.
    pub fn with_token(token: &str) -> Daemon {
        Self::build(&format!("token = \"{token}\"\n"), "")
    }

    /// Start it with `extra` appended to the generated config file.
    pub fn with_config(extra: &str) -> Daemon {
        Self::build("", extra)
    }

    fn build(server_keys: &str, extra: &str) -> Daemon {
        let dir = std::env::temp_dir().join(format!(
            "rssa-e2e-{}-{}",
            std::process::id(),
            // Distinct per daemon, so two tests running at once do not share a
            // database or a config.
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("a clock after 1970")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("a temp directory");

        let config_file = dir.join("config.toml");
        std::fs::write(
            &config_file,
            format!(
                "[server]\nlisten = \"127.0.0.1:0\"\n{server_keys}\n\
                 [database]\nurl = \"surrealkv://{}/db\"\n\n{extra}",
                dir.display()
            ),
        )
        .expect("writing the config");

        Self::spawn(dir, config_file)
    }

    fn spawn(dir: PathBuf, config_file: PathBuf) -> Daemon {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rssa"))
            .arg("server")
            .arg("--config")
            .arg(&config_file)
            .env("RSSA_LOG", "warn")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the rssa binary should start");

        // The bound address is printed once the listener is up. Read it on a
        // thread so a daemon that never starts fails the test with a message
        // rather than hanging it.
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(addr) = line.rsplit("http://").next() {
                    if line.contains("rssa listening on") {
                        let _ = tx.send(addr.trim().to_string());
                        break;
                    }
                }
            }
        });

        let addr = match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(addr) => addr,
            Err(_) => {
                let _ = child.kill();
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    use std::io::Read;
                    let _ = err.read_to_string(&mut stderr);
                }
                panic!("the daemon never reported a listening address:\n{stderr}");
            }
        };

        Daemon { addr, dir, child }
    }

    /// Run the `rssa` binary against this daemon.
    pub fn cli(&self, args: &[&str]) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_rssa"))
            .args(args)
            .arg("--server")
            .arg(format!("http://{}", self.addr))
            .output()
            .expect("the rssa binary should run");

        Output {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// Run the binary and require it to succeed, showing both streams if not.
    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        assert!(
            out.ok,
            "`rssa {}` failed:\nstdout: {}\nstderr: {}",
            args.join(" "),
            out.stdout,
            out.stderr
        );
        out.stdout
    }

    /// A `rssa mcp` process attached to this daemon, speaking JSON-RPC.
    pub fn mcp(&self, extra: &[&str]) -> Mcp {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rssa"))
            .arg("mcp")
            .args(extra)
            .arg("--server")
            .arg(format!("http://{}", self.addr))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the rssa binary should start");

        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut mcp = Mcp {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        mcp.handshake();
        mcp
    }
}

/// Poll until something is true, or fail the test saying what was waited for.
///
/// Fetching is asynchronous: `--now` queues a run, and the items appear when
/// the pipeline has finished with them.
pub fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for: {what}");
}

impl Daemon {
    /// Stop the daemon and start another on the same config and database.
    ///
    /// What a restart really is: the migrations run again over an existing
    /// store, the scheduler loads what is there, and everything tracked must
    /// still be tracked.
    pub fn restart(self) -> Daemon {
        let dir = self.dir.clone();
        let config_file = dir.join("config.toml");
        // `self` owns the child and the directory; take the directory back
        // before its `Drop` removes it.
        let mut daemon = self;
        let _ = daemon.child.kill();
        let _ = daemon.child.wait();
        daemon.dir = std::env::temp_dir().join("rssa-e2e-already-gone");

        Daemon::spawn(dir, config_file)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// An MCP client speaking to `rssa mcp` over its stdin and stdout.
pub struct Mcp {
    child: Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Mcp {
    fn handshake(&mut self) {
        let hello = self.request(
            "initialize",
            serde_json::json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "rssa-e2e", "version": "0" }
            }),
        );
        assert_eq!(
            hello["result"]["serverInfo"]["name"], "rssa",
            "the server must identify itself as rssa: {hello}"
        );
        self.notify("notifications/initialized");
    }

    /// Send a request and read its response.
    pub fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;

        let line = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        });
        writeln!(self.stdin, "{line}").expect("writing to the MCP server");
        self.stdin.flush().expect("flushing");

        // Skip anything that is not the answer to this request — the protocol
        // allows notifications in between.
        loop {
            let mut buf = String::new();
            let read = self
                .stdout
                .read_line(&mut buf)
                .expect("reading from the MCP server");
            assert!(read > 0, "the MCP server closed its stdout");

            let value: serde_json::Value =
                serde_json::from_str(&buf).unwrap_or_else(|e| panic!("not JSON-RPC: {buf:?}: {e}"));
            if value.get("id").and_then(|v| v.as_u64()) == Some(id) {
                return value;
            }
        }
    }

    pub fn notify(&mut self, method: &str) {
        let line = serde_json::json!({ "jsonrpc": "2.0", "method": method });
        writeln!(self.stdin, "{line}").expect("writing to the MCP server");
        self.stdin.flush().expect("flushing");
    }

    /// Call a tool and return its result, asserting it did not error.
    pub fn call(&mut self, tool: &str, arguments: serde_json::Value) -> serde_json::Value {
        let response = self.request(
            "tools/call",
            serde_json::json!({ "name": tool, "arguments": arguments }),
        );
        assert!(
            response.get("error").is_none(),
            "`{tool}` failed: {response}"
        );
        response["result"].clone()
    }

    /// The text a tool answered with, parsed as the JSON it is.
    pub fn call_json(&mut self, tool: &str, arguments: serde_json::Value) -> serde_json::Value {
        let result = self.call(tool, arguments);
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("`{tool}` returned no text: {result}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("`{tool}` returned non-JSON: {e}"))
    }

    pub fn tool_names(&mut self) -> Vec<String> {
        let response = self.request("tools/list", serde_json::json!({}));
        response["result"]["tools"]
            .as_array()
            .expect("a tool list")
            .iter()
            .map(|t| t["name"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A publisher to fetch from: a few fixed documents over real HTTP.
///
/// Hand-rolled on a `TcpListener` rather than pulled in as a dependency,
/// because the point of these tests is that nothing between the daemon and the
/// wire is a test double. It answers one request per connection and closes,
/// which is all reqwest needs.
pub struct Origin {
    pub addr: String,
    /// Every request line and header block it has answered, newest last.
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Origin {
    /// A publisher that answers everything.
    pub fn start() -> Origin {
        Self::with_robots("")
    }

    /// A publisher whose `robots.txt` is `robots`.
    ///
    /// Empty means it serves none, which the standard says allows everything.
    pub fn with_robots(robots: &'static str) -> Origin {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("an ephemeral port for the origin");
        let addr = listener
            .local_addr()
            .expect("the bound address")
            .to_string();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };

                // Read the request line and its headers: a test that wants to
                // know whether a conditional request was sent has to see them.
                let mut reader =
                    BufReader::new(stream.try_clone().expect("cloning the connection"));
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            let blank = line.trim().is_empty();
                            request.push_str(&line);
                            if blank {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if request.is_empty() {
                    continue;
                }

                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                let conditional = request
                    .to_ascii_lowercase()
                    .contains(&format!("if-none-match: \"{ETAG}\""));

                if let Ok(mut log) = seen.lock() {
                    log.push(request.clone());
                }

                let response = respond(&path, robots, conditional);
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });

        Origin { addr, requests }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// How many requests it has answered, for tests about fetching at all.
    pub fn hits(&self) -> usize {
        self.requests.lock().map(|r| r.len()).unwrap_or(0)
    }

    /// How many of them asked for `path`.
    pub fn hits_on(&self, path: &str) -> usize {
        self.requests
            .lock()
            .map(|r| {
                r.iter()
                    .filter(|req| req.split_whitespace().nth(1).is_some_and(|p| p == path))
                    .count()
            })
            .unwrap_or(0)
    }

    /// Whether any request carried a header, case-insensitively.
    pub fn saw_header(&self, header: &str) -> bool {
        let needle = header.to_ascii_lowercase();
        self.requests
            .lock()
            .map(|r| {
                r.iter()
                    .any(|req| req.to_ascii_lowercase().contains(&needle))
            })
            .unwrap_or(false)
    }
}

/// The ETag the feed carries, so a conditional request can be recognised.
const ETAG: &str = "feed-v1";

/// One HTTP response, headers and all, as BYTES.
///
/// Bytes rather than a `String` because one fixture is ISO-8859-1 and the whole
/// point of it is that its bytes arrive unchanged. Building the response as a
/// `String` re-encoded every byte above 0x7F as UTF-8 on the way out, so the
/// daemon received `MichÃ¨le` — the classic double-encoding signature — and the
/// test that was meant to prove rssa decodes Latin-1 correctly was failing on
/// the harness instead.
fn respond(path: &str, robots: &str, conditional: bool) -> Vec<u8> {
    if path == "/robots.txt" {
        return with_body("200 OK", "text/plain", robots.to_string(), false);
    }

    // The feed is the one document with validators, because conditional
    // fetching is the thing worth testing about it.
    if path == "/feed.xml" {
        if conditional {
            return b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec();
        }
        let (content_type, body) = document(path);
        return with_body("200 OK", content_type, body, true);
    }

    // Anything under `/fixtures/` is a document from `tests/fixtures`, served
    // as bytes with the content type its extension implies — the real feeds of
    // `config/feeds.master.toml`, in the shapes they actually publish.
    if let Some(name) = path.strip_prefix("/fixtures/") {
        return match fixture(name) {
            Some((content_type, bytes)) => with_bytes("200 OK", content_type, &bytes),
            None => with_body(
                "404 Not Found",
                "text/plain",
                "no such fixture".into(),
                false,
            ),
        };
    }

    match path {
        "/missing.xml" => with_body("404 Not Found", "text/plain", "gone".into(), false),
        "/broken.xml" => with_body(
            "500 Internal Server Error",
            "text/plain",
            "boom".into(),
            false,
        ),
        _ => {
            let (content_type, body) = document(path);
            with_body("200 OK", content_type, body, false)
        }
    }
}

/// One of `tests/fixtures`, as `(content type, bytes)`.
///
/// Read as BYTES, not as a string: one of them is ISO-8859-1 on purpose, and
/// the charset it declares is the point of it.
fn fixture(name: &str) -> Option<(&'static str, Vec<u8>)> {
    // No traversal: a test origin is still a server.
    if name.contains('/') || name.contains("..") {
        return None;
    }

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let bytes = std::fs::read(path).ok()?;

    let content_type = if name.ends_with(".json") {
        "application/json"
    } else if name.ends_with(".rdf.xml") {
        "application/rdf+xml"
    } else if name.ends_with(".atom.xml") {
        "application/atom+xml"
    } else {
        // The one fixture that is not UTF-8 says so in its Content-Type, which
        // is how a real publisher of a Latin-1 feed announces it.
        if name.starts_with("latin1") {
            "application/rss+xml; charset=ISO-8859-1"
        } else {
            "application/rss+xml"
        }
    };

    Some((content_type, bytes))
}

/// A response whose body is bytes rather than text.
fn with_bytes(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn with_body(status: &str, content_type: &str, body: String, validators: bool) -> Vec<u8> {
    let etag = if validators {
        format!("ETag: \"{ETAG}\"\r\n")
    } else {
        String::new()
    };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{etag}\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// What the origin serves, by path.
fn document(path: &str) -> (&'static str, String) {
    match path {
        // A feed whose fields are HTML, so extraction rules have something to
        // do — and whose titles are distinctive enough to search for.
        "/feed.xml" => (
            "application/rss+xml",
            r#"<?xml version="1.0"?><rss version="2.0"><channel>
                 <title>Example News</title><link>http://example.com</link>
                 <item>
                   <title>Example News | World | Ada writes a compiler</title>
                   <link>http://example.com/compiler</link>
                   <guid>compiler-1</guid>
                   <description><![CDATA[
                     <div class="promo"><h1>Subscribe today</h1></div>
                     <div class="article">
                       <h1>Ada writes a compiler</h1>
                       <p class="byline">Ada Lovelace</p>
                       <p>She did, and it worked.</p>
                     </div>]]></description>
                 </item>
                 <item>
                   <title>Grace debugs a moth</title>
                   <link>http://example.com/moth</link>
                   <guid>moth-1</guid>
                   <description>A literal one.</description>
                 </item>
               </channel></rss>"#
                .to_string(),
        ),

        // A page advertising the feed above, for discovery.
        "/" => (
            "text/html",
            "<html><head><title>Example News</title>\
             <link rel=\"alternate\" type=\"application/rss+xml\" href=\"/feed.xml\">\
             </head><body><p>Hello.</p></body></html>"
                .to_string(),
        ),

        _ => ("text/plain", "not found".to_string()),
    }
}
