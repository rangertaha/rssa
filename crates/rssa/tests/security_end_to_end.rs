//! What the daemon refuses, through the binaries.
//!
//! `docs/api.md` makes two promises that are worth more than any feature here:
//! a configured token is required, and a listener that is not loopback will not
//! start without one. Both were reasoned about in unit tests and neither was
//! ever exercised against a running daemon.

mod daemon;

use daemon::Daemon;
use std::process::Command;

fn rssa(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rssa"))
        .args(args)
        .output()
        .expect("the rssa binary should run")
}

#[test]
fn a_configured_token_is_required_and_sufficient() {
    let rssa_daemon = Daemon::with_token("a-long-enough-secret");
    let server = format!("http://{}", rssa_daemon.addr);

    // No token: refused.
    let out = rssa(&["feed", "list", "--server", &server]);
    assert!(
        !out.status.success(),
        "the API must not answer without the token it was configured with"
    );
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.to_lowercase().contains("bearer token"),
        "and must say what is missing, in words: {message}"
    );

    // Wrong token: refused.
    let out = rssa(&[
        "feed",
        "list",
        "--server",
        &server,
        "--token",
        "not-the-secret",
    ]);
    assert!(!out.status.success(), "a wrong token is no token");

    // Right token: answered.
    let out = rssa(&[
        "feed",
        "list",
        "--server",
        &server,
        "--token",
        "a-long-enough-secret",
    ]);
    assert!(
        out.status.success(),
        "the configured token must work:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // The health check stays open: it is what a container probe uses, and it
    // reveals nothing.
    let out = rssa(&["health", "--server", &server]);
    assert!(
        out.status.success(),
        "/healthz must answer without a token: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_token_can_come_from_the_environment() {
    let daemon = Daemon::with_token("a-long-enough-secret");
    let server = format!("http://{}", daemon.addr);

    let out = Command::new(env!("CARGO_BIN_EXE_rssa"))
        .args(["feed", "list", "--server", &server])
        .env("RSSA_TOKEN", "a-long-enough-secret")
        .output()
        .expect("the rssa binary should run");

    assert!(
        out.status.success(),
        "`RSSA_TOKEN` is how a token stays out of shell history and `ps`: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A daemon that would be reachable from the network refuses to start without
/// a token.
///
/// The whole reason the default deployment is safe: loopback and no token is
/// fine because a remote attacker cannot reach 127.0.0.1, and the moment that
/// stops being true the token becomes mandatory. Nothing tested it against the
/// binary.
#[test]
fn a_public_listener_without_a_token_will_not_start() {
    let dir = std::env::temp_dir().join(format!("rssa-public-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"0.0.0.0:0\"\n\n[database]\nurl = \"surrealkv://{}/db\"\n",
            dir.display()
        ),
    )
    .expect("writing the config");

    let out = rssa(&["server", "--check", "--config", config.to_str().unwrap()]);
    assert!(
        !out.status.success(),
        "a public listener with no token must be refused"
    );
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.to_lowercase().contains("token"),
        "and the message must say what to set: {message}"
    );

    // A short token is not a token either.
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"0.0.0.0:0\"\ntoken = \"short\"\n\n\
             [database]\nurl = \"surrealkv://{}/db\"\n",
            dir.display()
        ),
    )
    .expect("writing the config");
    let out = rssa(&["server", "--check", "--config", config.to_str().unwrap()]);
    assert!(
        !out.status.success(),
        "a token too short to be worth anything must be refused too: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    std::fs::remove_dir_all(&dir).ok();
}
