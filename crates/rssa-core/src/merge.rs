//! How two contributions to one object are combined.
//!
//! # Why neither source wins
//!
//! A feed item and the article page it links to each know things the other does
//! not, and it is not close. Measured across a random sample of the shipped
//! feeds:
//!
//! | | feed | page |
//! |---|---|---|
//! | publication date | essentially always | 17% carry `article:published_time` |
//! | author | `<author>`, `dc:creator` | 11% carry `<meta name="author">` |
//! | guid | the publisher's own id | nothing equivalent |
//! | summary | a teaser | 82% carry `<meta name="description">` |
//! | image | `media:thumbnail`, `itunes:image` | 67% carry `og:image` |
//! | full content | often truncated | usually complete |
//!
//! NPR's text-only mirror has **no machine-readable date at all** — only the
//! feed can date those articles. BBC emits `article:author` as a Facebook page
//! URL, which the shipped rules rightly refuse. So "the page wins" and "the
//! feed wins" are both wrong, and the policy has to be per PROPERTY.
//!
//! # Why this lives in `rssa-core`
//!
//! It ran in the merge lane, which meets contributions **within one batch** —
//! two downloaders on one URI, in one run. A feed item and a page fetched
//! afterwards do not meet there; they meet at the store, a run or a week
//! apart. Same question, same answer, so one implementation, and neither caller
//! can drift from the other.

use crate::entity::PropertyValue;
use std::collections::BTreeMap;

/// What to do when both contributions have a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Keep what is there. For anything a later contribution cannot improve:
    /// `guid` is the publisher's own identifier and a second opinion on it is
    /// not a better one.
    Keep,
    /// Take the longer text. For a body the feed truncated.
    ///
    /// **A heuristic, and it can pick the worse text.** A page whose extracted
    /// content carries the nav, a cookie banner and a related-stories rail is
    /// longer than a clean `<content:encoded>`, so the rule meant to recover a
    /// truncated body can replace good text with furniture. See
    /// [`looks_truncated`], which is what keeps it honest.
    Longer,
    /// The earliest. For `published_at`: when the story appeared, and a second
    /// downloader seeing it later has not moved it.
    Earliest,
    /// The latest. For `modified_at`: the most recent time anybody changed it.
    Latest,
    /// Both, without duplicates. For `categories`.
    Union,
}

/// The policy for a property of `article`.
///
/// A function today, a column on `property` tomorrow — the vocabulary is what
/// matters, and this is the set the merge lane already reasoned its way to.
pub fn policy_for(property: &str) -> Policy {
    match property {
        "content" | "summary" => Policy::Longer,
        "published_at" => Policy::Earliest,
        "modified_at" => Policy::Latest,
        "categories" => Policy::Union,
        // Everything else keeps what it has and fills what it lacks. A second
        // contribution supplies what is missing; it does not overrule.
        _ => Policy::Keep,
    }
}

/// Whether a text looks cut off, rather than merely short.
///
/// This is what stops [`Policy::Longer`] being "longest wins". A feed that
/// ships full content is common and its body is often *shorter* than a page's,
/// because the page's includes the furniture — so replacing it whenever the
/// page is longer loses the better text. Only replace when the shorter one
/// shows the marks of truncation.
pub fn looks_truncated(text: &str) -> bool {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return true;
    }
    // The explicit forms publishers use.
    let tail: String = trimmed
        .chars()
        .rev()
        .take(40)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>()
        .to_lowercase();
    if tail.contains("read more")
        || tail.contains("continue reading")
        || tail.contains("[…]")
        || tail.contains("[...]")
        || trimmed.ends_with('…')
        || trimmed.ends_with("...")
    {
        return true;
    }
    // Ending mid-sentence: no terminal punctuation and no closing tag.
    //
    // The set is not ASCII-only, and cannot be. A complete Chinese or Japanese
    // article ends in `。`, not `.`, so an ASCII-only list declared every one of
    // them truncated — and "truncated" here means "let a longer scrape of the
    // page replace it", which is how a clean body gets swapped for one carrying
    // the nav, the cookie banner and the related-stories rail.
    //
    // `)` is here for the same reason and is just as common in English: wire
    // copy ends `(Reporting by …; Editing by …)`, and that is a finished
    // article, not a cut-off one.
    !trimmed.ends_with([
        '.', '!', '?', '"', '\u{201d}', '>', ')',
        // CJK: full stop, exclamation, question mark, and the closing
        // quotation marks that end reported speech.
        '\u{3002}', '\u{ff01}', '\u{ff1f}', '\u{300d}', '\u{300f}',
        // Devanagari danda, which ends a sentence in Hindi and Marathi.
        '\u{0964}',
    ])
}

/// Fold `from` into `into`, property by property.
///
/// `into` is what is already known — the stored object, or the first
/// contribution. Nothing is ever removed: a merge can only add or improve.
pub fn merge_properties(
    into: &mut BTreeMap<String, PropertyValue>,
    from: BTreeMap<String, PropertyValue>,
) {
    for (name, candidate) in from {
        if is_empty(&candidate) {
            continue;
        }
        let Some(existing) = into.get(&name) else {
            // Absent is the common case and the whole point: the feed's date
            // filling a page that has none, the page's image filling a feed
            // that has none.
            into.insert(name, candidate);
            continue;
        };
        if is_empty(existing) {
            into.insert(name, candidate);
            continue;
        }

        match policy_for(&name) {
            Policy::Keep => {}
            Policy::Longer => {
                if let (PropertyValue::Text(old), PropertyValue::Text(new)) = (existing, &candidate)
                {
                    // Longer AND the incumbent looks cut off. See
                    // `looks_truncated`.
                    if new.len() > old.len() && looks_truncated(old) {
                        into.insert(name, candidate);
                    }
                }
            }
            Policy::Earliest | Policy::Latest => {
                let (PropertyValue::Text(old), PropertyValue::Text(new)) = (existing, &candidate)
                else {
                    continue;
                };
                let (Ok(old_at), Ok(new_at)) = (
                    chrono::DateTime::parse_from_rfc3339(old),
                    chrono::DateTime::parse_from_rfc3339(new),
                ) else {
                    // An unparseable date is not evidence either way, and
                    // replacing a good value with one is the wrong direction.
                    continue;
                };
                let take = match policy_for(&name) {
                    Policy::Earliest => new_at < old_at,
                    _ => new_at > old_at,
                };
                if take {
                    into.insert(name, candidate);
                }
            }
            Policy::Union => {
                let mut values = as_list(existing);
                for value in as_list(&candidate) {
                    if !values.contains(&value) {
                        values.push(value);
                    }
                }
                into.insert(
                    name,
                    PropertyValue::List(values.into_iter().map(PropertyValue::Text).collect()),
                );
            }
        }
    }
}

fn is_empty(value: &PropertyValue) -> bool {
    match value {
        PropertyValue::Text(t) => t.trim().is_empty(),
        PropertyValue::List(items) => items.is_empty(),
        _ => false,
    }
}

/// A property as a list of strings, whichever shape it is stored in.
///
/// A `many` property written by a single rule arrives as `Text`; one written by
/// the merge lane arrives as `List`. Both have to union.
fn as_list(value: &PropertyValue) -> Vec<String> {
    match value {
        PropertyValue::Text(t) => vec![t.clone()],
        PropertyValue::List(items) => items
            .iter()
            .filter_map(|v| match v {
                PropertyValue::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}
