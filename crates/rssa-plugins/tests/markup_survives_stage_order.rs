//! The markup side channel reaches `fields` whatever order the stages run in.
//!
//! # The failure this is written against
//!
//! `extract` fetches an article and keeps only its readable TEXT. Every rule
//! that reads a page needs the tags — `meta[property="og:title"]`,
//! `link[rel="canonical"]`, the JSON-LD in a `<script>` — so `Batch::markup`
//! carries the fetched HTML from `extract` to `fields`. That field exists
//! because without it, running `extract` before `fields` handed the rules prose
//! and they silently matched nothing on every article for ever.
//!
//! It was keyed by `Object::key`, which exactly one stage writes:
//! `fingerprint`. So with `extract` before `fingerprint` the key was empty,
//! `extract` dropped the markup it had just paid a request for without a word,
//! and `fields` fell back to the prose — reproducing, in full, the failure the
//! field was added to prevent.
//!
//! Nothing caught it. The stage-order validator checks `dedupe` against
//! `fingerprint` and says in a comment that `dedupe` "is the only stage that
//! READS the identity", which stopped being true when this side channel was
//! added. It is keyed by URL now, so there is nothing left to order wrongly.

use rssa_core::model::Object;
use rssa_core::plugin::Batch;

fn catalog() -> rssa_core::entity::Catalog {
    rssa_core::entity::default_catalog()
}

fn article(url: &str) -> Object {
    let mut object = Object::empty("article");
    object.set_text("url", url.to_string());
    object
}

#[test]
fn the_markup_key_does_not_depend_on_the_fingerprint() {
    // An object as it exists BEFORE `fingerprint` has run: no key at all.
    let object = article("https://example.com/story");
    assert!(
        object.key.is_empty(),
        "the premise: only `fingerprint` writes a key, and it has not run"
    );

    assert_eq!(
        Batch::markup_key(&object, &catalog()),
        "https://example.com/story",
        "the key must come from something present at every point in the \
         pipeline — an empty key silently discards the fetched page"
    );
}

#[test]
fn what_extract_writes_is_what_fields_reads() {
    // The two ends of the channel, through the one function, so they cannot
    // disagree about what the key is.
    let object = article("https://example.com/story");

    let mut batch = Batch {
        run_id: uuid::Uuid::nil(),
        uri: rssa_core::model::UriId::new("u"),
        objects: vec![object],
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    };

    // What `extract` does with a page it fetched.
    let written = Batch::markup_key(&batch.objects[0], &catalog()).to_string();
    assert!(!written.is_empty(), "there is a key to write under");
    batch
        .markup
        .insert(written, "<html><meta property=\"og:title\"></html>".into());

    // What `fields` does looking for it.
    assert!(
        batch
            .markup
            .contains_key(Batch::markup_key(&batch.objects[0], &catalog())),
        "the fetched page must be findable by the stage that needs its tags"
    );
}

#[test]
fn a_fingerprinted_object_is_found_by_the_same_key() {
    // And the key must not change once `fingerprint` HAS run, or the channel
    // would break in the ordinary chain instead of the unusual one.
    let mut object = article("https://example.com/story");
    let before = Batch::markup_key(&object, &catalog()).to_string();
    object.key = "a-computed-fingerprint".into();
    assert_eq!(Batch::markup_key(&object, &catalog()), before);
}
