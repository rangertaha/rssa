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
//! It was keyed by `Object::key`, which at the time exactly one stage wrote:
//! `fingerprint`. So with `extract` before `fingerprint` the key was empty,
//! `extract` dropped the markup it had just paid a request for without a word,
//! and `fields` fell back to the prose — reproducing, in full, the failure the
//! field was added to prevent.
//!
//! Nothing caught it. The stage-order validator checked `dedupe` against
//! `fingerprint` and said in a comment that `dedupe` "is the only stage that
//! READS the identity", which stopped being true when this side channel was
//! added. It is keyed by URL now, so there is nothing left to order wrongly —
//! and the key is set before the pipeline runs at all, so no stage can see an
//! object without one. Both halves are pinned: the channel does not read the
//! key, and it does not change when the key is present.

use rssa_core::model::Object;
use rssa_core::plugin::Batch;

fn article(url: &str) -> Object {
    let mut object = Object::empty("article");
    object.set_text("url", url.to_string());
    object
}

#[test]
fn the_markup_key_does_not_depend_on_the_key() {
    // An object with no key at all — what a stage would have seen when the
    // key was a stage's to write.
    let object = article("https://example.com/story");
    assert!(object.key.is_empty(), "the premise: nothing has set a key");

    assert_eq!(
        Batch::markup_key(&object),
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
        domain: rssa_core::model::DomainId::new("d"),
        objects: vec![object],
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    };

    // What `extract` does with a page it fetched.
    let written = Batch::markup_key(&batch.objects[0]).to_string();
    assert!(!written.is_empty(), "there is a key to write under");
    batch
        .markup
        .insert(written, "<html><meta property=\"og:title\"></html>".into());

    // What `fields` does looking for it.
    assert!(
        batch
            .markup
            .contains_key(Batch::markup_key(&batch.objects[0])),
        "the fetched page must be findable by the stage that needs its tags"
    );
}

#[test]
fn a_keyed_object_is_found_by_the_same_key() {
    // And the key must not change once the object HAS one, or the channel
    // would break in the ordinary chain instead of the unusual one.
    let mut object = article("https://example.com/story");
    let before = Batch::markup_key(&object).to_string();
    object.key = "a-computed-fingerprint".into();
    assert_eq!(Batch::markup_key(&object), before);
}
