//! Starting, checking and restarting the daemon.
//!
//! `main.rs`'s `serve` — resolving a config, creating one when there is none,
//! working out the data directory, validating, binding — is what every
//! installation runs first and what no test ran at all. `rssa server --check`
//! once exited 0 for a configuration the daemon then refused to start on,
//! precisely because nothing here was covered.

mod daemon;

use daemon::{eventually, Daemon, Origin};
use std::process::Command;

fn rssa(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rssa"))
        .args(args)
        .output()
        .expect("the rssa binary should run")
}

#[test]
fn what_is_tracked_survives_a_restart() {
    let origin = Origin::start();
    let rssa = Daemon::start();

    rssa.ok(&[
        "feed",
        "create",
        &origin.url("/feed.xml"),
        "-s",
        "@daily",
        "--now",
    ]);
    rssa.ok(&["topic", "create", "history", "-d", "old things"]);

    eventually("the items to be stored", || {
        serde_json::from_str::<serde_json::Value>(&rssa.ok(&["item", "list", "--json"]))
            .ok()
            .and_then(|items| items.as_array().map(|a| a.len()))
            == Some(2)
    });

    // Stop it and start another on the same config and database. The
    // migrations run again over a store that already has the schema, and the
    // scheduler loads what is there.
    let rssa = rssa.restart();

    let feeds: serde_json::Value =
        serde_json::from_str(&rssa.ok(&["feed", "list", "--json"])).expect("JSON");
    assert_eq!(
        feeds.as_array().map(|a| a.len()),
        Some(1),
        "the feed must still be tracked: {feeds}"
    );
    assert_eq!(feeds[0]["schedules"][0], "@daily", "with its schedule");
    assert_eq!(feeds[0]["item_count"], 2, "and its items");

    let items: serde_json::Value =
        serde_json::from_str(&rssa.ok(&["item", "list", "--json"])).expect("JSON");
    assert_eq!(items.as_array().map(|a| a.len()), Some(2), "{items}");

    let topics = rssa.ok(&["topic", "list"]);
    assert!(topics.contains("history"), "{topics:?}");
    assert!(
        topics.contains("old things"),
        "including its description: {topics:?}"
    );

    // And it is still a working daemon, not just a readable database.
    rssa.ok(&["feed", "fetch", &origin.url("/feed.xml")]);
    eventually("the refetch to be recorded", || {
        rssa.ok(&["feed", "runs", &origin.url("/feed.xml")])
            .lines()
            .count()
            > 2
    });
}

#[test]
fn check_accepts_a_good_config_and_prints_it() {
    let dir = std::env::temp_dir().join(format!("rssa-check-ok-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\n\n[database]\nurl = \"surrealkv://{}/db\"\n",
            dir.display()
        ),
    )
    .expect("writing the config");

    let out = rssa(&["server", "--check", "--config", config.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "a valid config must check clean:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("config:") && stdout.contains("[pipeline]"),
        "and --check must show what it resolved: {stdout}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn check_refuses_a_config_the_daemon_would_refuse() {
    let dir = std::env::temp_dir().join(format!("rssa-check-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    let config = dir.join("config.toml");

    // A stage that is not registered. The daemon will not start on this, and
    // `--check` exists to say so BEFORE the restart that would crash-loop it —
    // it once returned 0 here, having run only part of the validation.
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\n\n\
             [database]\nurl = \"surrealkv://{}/db\"\n\n\
             [pipeline]\nstages = [\"normalize\", \"fingerprint\", \"dedupe\", \"nonesuch\"]\n",
            dir.display()
        ),
    )
    .expect("writing the config");

    let out = rssa(&["server", "--check", "--config", config.to_str().unwrap()]);
    assert!(
        !out.status.success(),
        "--check must fail on a config the daemon refuses"
    );
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains("nonesuch"),
        "and must name what is wrong: {message}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn check_reports_a_missing_config_file_rather_than_inventing_one() {
    let out = rssa(&[
        "server",
        "--check",
        "--config",
        "/nonexistent/rssa/config.toml",
    ]);
    assert!(
        !out.status.success(),
        "a path that is not there is an error"
    );
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains("no such file"),
        "silently creating it elsewhere would hide a typo in a path the user \
         typed deliberately: {message}"
    );
}

/// A first run writes a config and uses the data directory beside it.
///
/// This is the path every new installation takes, and it was covered by
/// nothing.
///
/// **Skipped where `/etc/rssa` is reachable.** The config ladder tries the
/// system directory first, and redirecting `$HOME` does not change that — so as
/// root, or on a machine with rssa installed system-wide, the daemon would
/// correctly write `/etc/rssa/config.toml` and this test would both fail and
/// leave files on the host. Saying so out loud beats a test that passes for the
/// wrong reason on a developer's laptop and writes to `/etc` in CI.
#[test]
fn a_first_run_creates_its_config_and_stores_beside_it() {
    if system_config_is_reachable() {
        eprintln!(
            "skipping: /etc/rssa is writable or already present, so a first run \
             would correctly choose the system location rather than the user's"
        );
        return;
    }

    let home = std::env::temp_dir().join(format!("rssa-first-run-{}", std::process::id()));
    std::fs::create_dir_all(&home).expect("a temp home");

    let mut child = Command::new(env!("CARGO_BIN_EXE_rssa"))
        .arg("server")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("RSSA_LOG", "warn")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the rssa binary should start");

    let config = home.join(".config/rssa/config.toml");
    let created = (0..300).any(|_| {
        if config.is_file() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        false
    });

    let _ = child.kill();
    let _ = child.wait();

    assert!(
        created,
        "a first run must write a config where it can: {}",
        config.display()
    );

    let written = std::fs::read_to_string(&config).expect("the config it wrote");
    assert!(
        written.contains("[pipeline]") && written.contains("fields"),
        "and it must be the commented template, not an empty file: {written:.400}"
    );

    // The data directory ladders with it: the database is under the user's
    // data home, not `/var/lib/rssa`, which a normal user cannot write.
    assert!(
        home.join(".local/share/rssa").exists(),
        "the data directory must follow the config it wrote"
    );

    std::fs::remove_dir_all(&home).ok();
}

/// Whether a first run would choose `/etc/rssa` over the user's directory.
///
/// The ladder takes an existing `/etc/rssa/config.toml` first, and failing that
/// tries to CREATE one there, falling back to XDG only on a permission error.
fn system_config_is_reachable() -> bool {
    let system = std::path::Path::new("/etc/rssa");
    if system.join("config.toml").is_file() {
        return true;
    }
    // Writable `/etc` means the daemon would create it there. Asked by trying,
    // which is the only answer that accounts for root, permissions and
    // read-only mounts at once — and cleaned up straight away.
    let probe = system.with_extension("probe");
    match std::fs::create_dir_all(&probe) {
        Ok(()) => {
            std::fs::remove_dir(&probe).ok();
            true
        }
        Err(_) => false,
    }
}
