//! Rules are a priority chain per property, not a scoring contest.
//!
//! Rules that assign one field are sorted by priority and run in turn **until
//! one yields meaningful data**. The first that does wins; the rest are never
//! evaluated.
//!
//! Two things here are easy to get wrong in a way that looks fine:
//!
//! - **The short-circuit.** A chain that evaluates every rule and then picks
//!   the highest-priority match produces the same answer as one that stops
//!   early, on every input where the highest-priority rule matches. The
//!   difference only shows when a high-priority rule matches something
//!   *worthless* — which is exactly when a fallback chain earns its keep.
//! - **Validation.** A selector can be right about where a value lives and
//!   wrong about what it found. Without a check, `.byline` on a page with no
//!   byline stores a share prompt as the author.

use rssa_core::model::{ExtractRule, ItemField, RuleKind};
use rssa_plugins::stages::fields;

/// A leaf rule assigning `field`.
fn rule(value: &str, field: ItemField, priority: i32) -> ExtractRule {
    ExtractRule {
        field: Some(field),
        kind: RuleKind::Css,
        value: value.into(),
        priority,
        validation: None,
        rules: Vec::new(),
    }
}

fn validated(value: &str, field: ItemField, priority: i32, pattern: &str) -> ExtractRule {
    ExtractRule {
        validation: Some(pattern.into()),
        ..rule(value, field, priority)
    }
}

/// The author a chain settles on for `document`.
fn author_from(rules: &[ExtractRule], document: &str) -> Option<String> {
    fields::extract_for_test(rules, document)
        .get(&ItemField::Author)
        .cloned()
}

const PAGE: &str = r#"
  <article>
    <div class="byline">Share this story</div>
    <div class="author-card"><span class="name">Jane Smith</span></div>
  </article>
  <meta name="author" content="J. Smith">
"#;

#[test]
fn the_highest_priority_rule_that_matches_wins() {
    // BOTH selectors match meaningfully, and the winner is declared SECOND.
    // That is what makes this test able to fail: if priority were ignored and
    // declaration order used, `.byline` would win with "Share this story".
    let rules = vec![
        rule(".byline", ItemField::Author, 0),
        rule(".author-card .name", ItemField::Author, 10),
    ];
    assert_eq!(
        author_from(&rules, PAGE).as_deref(),
        Some("Jane Smith"),
        "priority decides, not the order the rules happen to be written in"
    );
}

#[test]
fn declaration_order_breaks_a_tie() {
    let rules = vec![
        rule(".author-card .name", ItemField::Author, 0),
        rule(".byline", ItemField::Author, 0),
    ];
    assert_eq!(
        author_from(&rules, PAGE).as_deref(),
        Some("Jane Smith"),
        "equal priorities must run in declaration order, so a rule set that \
         sets no priorities behaves as a plain ordered list"
    );
}

#[test]
fn a_rule_whose_value_fails_validation_falls_through_to_the_next() {
    // `.byline` matches — it is on the page — but what it found is a share
    // prompt, not a name. This is the case the whole mechanism exists for: the
    // selector is right about where and wrong about what.
    let rules = vec![
        validated(".byline", ItemField::Author, 10, r"^[A-Z][a-z]+ [A-Z]"),
        rule(".author-card .name", ItemField::Author, 5),
    ];

    assert_eq!(
        author_from(&rules, PAGE).as_deref(),
        Some("Jane Smith"),
        "a match that fails its validation regex must be treated as no match at \
         all, so the chain continues — otherwise `Share this story` is stored \
         as the author, confidently"
    );
}

#[test]
fn a_rule_that_matches_nothing_falls_through() {
    let rules = vec![
        rule(".absent", ItemField::Author, 10),
        rule(".author-card .name", ItemField::Author, 0),
    ];
    assert_eq!(author_from(&rules, PAGE).as_deref(), Some("Jane Smith"));
}

#[test]
fn an_empty_match_is_not_meaningful() {
    let page = "<div class='byline'>   </div><div class='alt'>Jane Smith</div>";
    let rules = vec![
        rule(".byline", ItemField::Author, 10),
        rule(".alt", ItemField::Author, 0),
    ];
    assert_eq!(
        author_from(&rules, page).as_deref(),
        Some("Jane Smith"),
        "a selector that matched an empty element found the place, not the value"
    );
}

#[test]
fn the_whole_chain_failing_leaves_the_field_alone() {
    let rules = vec![
        rule(".absent", ItemField::Author, 10),
        validated(".byline", ItemField::Author, 0, r"^\d+$"),
    ];
    assert_eq!(
        author_from(&rules, PAGE),
        None,
        "when nothing in the chain yields a usable value the field must keep \
         whatever the feed sent, not be blanked"
    );
}

#[test]
fn priorities_are_per_property() {
    let rules = vec![
        rule(".author-card .name", ItemField::Author, 0),
        rule(".absent-title", ItemField::Title, 99),
        rule("article .byline", ItemField::Title, 1),
    ];
    let out = fields::extract_for_test(&rules, PAGE);

    assert_eq!(
        out.get(&ItemField::Author).map(String::as_str),
        Some("Jane Smith"),
        "a high priority on a title rule must not affect the author chain"
    );
    assert_eq!(
        out.get(&ItemField::Title).map(String::as_str),
        Some("Share this story"),
        "each field's chain is ordered and short-circuited on its own"
    );
}

#[test]
fn an_invalid_validation_regex_is_refused_at_authoring_time() {
    let rules = vec![validated(".byline", ItemField::Author, 0, "(unclosed")];
    let err = fields::validate(&rules).expect_err("an uncompilable pattern must be refused");
    assert!(
        err.contains("validation regex"),
        "the message must name what is wrong, got: {err}"
    );
}

#[test]
fn a_priority_on_a_narrowing_rule_is_refused() {
    // A rule with children assigns nothing, so its priority orders nothing.
    // Written on the parent it reads as though it covers the children.
    let rules = vec![ExtractRule {
        field: None,
        kind: RuleKind::Css,
        value: "article".into(),
        priority: 5,
        validation: None,
        rules: vec![rule(".name", ItemField::Author, 0)],
    }];
    let err = fields::validate(&rules).expect_err("a priority on a parent must be refused");
    assert!(err.contains("priority"), "got: {err}");
}
