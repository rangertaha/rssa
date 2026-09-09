//! Every read that produces a `Uri` attaches its rules.
//!
//! # The class this retires
//!
//! Rules moved out of `uri.extract_rules` and into the `rule` table. A decoded
//! `UriRow` therefore no longer carries them, and they are attached afterwards
//! by `Uris::decode`.
//!
//! A read that forgets does not fail. It returns a source with an EMPTY rule
//! list, which is indistinguishable from a source nobody has written rules for
//! — and the pipeline then extracts that source with the shipped defaults and
//! stores the result. The site's own rules are still in the database, still
//! listed by `rssa feed rules`, and simply never run.
//!
//! There were ten places decoding a `UriRow` when the move happened. Nine of
//! them would have been silently wrong, and `rules_are_records.rs` covers the
//! five that exist today by asserting through each one. This covers the tenth
//! that somebody adds next year.
//!
//! It is a text scan for the usual reason: the failure is "nobody wrote the
//! call", which the source can answer, and the alternative is a test per read
//! path that has to be remembered exactly as much as the call does.

use std::path::{Path, PathBuf};

fn uris_rs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/repo/uris.rs")
}

#[test]
fn only_the_decoder_turns_a_row_into_a_uri() {
    let source = std::fs::read_to_string(uris_rs()).expect("reading uris.rs");

    let uses: Vec<(usize, &str)> = source
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("Uri::try_from"))
        .map(|(n, line)| (n + 1, line.trim()))
        .collect();

    assert!(
        !uses.is_empty(),
        "no `Uri::try_from` at all — the scan is not matching what it thinks it \
         is matching, so it would pass no matter what"
    );

    assert_eq!(
        uses.len(),
        1,
        "`Uri::try_from` appears {} times in repo/uris.rs. It must appear once, \
         inside `decode`, because decoding a row is only half of building a \
         `Uri` — the other half is attaching its rules from the `rule` table, \
         and a read that skips it returns a source whose rules silently do not \
         run.\n\nRoute the new read through `decode` or `decode_one`.\n\n{}",
        uses.len(),
        uses.iter()
            .map(|(n, l)| format!("  uris.rs:{n}  {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    );

    // And that the one use really is the decoder, rather than the decoder
    // having been renamed out from under this test.
    let (line, _) = uses[0];
    let lines: Vec<&str> = source.lines().collect();
    let before = lines[line.saturating_sub(20)..line].join("\n");
    assert!(
        before.contains("async fn decode"),
        "the single `Uri::try_from` is not inside `decode` any more"
    );
}

#[test]
fn nothing_still_deletes_from_the_item_table() {
    // Not about rules, and it belongs with them: it is the same shape one step
    // earlier. `Uris::delete` and `Domains::delete` both said `DELETE item`
    // after migration 10 removed the `item` table, so the whole cascade aborted
    // and deleting a feed or a domain did nothing — with no test anywhere
    // deleting either, for a year.
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/repo");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&repo).expect("reading repo/").flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            for (n, line) in text.lines().enumerate() {
                let sql = line.trim();
                // The comment explaining the bug is allowed to name it.
                if sql.starts_with("//") {
                    continue;
                }
                if sql.contains("DELETE item ") || sql.contains("FROM item ") {
                    offenders.push(format!(
                        "  {}:{}  {sql}",
                        path.file_name().unwrap_or_default().to_string_lossy(),
                        n + 1
                    ));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the `item` table was removed by migration 10, and a query naming a \
         missing table aborts its whole transaction:\n{}",
        offenders.join("\n")
    );
}
