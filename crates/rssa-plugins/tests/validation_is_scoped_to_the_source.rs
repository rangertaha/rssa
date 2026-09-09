//! An object is judged against what its own source publishes.
//!
//! # The case this is written for
//!
//! A site's terms-and-conditions page goes through the same extraction rules
//! as its articles, and the rules mostly work — there is an `<h1>`, there is an
//! `og:title`, there is body text. So it becomes an article and is stored as
//! one, indistinguishable from news in every listing after.
//!
//! The catalog cannot catch it. The object is valid: every property is
//! declared, every required one present. It is not a schema failure, it is a
//! page that is not the kind of thing this source publishes — and the only
//! thing that knows what this source publishes is what it has already
//! published.

use rssa_core::model::Object;
use rssa_plugins::stages::validate::{judge, Options, Profile, Verdict};

fn object(properties: &[(&str, &str)]) -> Object {
    let mut object = Object::empty("article");
    for (name, value) in properties {
        object.set_text(name, value.to_string());
    }
    object
}

/// What this source's articles look like: all of them carry these four.
fn articles(n: usize) -> Vec<Object> {
    (0..n)
        .map(|i| {
            object(&[
                ("title", &format!("Story {i}")),
                ("url", &format!("https://example.com/news/{i}")),
                ("published_at", "2026-03-04T09:30:00Z"),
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
            assert!(missing.contains(&"published_at".to_string()));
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
        ("published_at", "2026-03-04T09:30:00Z"),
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
fn the_profile_is_over_whatever_the_type_declares() {
    // No property is named anywhere in the judgement. The profile is built
    // from the properties the objects actually have, so this works for a type
    // nobody wrote a stage for — it does not know an article has a
    // `published_at`, it knows this source's objects nearly all have one.
    let mut people: Vec<Object> = (0..40)
        .map(|i| {
            let mut o = Object::empty("person");
            o.set_text("full_name", format!("Person {i}"));
            o.set_text("homepage", format!("https://example.com/p/{i}"));
            o.set_text("bio", "A biography.");
            o
        })
        .collect();

    // One with nothing but a name.
    let bare = {
        let mut o = Object::empty("person");
        o.set_text("full_name", "Nobody");
        o
    };
    people.push(bare.clone());

    let profile = Profile::of(&people[..40]);
    match judge(&profile, &bare, &Options::default()) {
        Verdict::Suspect { missing } => {
            assert_eq!(missing, vec!["bio".to_string(), "homepage".to_string()])
        }
        Verdict::Ok => panic!("the same rule must work on a type it was not written for"),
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
        ("published_at", "2026-03-04T09:30:00Z"),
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
