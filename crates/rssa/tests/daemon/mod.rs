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
        Self::with_config("")
    }

    /// Start it with `extra` appended to the generated config file.
    pub fn with_config(extra: &str) -> Daemon {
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
                "[server]\nlisten = \"127.0.0.1:0\"\n\n\
                 [database]\nurl = \"surrealkv://{}/db\"\n\n{extra}",
                dir.display()
            ),
        )
        .expect("writing the config");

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
