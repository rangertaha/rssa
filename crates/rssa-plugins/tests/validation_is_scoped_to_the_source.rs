//! An object is judged against what its own source publishes.
//!
//! # The case this is written for
//!
//! A site's terms-and-conditions page goes through the same extraction rules
//! as its articles, and the rules mostly work — there is an `<h1>`, there is an
//! `og:title`, there is body text. So it becomes an article and is stored as
//! one, indistinguishable from news in every listing after.
//!
//! Nothing in the shape catches it. The event is well-formed: every field is
//! declared, every required one present. It is not a schema failure, it is a
//! page that is not the kind of thing this source publishes — and the only
//! thing that knows what this source publishes is what it has already
//! published.

use rssa_core::model::{DomainId, Event, UriId};
use rssa_plugins::stages::validate::{judge, Options, Profile, Verdict};

fn object(fields: &[(&str, &str)]) -> Event {
    let mut e = Event::new(UriId::new("u"), DomainId::new("d"), chrono::Utc::now());
    for (name, value) in fields {
        match *name {
            "title" => e.title = value.to_string(),
            "url" => e.url = value.to_string(),
            "summary" => e.summary = Some(value.to_string()),
            "published" => {
                e.published = chrono::DateTime::parse_from_rfc3339(value)
                    .ok()
                    .map(|d| d.with_timezone(&chrono::Utc))
            }
            other => e.set_text(other, value.to_string()),
        }
    }
    e
}

/// What this source's articles look like: all of them carry these four.
fn articles(n: usize) -> Vec<Event> {
    (0..n)
        .map(|i| {
            object(&[
                ("title", &format!("Story {i}")),
                ("url", &format!("https://example.com/news/{i}")),
                ("published", "2026-03-04T09:30:00Z"),
                ("author", "Jane Smith"),
                ("summary", "A summary."),
            ])
        })
        .collect()
}

#[test]
fn a_page_missing_what_every_sibling_has_is_suspect() {
    // The terms page. It has a title and a URL — the rules found those — and
    // none of the things that make this source's pages articles.
    let terms = object(&[
        ("title", "Terms and Conditions"),
        ("url", "https://example.com/terms"),
    ]);

    let profile = Profile::of(&articles(50));
    match judge(&profile, &terms, &Options::default()) {
        Verdict::Suspect { missing } => {
            assert!(missing.contains(&"published".to_string()));
            assert!(missing.contains(&"author".to_string()));
            assert!(missing.contains(&"summary".to_string()));
        }
        Verdict::Ok => panic!("a page with none of this source's article properties passed"),
    }
}

#[test]
fn a_real_article_passes_even_when_it_is_sparse() {
    // A single missing byline is ordinary. Rejecting real news over it is a
    // worse failure than storing a terms page, so one absence is allowed.
    let sparse = object(&[
        ("title", "Fed holds rates steady"),
        ("url", "https://example.com/news/99"),
        ("published", "2026-03-04T09:30:00Z"),
        ("summary", "A summary."),
    ]);

    let profile = Profile::of(&articles(50));
    assert_eq!(judge(&profile, &sparse, &Options::default()), Verdict::Ok);
}

#[test]
fn a_source_with_too_little_history_judges_nothing() {
    // A profile built from four objects says nothing. Every object passes
    // below the floor, because "this source is new" must not read as "this
    // article is wrong".
    let terms = object(&[("title", "Terms and Conditions")]);
    let profile = Profile::of(&articles(4));

    assert_eq!(
        judge(&profile, &terms, &Options::default()),
        Verdict::Ok,
        "a new source must not have its first pages rejected for being first"
    );
    assert!(profile.sampled < Options::default().min_sample);
}

#[test]
fn the_profile_is_over_whatever_the_source_carries() {
    // No field is named anywhere in the judgement. The profile is built from
    // what this source's events actually carry in `extra`, so a rule an
    // author added yesterday is expected tomorrow.
    let mut sample: Vec<Event> = (0..40)
        .map(|i| {
            let mut e = object(&[("title", &format!("Profile {i}"))]);
            e.set_text("homepage", format!("https://example.com/p/{i}"));
            e.set_text("bio", "A biography.");
            e
        })
        .collect();

    // One with nothing but a title.
    let bare = object(&[("title", "Nobody")]);
    sample.push(bare.clone());

    let profile = Profile::of(&sample[..40]);
    match judge(&profile, &bare, &Options::default()) {
        Verdict::Suspect { missing } => {
            assert_eq!(missing, vec!["bio".to_string(), "homepage".to_string()])
        }
        Verdict::Ok => panic!("the same rule must work on fields it was not written for"),
    }
}

#[test]
fn a_property_most_but_not_all_pages_have_is_still_expected() {
    // "Nearly every" rather than "every": one article with no byline does not
    // stop a byline being what this source publishes.
    let mut sample = articles(49);
    let mut without_author = object(&[
        ("title", "No byline"),
        ("url", "https://example.com/news/x"),
        ("published", "2026-03-04T09:30:00Z"),
        ("summary", "A summary."),
    ]);
    without_author.set_text("extra_marker", "x");
    sample.push(without_author);

    let profile = Profile::of(&sample);
    let expected = profile.expected(0.9);
    assert!(
        expected.contains(&"author"),
        "49 of 50 is what this source publishes: {expected:?}"
    );
    assert!(!expected.contains(&"extra_marker"), "1 of 50 is not");
}
