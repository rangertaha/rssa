//! One normalizer per property kind, and the same one for every type.
//!
//! # What this pins
//!
//! The whole point of keying normalization on a KIND is that the pipeline stops
//! knowing what an article is. `text` is prose whether it is an article's
//! `content`, a company's `about` or a property on a type declared an hour ago,
//! and it gets the same treatment in all three cases.
//!
//! So these tests never name a property. They name a kind and assert what
//! happens to a value of that kind.

use rssa_core::entity::{PropertyKind as K, PropertyValue};
use rssa_plugins::normalizers::{normalize, Context};

fn ctx() -> Context {
    Context {
        base: Some(url::Url::parse("https://example.com/news/story").expect("a base")),
        now: chrono::DateTime::parse_from_rfc3339("2026-09-09T12:00:00Z")
            .expect("a fixed now")
            .with_timezone(&chrono::Utc),
    }
}

fn text(v: Option<PropertyValue>) -> Option<String> {
    match v {
        Some(PropertyValue::Text(s)) => Some(s),
        _ => None,
    }
}

#[test]
fn prose_is_stripped_of_markup_whatever_property_holds_it() {
    let cleaned = text(normalize(
        K::Text,
        "  A <b>mathematician</b>&amp;\n\n  writer.  ",
        &ctx(),
    ));
    assert_eq!(cleaned.as_deref(), Some("A mathematician& writer."));
}

#[test]
fn a_short_value_keeps_its_angle_brackets() {
    // `string` is a byline, a language tag, a category — not prose. Stripping
    // markup from it would eat a name that happens to contain a bracket, and
    // there is no markup to strip in the first place.
    let name = text(normalize(K::String, "  Jane   <Smith>  ", &ctx()));
    assert_eq!(
        name.as_deref(),
        Some("Jane <Smith>"),
        "whitespace is collapsed; the value is not treated as HTML"
    );
}

#[test]
fn a_relative_url_is_resolved_against_the_page_it_came_from() {
    // The reason a base belongs in the context rather than in a later stage:
    // `href="/logo.png"` is correct HTML, and the only moment anything knows
    // which document it is relative to is while that document is in hand.
    assert_eq!(
        text(normalize(K::Url, "/logo.png", &ctx())).as_deref(),
        Some("https://example.com/logo.png")
    );
    assert_eq!(
        text(normalize(K::Url, "../a.png", &ctx())).as_deref(),
        Some("https://example.com/a.png")
    );
    assert_eq!(
        text(normalize(K::Url, "https://cdn.example/x.png", &ctx())).as_deref(),
        Some("https://cdn.example/x.png"),
        "an absolute URL is left alone"
    );
}

#[test]
fn a_url_that_cannot_be_resolved_is_dropped_not_stored() {
    // Absent is visibly absent. A path stored as-is looks like a URL and 404s
    // for whoever finally fetches it, long after the crawl that could have said
    // where it came from has finished.
    let no_base = Context {
        base: None,
        ..ctx()
    };
    assert_eq!(normalize(K::Url, "/logo.png", &no_base), None);
    assert_eq!(normalize(K::Url, "   ", &ctx()), None);
}

#[test]
fn the_date_formats_publishers_actually_emit_all_parse() {
    // RSS 2.0 requires RFC 2822; Atom and JSON Feed use RFC 3339; a `<meta>`
    // tag carrying a bare date is common and dropping it loses a real fact.
    for raw in [
        "2026-03-04T09:30:00Z",
        "Wed, 04 Mar 2026 09:30:00 +0000",
        "2026-03-04",
    ] {
        assert!(
            normalize(K::Datetime, raw, &ctx()).is_some(),
            "`{raw}` is a date a publisher emits and must parse"
        );
    }
    assert_eq!(
        normalize(K::Datetime, "last Tuesday", &ctx()),
        None,
        "what does not parse is dropped rather than stored as prose"
    );
}

#[test]
fn a_date_normalizes_to_one_format_so_two_of_them_compare() {
    let rfc2822 = text(normalize(
        K::Datetime,
        "Wed, 04 Mar 2026 09:30:00 +0000",
        &ctx(),
    ));
    let rfc3339 = text(normalize(K::Datetime, "2026-03-04T09:30:00Z", &ctx()));
    assert_eq!(
        rfc2822, rfc3339,
        "the same instant in two formats must normalize to one string, or \
         merging and deduplication compare unequal values that are equal"
    );
}

#[test]
fn a_date_in_the_future_is_treated_as_a_guess() {
    // Clocks, timezones, and scheduled posts that leaked early. Left alone it
    // sorts above everything real for as long as the guess is wrong.
    let far = text(normalize(K::Datetime, "2027-01-01T00:00:00Z", &ctx()));
    assert_eq!(
        far.as_deref(),
        Some("2026-09-09T12:00:00Z"),
        "a date past the tolerance becomes the moment we saw it"
    );

    // Just inside the tolerance is left alone: a publisher an hour ahead of us
    // is a clock difference, not a guess.
    let soon = text(normalize(K::Datetime, "2026-09-09T18:00:00Z", &ctx()));
    assert_eq!(soon.as_deref(), Some("2026-09-09T18:00:00Z"));
}

#[test]
fn the_scalar_kinds_parse_or_decline() {
    assert_eq!(
        normalize(K::Int, " 42 ", &ctx()),
        Some(PropertyValue::Int(42))
    );
    assert_eq!(normalize(K::Int, "forty-two", &ctx()), None);
    assert_eq!(
        normalize(K::Float, "1.5", &ctx()),
        Some(PropertyValue::Float(1.5))
    );
    for yes in ["true", "TRUE", "yes", "1"] {
        assert_eq!(
            normalize(K::Bool, yes, &ctx()),
            Some(PropertyValue::Bool(true))
        );
    }
    for no in ["false", "no", "0"] {
        assert_eq!(
            normalize(K::Bool, no, &ctx()),
            Some(PropertyValue::Bool(false))
        );
    }
    assert_eq!(
        normalize(K::Bool, "maybe", &ctx()),
        None,
        "a value that is not a boolean is not silently false"
    );
}

#[test]
fn a_url_is_canonical_because_it_is_the_items_identity() {
    // The key is computed from the normalized item, so two spellings of one
    // URL have to meet HERE — a tracking parameter, an upper-case host, a
    // fragment or a trailing slash is a story stored twice otherwise.
    let spelled = [
        "https://Example.com/news/story/?utm_source=rss&utm_medium=feed#top",
        "https://example.com/news/story",
        "https://example.com/news/story/",
        "HTTPS://EXAMPLE.COM/news/story?fbclid=abc",
    ];
    for raw in spelled {
        assert_eq!(
            text(normalize(K::Url, raw, &ctx())).as_deref(),
            Some("https://example.com/news/story"),
            "`{raw}` must canonicalize to one string"
        );
    }

    // A parameter that is part of the document's address stays.
    assert_eq!(
        text(normalize(
            K::Url,
            "https://example.com/story?id=42&utm_campaign=x",
            &ctx()
        ))
        .as_deref(),
        Some("https://example.com/story?id=42")
    );

    // Only http(s) has a host to lowercase and a query to strip; anything
    // else is returned as it came.
    assert_eq!(
        text(normalize(K::Url, "mailto:News@Example.com", &ctx())).as_deref(),
        Some("mailto:News@Example.com")
    );
}
