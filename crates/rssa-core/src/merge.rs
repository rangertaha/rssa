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

use crate::entity::{PropertyDef, PropertyKind, PropertyValue};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What to do when both contributions have a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

impl Policy {
    /// The policy for a property, from the TYPE that declares it.
    ///
    /// # Why this reads the declaration instead of the name
    ///
    /// It used to `match` on five hardcoded property names — `content`,
    /// `summary`, `published_at`, `modified_at`, `categories` — which is the
    /// article's vocabulary written down a second time, in code, where a type
    /// declared at runtime cannot reach it. An agent could add a `person` with
    /// a `biography`, and it would fall off the end of that match to `Keep`:
    /// storable, queryable, and never merged, however truncated the first
    /// contribution was. Every branch of that match was also re-deriving from a
    /// name something the declaration already states.
    ///
    /// So it is derived, and the derivation is the same three questions the
    /// branches were answering:
    ///
    /// - **Is it a list?** `many` — take both sides, without duplicates.
    /// - **Is it prose?** [`PropertyKind::Text`] — a later contribution may be
    ///   the body a feed truncated, so take the longer one when what is there
    ///   looks cut off. `String` is a byline or a language tag, where longer is
    ///   not better.
    /// - **Is it a time?** [`PropertyKind::Datetime`] — the earliest, because a
    ///   second downloader seeing a story later has not moved when it appeared.
    ///
    /// Everything else keeps what it has and fills what it lacks: a second
    /// contribution supplies what is missing, it does not overrule.
    ///
    /// # The one thing a kind cannot say
    ///
    /// `published_at` and `modified_at` are both `Datetime` and want opposite
    /// answers — when the story appeared cannot move, while the last time
    /// anybody changed it only moves forward. No property of a datetime
    /// distinguishes them, so [`PropertyDef::merge`] declares it, and the
    /// declaration wins over the derivation. That field exists for exactly this
    /// case and should stay rare: a policy that has to be written down is one
    /// the type is not describing well enough.
    pub fn for_property(def: &PropertyDef) -> Policy {
        if let Some(declared) = def.merge {
            return declared;
        }
        if def.many {
            return Policy::Union;
        }
        match def.kind {
            PropertyKind::Text => Policy::Longer,
            PropertyKind::Datetime => Policy::Earliest,
            _ => Policy::Keep,
        }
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

/// Fold `from` into `into`, property by property, according to `type_`.
///
/// `into` is what is already known — the stored object, or the first
/// contribution. Nothing is ever removed: a merge can only add or improve.
///
/// `type_` is the declaring type's properties, which is what decides each
/// property's policy. Passing them rather than looking up a name is the whole
/// point: an object of any type merges by what its type SAYS, so a `person`
/// declared at runtime gets the same treatment `article` was given in code.
/// A property the type does not declare cannot normally be here —
/// `Catalog::object` refuses one — and is kept rather than guessed at.
pub fn merge_properties(
    into: &mut BTreeMap<String, PropertyValue>,
    from: BTreeMap<String, PropertyValue>,
    type_: &[PropertyDef],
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

        let policy = type_
            .iter()
            .find(|d| d.name == name)
            .map_or(Policy::Keep, Policy::for_property);

        match policy {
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
                let take = match policy {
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
