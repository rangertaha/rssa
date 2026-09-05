//! A lane never awaits a plugin's future unprotected.
//!
//! A panic inside a plugin propagates out of whatever task awaits it. On a lane
//! that is fatal and silent: the export lane dying drops the pipeline's output
//! channel, so the pipeline returns, which drops merge's, so merge returns —
//! and the downloader lane does not check its send at all, so from that moment
//! every fetch report is discarded. The scheduler keeps firing, `RunStarted`
//! keeps being published, the bookkeeper's open-run map grows by an entry per
//! fetch that nothing will ever remove, and every `run` row stays `running`.
//! The API stays up and every source goes on reporting `ok`. One malformed
//! item and the daemon stores nothing again until it is restarted.
//!
//! The engine already had this right in exactly one place — `run_job` spawns
//! each downloader into a `JoinSet` and turns a `JoinError` into a
//! `DownloadError`, with a test — and the protection stopped at that lane. This
//! is the enumeration that keeps it from stopping anywhere: every call to a
//! plugin trait method from `src/engine/` must be inside `lane::guarded(…)`, or
//! be one of the exemptions below, which name their own protection.

use std::path::{Path, PathBuf};

fn engine_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine")
}

/// The plugin trait methods, spelled as they are called.
///
/// Add a method here when the traits gain one. A call the scanner does not know
/// about is a call nothing checks.
const PLUGIN_CALLS: &[&str] = &[
    "exporter.export(",
    "exporter.flush(",
    "stage.process(",
    "stage.health(",
    "exporter.health(",
    "downloader.fetch(",
];

/// `(file, call, why it needs no `guarded`)`.
///
/// An exemption is a claim that something else catches the panic. Say what.
const EXEMPT: &[(&str, &str, &str)] = &[(
    "download.rs",
    "downloader.fetch(",
    "spawned into a JoinSet by `run_job`, whose join loop turns a JoinError \
     into a DownloadError and reports the run either way",
)];

fn sources() -> Vec<(String, String)> {
    std::fs::read_dir(engine_dir())
        .expect("src/engine should be readable")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension().is_none_or(|e| e != "rs") {
                return None;
            }
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some((name, std::fs::read_to_string(&path).ok()?))
        })
        .collect()
}

#[test]
fn the_scanner_finds_the_plugin_calls() {
    // Without this the test below passes by finding nothing to check — which is
    // how two of this project's guards shipped green over a live defect.
    let found: usize = sources()
        .iter()
        .map(|(_, text)| {
            PLUGIN_CALLS
                .iter()
                .map(|call| text.matches(call).count())
                .sum::<usize>()
        })
        .sum();
    assert!(
        found >= 5,
        "the scanner found only {found} plugin calls in src/engine, so it is \
         not reading what it thinks it is"
    );
}

#[test]
fn every_plugin_call_in_a_lane_is_guarded() {
    let mut offenders = Vec::new();

    for (file, text) in sources() {
        for call in PLUGIN_CALLS {
            for (offset, _) in text.match_indices(call) {
                if EXEMPT.iter().any(|(f, c, _)| *f == file && c == call) {
                    continue;
                }

                // `guarded` wraps the call, so it appears shortly before it —
                // on the same line, or on one of the two above when rustfmt has
                // broken the expression up.
                let window = &text[offset.saturating_sub(200)..offset];
                if !window.contains("guarded(") {
                    let line = text[..offset].matches('\n').count() + 1;
                    offenders.push(format!("{file}:{line} — {call}…"));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these plugin calls are awaited without a panic guard:\n\n  {}\n\n\
         A panicking plugin kills the lane's task, and a dead lane downstream \n\
         stops the whole engine storing anything, silently, until a restart. \n\
         Wrap the call in `lane::guarded(name, …)` — or, if something else \n\
         already catches the panic, add it to EXEMPT in this file and say what \n\
         that something is.",
        offenders.join("\n  ")
    );
}
