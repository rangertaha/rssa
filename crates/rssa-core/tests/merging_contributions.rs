//! Folding a feed item and its article page into one object.
//!
//! Neither source wins. A feed knows the publication date, the guid and the
//! categories; a page knows the full body, the image and the canonical URL —
//! and each is missing what the other has often enough that a
//! "page wins"/"feed wins" rule loses real data on real sites. NPR's text
//! mirror carries no machine-readable date at all; only its feed can date those
//! articles.

use rssa_core::entity::PropertyValue;
use rssa_core::merge::{looks_truncated, merge_properties, policy_for, Policy};
use std::collections::BTreeMap;

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

fn list(items: &[&str]) -> PropertyValue {
    PropertyValue::List(items.iter().map(|s| text(s)).collect())
}

fn map(pairs: &[(&str, PropertyValue)]) -> BTreeMap<String, PropertyValue> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

#[test]
fn the_page_fills_what_the_feed_lacked() {
    let mut object = map(&[("title", text("A story")), ("url", text("https://x/a"))]);
    merge_properties(
        &mut object,
        map(&[
            ("image", text("https://x/lead.jpg")),
            ("author", text("Paul Adams")),
        ]),
    );
    assert_eq!(object.get("image"), Some(&text("https://x/lead.jpg")));
    assert_eq!(object.get("author"), Some(&text("Paul Adams")));
}

#[test]
fn the_feed_keeps_what_the_page_could_not_say() {
    // The NPR case. Its text mirror has no machine-readable date, so a page
    // contribution carries none — and must not erase the feed's.
    let mut object = map(&[
        ("published_at", text("2026-09-08T09:00:00+00:00")),
        ("guid", text("urn:uuid:1234")),
    ]);
    merge_properties(&mut object, map(&[("title", text("A story"))]));
    assert_eq!(
        object.get("published_at"),
        Some(&text("2026-09-08T09:00:00+00:00"))
    );
    assert_eq!(object.get("guid"), Some(&text("urn:uuid:1234")));
}

#[test]
fn a_second_opinion_does_not_overrule_a_good_value() {
    // `Keep` is the default for a reason: a page's `<h1>` is not a better title
    // than the one the publisher put in their own feed.
    let mut object = map(&[("title", text("The title the feed gave"))]);
    merge_properties(&mut object, map(&[("title", text("A subheading"))]));
    assert_eq!(object.get("title"), Some(&text("The title the feed gave")));
}

#[test]
fn an_empty_contribution_never_erases_anything() {
    let mut object = map(&[("author", text("Paul Adams"))]);
    merge_properties(&mut object, map(&[("author", text("   "))]));
    assert_eq!(object.get("author"), Some(&text("Paul Adams")));
}

#[test]
fn a_truncated_body_is_replaced_by_the_full_one() {
    // What the whole mechanism is for: a feed that ships a teaser, and the page
    // that has the article.
    let mut object = map(&[("content", text("The first paragraph and then… Read more"))]);
    merge_properties(
        &mut object,
        map(&[(
            "content",
            text("The first paragraph and then the rest of a real article, ending properly."),
        )]),
    );
    assert!(object
        .get("content")
        .and_then(|v| match v {
            PropertyValue::Text(t) => Some(t.contains("ending properly")),
            _ => None,
        })
        .unwrap_or(false));
}

#[test]
fn a_complete_body_is_not_replaced_by_a_longer_one() {
    // THE failure `Longer` invites. A page's extracted content carries the nav,
    // a cookie banner and a related-stories rail, so it is longer than a clean
    // `<content:encoded>` — and "longest wins" would trade the good text for
    // the furniture, on every feed that ships full content.
    let complete = "A whole article from the feed, with every paragraph, ending in a full stop.";
    let mut object = map(&[("content", text(complete))]);
    merge_properties(
        &mut object,
        map(&[(
            "content",
            text(
                "Skip to content. Menu. Search. A whole article from the feed, with every \
                  paragraph, ending in a full stop. Related stories. Sign up. Cookie notice.",
            ),
        )]),
    );
    assert_eq!(object.get("content"), Some(&text(complete)));
}

#[test]
fn publication_keeps_the_earliest_and_revision_the_latest() {
    // Opposite rules, and both are about what the field means: a story appeared
    // once and cannot appear again, while a revision is the most recent change.
    let mut object = map(&[
        ("published_at", text("2026-09-08T09:00:00+00:00")),
        ("modified_at", text("2026-09-08T10:00:00+00:00")),
    ]);
    merge_properties(
        &mut object,
        map(&[
            ("published_at", text("2026-09-08T11:00:00+00:00")),
            ("modified_at", text("2026-09-08T19:00:00+00:00")),
        ]),
    );
    assert_eq!(
        object.get("published_at"),
        Some(&text("2026-09-08T09:00:00+00:00"))
    );
    assert_eq!(
        object.get("modified_at"),
        Some(&text("2026-09-08T19:00:00+00:00"))
    );
}

#[test]
fn an_earlier_publication_date_from_the_page_wins() {
    let mut object = map(&[("published_at", text("2026-09-08T11:00:00+00:00"))]);
    merge_properties(
        &mut object,
        map(&[("published_at", text("2026-09-08T09:00:00+00:00"))]),
    );
    assert_eq!(
        object.get("published_at"),
        Some(&text("2026-09-08T09:00:00+00:00"))
    );
}

#[test]
fn an_unparseable_date_does_not_replace_a_good_one() {
    let mut object = map(&[("published_at", text("2026-09-08T09:00:00+00:00"))]);
    merge_properties(
        &mut object,
        map(&[("published_at", text("Tuesday, September 8, 2026"))]),
    );
    assert_eq!(
        object.get("published_at"),
        Some(&text("2026-09-08T09:00:00+00:00"))
    );
}

#[test]
fn categories_from_both_sources_are_kept() {
    // The feed's sections and the page's tags are both real, and picking one
    // source throws half the vocabulary away.
    let mut object = map(&[("categories", list(&["World", "Middle East"]))]);
    merge_properties(
        &mut object,
        map(&[("categories", list(&["Middle East", "Sanctions"]))]),
    );
    let PropertyValue::List(values) = object.get("categories").expect("categories") else {
        panic!("categories must stay a list")
    };
    let got: Vec<&str> = values
        .iter()
        .filter_map(|v| match v {
            PropertyValue::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(got.len(), 3, "united, not duplicated: {got:?}");
    assert!(got.contains(&"World") && got.contains(&"Sanctions"));
}

#[test]
fn a_single_category_written_as_text_still_unions() {
    // A `many` property filled by one rule arrives as `Text`; the merge lane
    // writes `List`. Both have to union, or the shape decides the outcome.
    let mut object = map(&[("categories", text("World"))]);
    merge_properties(&mut object, map(&[("categories", text("Politics"))]));
    let PropertyValue::List(values) = object.get("categories").expect("categories") else {
        panic!("a union must produce a list")
    };
    assert_eq!(values.len(), 2);
}

#[test]
fn the_policies_are_the_ones_the_merge_lane_already_reasoned_to() {
    assert_eq!(policy_for("content"), Policy::Longer);
    assert_eq!(policy_for("summary"), Policy::Longer);
    assert_eq!(policy_for("published_at"), Policy::Earliest);
    assert_eq!(policy_for("modified_at"), Policy::Latest);
    assert_eq!(policy_for("categories"), Policy::Union);
    assert_eq!(policy_for("guid"), Policy::Keep);
    assert_eq!(policy_for("title"), Policy::Keep);
}

#[test]
fn truncation_is_recognised_by_its_marks() {
    for cut in [
        "The first paragraph and then… Read more",
        "The first paragraph […]",
        "It began well and then just stopped mid",
        "A teaser...",
        "",
    ] {
        assert!(looks_truncated(cut), "{cut:?} looks truncated");
    }
    for whole in [
        "A complete sentence.",
        "A question?",
        "<p>Markup that closes properly.</p>",
        "He said \"that is all\"",
    ] {
        assert!(!looks_truncated(whole), "{whole:?} is complete");
    }
}

#[test]
fn a_complete_body_is_recognised_in_scripts_that_do_not_end_in_a_full_stop() {
    // The same protection as `a_complete_body_is_not_replaced_by_a_longer_one`,
    // for the articles it did not cover.
    //
    // `looks_truncated` decides whether a longer scrape may replace what is
    // there, and it decided by looking for ASCII terminal punctuation. A
    // complete Chinese article ends in `。`, a Hindi one in `।`, and neither is
    // a full stop — so every one of them was declared truncated, and the
    // nav-and-cookie-banner version of the page replaced the clean body. The
    // English protection worked; the failure was silent everywhere else.
    let complete = [
        // Chinese, ending in an ideographic full stop.
        "这是一篇完整的文章，每一段都在这里。",
        // Japanese, ending in reported speech.
        "これは完全な記事です「引用はここで終わる」",
        // Hindi, ending in a danda.
        "यह एक पूरा लेख है।",
        // English wire copy. This ending is not unusual, it is the house style
        // of two of the largest news agencies in the world.
        "Talks continued into the evening. (Reporting by Ali Sawafta; Editing by Ros Russell)",
    ];

    for body in complete {
        let mut object = map(&[("content", text(body))]);
        merge_properties(
            &mut object,
            map(&[(
                "content",
                text(&format!(
                    "Skip to content. Menu. Search. {body} Related stories. Sign up."
                )),
            )]),
        );
        assert_eq!(
            object.get("content"),
            Some(&text(body)),
            "`{body}` is a finished article and must not be replaced by a \
             longer scrape of the page it came from"
        );
    }
}

#[test]
fn a_genuinely_truncated_body_is_still_replaced() {
    // The other direction, so widening the terminal-punctuation set cannot
    // have turned the feature off: a feed teaser that stops mid-sentence is
    // exactly what the page's fuller text is for.
    let teaser = "The council met on Tuesday to discuss the proposal, which would";
    let full = "The council met on Tuesday to discuss the proposal, which would \
                rezone the eastern quarter for housing.";
    let mut object = map(&[("content", text(teaser))]);
    merge_properties(&mut object, map(&[("content", text(full))]));
    assert_eq!(object.get("content"), Some(&text(full)));
}
