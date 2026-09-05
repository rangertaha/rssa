//! The plugin crate has one HTTP stack and one body decoder.
//!
//! Both rules exist because a shared helper only covers the call sites that
//! call it, and each of three fixes landed in `http.rs` survived at the one
//! site that did not:
//!
//! - Plugin headers were changed to REPLACE rather than append, in
//!   `apply_headers`. The webhook exporter built its own client and appended
//!   its own headers, so a configured `Content-Type` still joined the one
//!   `.json()` had already set.
//! - `HttpResponse::text()` was changed to honour the declared charset. The
//!   `jsonapi` downloader read `response.body` directly and so kept decoding as
//!   UTF-8, failing a non-UTF-8 endpoint as "invalid JSON".
//! - The robots cache was given a cap. The `fields` stage's regex cache, keyed
//!   by text that arrives over the API, had none.
//!
//! A rule held by "call the helper" is held by memory. These two are held by a
//! test, which is the cheapest thing that survives the next contributor.

use std::path::{Path, PathBuf};

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                if let (Some(name), Ok(text)) = (path.file_name(), std::fs::read_to_string(&path)) {
                    out.push((name.to_string_lossy().into_owned(), text));
                }
            }
        }
    }

    let mut out = Vec::new();
    walk(&src_dir(), &mut out);
    out
}

/// Lines that are code rather than prose.
fn code_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines().enumerate().filter(|(_, line)| {
        let t = line.trim_start();
        !t.starts_with("//") && !t.starts_with('*')
    })
}

#[test]
fn the_scanner_reads_the_crate() {
    let files = sources();
    assert!(
        files.len() >= 10,
        "found only {} source files, so this checks nothing",
        files.len()
    );
    assert!(
        files.iter().any(|(f, _)| f == "http.rs"),
        "http.rs must be among them"
    );
}

/// Every plugin that adds configured headers goes through one builder.
///
/// `RequestBuilder::header` APPENDS. A configured `Accept` or `Content-Type`
/// added that way joins the one the plugin already set instead of replacing it,
/// and the server answers with whichever it prefers — an override that is
/// visible in the config and does nothing.
#[test]
fn configured_headers_go_through_the_shared_builder() {
    let offenders: Vec<String> = sources()
        .into_iter()
        .flat_map(|(file, text)| {
            code_lines(&text)
                .filter(|(_, line)| line.contains(".header(") && !line.contains("//"))
                .map(|(i, line)| (file.clone(), i + 1, line.trim().to_string()))
                .collect::<Vec<_>>()
        })
        // `apply_headers` sets the conditional and accept headers itself, one
        // at a time, which is correct: they are ours, and nothing else has set
        // them.
        .filter(|(file, _, _)| file != "http.rs")
        .map(|(file, line, text)| format!("{file}:{line} — {text}"))
        .collect();

    assert!(
        offenders.is_empty(),
        "these add headers one at a time, which APPENDS:\n\n  {}\n\n\
         Build a `HeaderMap` with `http::header_overrides` and apply it with \n\
         `headers()`, which replaces. A configured header that joins the \n\
         plugin's own rather than replacing it is an override that does \n\
         nothing, and the operator cannot see why.",
        offenders.join("\n  ")
    );
}

/// Nothing decodes a response body except `HttpResponse::text()`.
///
/// That is where the declared charset is honoured. A body read as
/// `&response.body` gets none of it.
#[test]
fn response_bodies_are_decoded_in_one_place() {
    let offenders: Vec<String> = sources()
        .into_iter()
        .flat_map(|(file, text)| {
            code_lines(&text)
                .filter(|(_, line)| {
                    // Reading the body INTO the response is http.rs's job;
                    // what this is about is decoding one afterwards.
                    (line.contains("from_utf8") || line.contains("from_slice"))
                        && line.contains("body")
                        && !line.contains("extend_from_slice")
                })
                .map(|(i, line)| format!("{file}:{}  {}", i + 1, line.trim()))
                .collect::<Vec<_>>()
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "these decode a response body themselves:\n\n  {}\n\n\
         Use `HttpResponse::text()`, which honours the charset the server \n\
         declared. The `feed` downloader is the one thing that legitimately \n\
         reads raw bytes — feed-rs detects the XML encoding itself — and it \n\
         passes `body.as_slice()` to the parser rather than decoding it.",
        offenders.join("\n  ")
    );
}
