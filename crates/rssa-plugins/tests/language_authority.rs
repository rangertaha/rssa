//! Which source of truth decides an object's language.
//!
//! # The defect this is written against
//!
//! `whatlang` detects **69 languages**, and there are rather more than 69.
//! Icelandic is not among them — nor Galician, Basque, Albanian, Maltese,
//! Irish, Faroese, Nynorsk. For any of those, detection is not *sometimes*
//! wrong: it is guaranteed to return one of the 69, with a confidence score
//! that measures only which wrong answer fits best.
//!
//! A real crawl of a real Icelandic newspaper filed 48 articles as **Welsh**
//! and 19 as **Tagalog**. Every one of them Icelandic, the site's own
//! `domain.lang` saying `is` the whole time, and nothing anywhere reporting a
//! problem. For a service whose premise is news in every language, that is
//! systematic rather than unlucky — and it makes a language filter worse than
//! useless, because it confidently excludes the right articles.
//!
//! # The rule
//!
//! Order of authority, most specific evidence first:
//!
//! 1. **The feed's own declaration.** The publisher said so, about this feed.
//! 2. **The site's declared language**, from a directory or an operator.
//! 3. **Detection**, which is the fallback for a site nobody has told us about
//!    — and is genuinely good at that.
//!
//! The first two are applied in the merge lane, which can read the store; the
//! `language` stage skips anything that already has a `lang`, which is what
//! makes the layering work with no coordination between them.

use rssa_core::entity::PropertyValue;
use rssa_core::model::{DomainId, Object, ObjectId, UriId};
use rssa_core::plugin::{PipeCtx, Stage};
use rssa_plugins::stages::language::{Language, LanguageOptions};
use std::collections::BTreeMap;

fn object(title: &str, body: &str, lang: Option<&str>) -> Object {
    let mut properties = BTreeMap::from([
        ("title".to_string(), PropertyValue::Text(title.to_string())),
        (
            "url".to_string(),
            PropertyValue::Text("https://e.com/1".into()),
        ),
        ("summary".to_string(), PropertyValue::Text(body.to_string())),
    ]);
    if let Some(lang) = lang {
        properties.insert("lang".to_string(), PropertyValue::Text(lang.to_string()));
    }
    Object {
        id: None::<ObjectId>,
        kind: "article".into(),
        key: "k".into(),
        uri: UriId::new("u"),
        domain: DomainId::new("d"),
        properties,
        property_source: BTreeMap::new(),
        fetched_at: chrono::Utc::now(),
        topics: Vec::new(),
        provenance: Vec::new(),
        read: false,
        starred: false,
        extra: BTreeMap::new(),
    }
}

async fn run(objects: Vec<Object>) -> Vec<Object> {
    let stage = Language::new(LanguageOptions::default());
    let ctx = PipeCtx {
        // The stage makes no requests; the context carries a client because
        // `extract` does.
        http: rssa_plugins::http::build(&rssa_core::config::HttpConfig::default())
            .expect("building a client"),
        cancel: tokio_util::sync::CancellationToken::new(),
        catalog: std::sync::Arc::new(rssa_core::entity::default_catalog()),
    };
    let batch = rssa_core::plugin::Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new("u"),
        objects,
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    };
    stage
        .process(&ctx, batch)
        .await
        .expect("the stage does not fail")
        .objects
}

/// The exact article that was filed as Welsh, from a real crawl of `visir.is`.
///
/// Kept verbatim, soft hyphens and all, because the point is not "Icelandic is
/// hard" — it is that THIS text scores 0.751 as Welsh, which sat comfortably
/// past the old 0.5 default.
const ICELANDIC_TITLE: &str = "Mennta\u{ad}vísinda\u{ad}svið greinir PISA-niður\u{ad}stöður";
const ICELANDIC_BODY: &str = "Árangur íslenskra nemenda í PISA-könnuninni heldur \
    áfram að versna samkvæmt niðurstöðum nýjustu könnunarinnar sem kynntar voru \
    í morgun. Menntavísindasvið Háskóla Íslands kynnir skýrslu sína um \
    niðurstöðurnar og hvað þær þýða fyrir íslenskt skólakerfi á næstu árum.";

#[tokio::test]
async fn the_old_threshold_would_have_accepted_a_wrong_answer() {
    // The evidence for the default, pinned so that lowering it again is a
    // deliberate act with this in front of you.
    //
    // `whatlang::Info::is_reliable()` is exactly `confidence > 0.9`, so 0.5 was
    // accepting answers the library does not stand behind — and for text in a
    // language outside its 69, confidence measures only which wrong answer fits
    // best.
    let permissive = Language::new(LanguageOptions {
        min_confidence: 0.5,
        ..LanguageOptions::default()
    });
    let sample = format!("{ICELANDIC_TITLE} {ICELANDIC_BODY}");

    let loose = permissive.detect(&sample);
    assert!(
        loose.is_some(),
        "at 0.5 this text gets a language, and that is the problem being fixed \
         — if it no longer does, whatlang has changed and the default is worth \
         revisiting"
    );
    assert_ne!(
        loose.as_deref(),
        Some("is"),
        "and it is not Icelandic, because Icelandic is not one of the 69 \
         languages whatlang knows. If it has learned it, check the other \
         hundred-odd it still has not before deciding detection is enough."
    );

    let strict = Language::new(LanguageOptions::default());
    assert_eq!(
        strict.detect(&sample),
        None,
        "at the shipped default the same text is left unlabelled. A missing \
         language is visibly unknown; a wrong one is what `only` filters on, so \
         it silently excludes exactly the articles somebody asked for."
    );
}

#[tokio::test]
async fn a_language_already_set_is_left_alone() {
    // The layering. The merge lane stamps the site's language before the
    // pipeline runs, and this is the property that makes that work: the stage
    // never second-guesses a value that is already there, whether it came from
    // the feed's own `<language>` or from the site's record.
    let out = run(vec![object(ICELANDIC_TITLE, ICELANDIC_BODY, Some("is"))]).await;
    assert_eq!(
        out[0].text("lang"),
        Some("is"),
        "detection must not overrule a declaration. It is a guess about forty \
         characters; a declaration is a publisher saying what they publish."
    );
}

#[tokio::test]
async fn detection_still_answers_for_a_site_nobody_has_declared() {
    // The fallback has to keep working, or the fix trades one systematic gap
    // for another: most domains have no declared language, and detection is
    // genuinely good within its own set.
    let out = run(vec![object(
        "Government announces housing plan",
        "The government announced on Monday a plan to build two hundred \
         thousand homes over the next five years, funded by a levy on empty \
         properties.",
        None,
    )])
    .await;
    assert_eq!(
        out[0].text("lang"),
        Some("en"),
        "stored as BCP-47, like every other language in the system. `whatlang` \
         speaks ISO 639-3, so writing its spelling through gave a corpus where \
         most objects said `en` and the detected ones said `eng` — one property \
         with two alphabets, which filtering hid because it normalises both \
         sides before comparing."
    );
}

#[tokio::test]
async fn a_headline_too_short_to_judge_is_left_unlabelled() {
    // Unchanged behaviour, pinned because the fix above adds a second writer of
    // this property and "unknown" must stay distinguishable from "English".
    let out = run(vec![object("Talks resume", "", None)]).await;
    assert_eq!(
        out[0].text("lang"),
        None,
        "a five-word headline cannot separate Danish from Norwegian, and a \
         guessed language is worse than none: it is what a filter acts on"
    );
}
