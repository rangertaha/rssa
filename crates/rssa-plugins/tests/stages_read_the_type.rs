//! A stage handles a type it was never written for.
//!
//! # What this is really testing
//!
//! Every stage's questions are about a property's ROLE or its SHAPE — which
//! one holds this object's own address, which hold prose worth cleaning, which
//! holds the language. Those were answered by spelling `"url"`, `"content"`
//! and `"lang"` out, which quietly made the whole pipeline article-only: an
//! agent could declare a type, store objects of it, query them — and every
//! stage would step over them without a word.
//!
//! The column binding already answers all three, and is already in the
//! database. `article.url` and `person.homepage` both bind `Column::Url`;
//! `article.title` and `person.full_name` both bind `Column::Title`;
//! `article.summary` and `person.bio` both bind `Column::Summary`. So the eight
//! bindable columns are a vocabulary of roles that any type maps itself onto,
//! and a stage asks the catalog rather than knowing a name.
//!
//! `person` is used here precisely because it names NOTHING the way an article
//! does. If a stage still works on it, it is not reading a name.

use rssa_core::entity::Column;
use rssa_core::model::{Object, UriId};
use rssa_core::plugin::{Batch, PipeCtx, Stage};
use std::sync::Arc;

fn catalog() -> Arc<rssa_core::entity::Catalog> {
    Arc::new(rssa_core::entity::default_catalog())
}

fn ctx() -> PipeCtx {
    PipeCtx {
        http: rssa_plugins::http::build(&rssa_core::config::HttpConfig::default())
            .expect("a client"),
        cancel: tokio_util::sync::CancellationToken::new(),
        catalog: catalog(),
    }
}

fn batch(objects: Vec<Object>) -> Batch {
    Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new("u"),
        objects,
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    }
}

/// A `person`, whose properties are named nothing like an article's.
fn person() -> Object {
    let mut object = Object::empty("person");
    object.set_text("full_name", "Ada Lovelace");
    object.set_text("homepage", "https://example.com/people/ada");
    object
}

#[test]
fn the_roles_a_person_declares_are_the_ones_the_stages_ask_for() {
    // The premise, stated once so a failure below is not mysterious.
    let catalog = catalog();
    assert_eq!(catalog.role("person", Column::Url), Some("homepage"));
    assert_eq!(catalog.role("person", Column::Title), Some("full_name"));
    assert_eq!(catalog.role("person", Column::Summary), Some("bio"));
    assert_eq!(catalog.role("article", Column::Url), Some("url"));
    assert_eq!(catalog.role("article", Column::Title), Some("title"));
}

#[tokio::test]
async fn normalize_cleans_a_person_and_resolves_its_urls() {
    use rssa_plugins::stages::normalize::{Normalize, NormalizeOptions};

    let mut object = person();
    // Prose with markup in it, in the property `person` calls its summary.
    object.set_text("bio", "  A <b>mathematician</b>&amp;\n\n  writer.  ");

    let out = Normalize::new(NormalizeOptions::default())
        .process(&ctx(), batch(vec![object]))
        .await
        .expect("the stage runs");

    assert_eq!(
        out.objects[0].text("bio"),
        Some("A mathematician& writer."),
        "`bio` is this type's prose and must be cleaned like an article's \
         summary — the stage cleaned `summary` by name and left this untouched"
    );
}

#[tokio::test]
async fn language_detects_from_the_property_the_type_calls_prose() {
    use rssa_plugins::stages::language::{Language, LanguageOptions};

    let mut object = person();
    object.set_text(
        "bio",
        "Une mathématicienne britannique connue pour ses travaux sur la machine \
         analytique de Charles Babbage, dont elle a décrit le fonctionnement.",
    );

    let out = Language::new(LanguageOptions::default())
        .process(&ctx(), batch(vec![object]))
        .await
        .expect("the stage runs");

    // `person` binds no `Column::Lang`, so there is nowhere to record one and
    // the stage must leave the object alone rather than inventing a property.
    assert!(
        out.objects[0].text("lang").is_none(),
        "a type with no language role gets no language property invented for it"
    );
    assert_eq!(out.objects.len(), 1, "and is not dropped for lacking one");
}

#[tokio::test]
async fn fingerprint_identifies_a_person_by_the_address_it_declares() {
    use rssa_plugins::stages::fingerprint::{Fingerprint, FingerprintOptions};

    let out = Fingerprint::new(FingerprintOptions::default())
        .process(&ctx(), batch(vec![person()]))
        .await
        .expect("the stage runs");

    let key = &out.objects[0].key;
    assert!(!key.is_empty(), "a person must get an identity");

    // The identity is the `homepage`, so two objects with the same homepage are
    // one person and a different homepage is a different person. Named `url`,
    // the stage found nothing and fell back to hashing the title and date —
    // which would make two people sharing a name the same record.
    let mut elsewhere = person();
    elsewhere.set_text("homepage", "https://example.com/people/ada-l");
    let other = Fingerprint::new(FingerprintOptions::default())
        .process(&ctx(), batch(vec![elsewhere]))
        .await
        .expect("the stage runs");

    assert_ne!(
        key, &other.objects[0].key,
        "two addresses are two people; falling back to the name would merge \
         everyone who shares one"
    );
}
