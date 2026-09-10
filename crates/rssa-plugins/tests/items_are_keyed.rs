//! An item's key: stable across polls, distinct across stories.
//!
//! # Why this is an item's and not a stage's
//!
//! The key used to be computed by a `fingerprint` stage on objects and
//! compared by a `dedupe` stage after it, which meant every stage between
//! the merge and `dedupe` ran on items about to be discarded — on a feed
//! polled hourly, almost all of them. It is computed on the ITEM now, from
//! values the normalizers have already settled, and the assembly drops what
//! this URI has already stored before anything becomes an object.
//!
//! These pin the rules the key is made of. Changing any of them changes every
//! stored key, which is an article stored twice on the next poll — so a test
//! here failing is a question, not a nuisance.

use rssa_core::model::UriId;
use rssa_plugins::item::{key, Identity, Item};

fn uri() -> UriId {
    UriId::new("feed-a")
}

fn article() -> Item {
    Item::new("article").with("title", "Fed holds rates steady")
}

#[test]
fn the_url_identifies_a_story_across_feeds() {
    let a = key(
        &article().with("url", "https://example.com/story"),
        &UriId::new("feed-a"),
        &Identity::default(),
    );
    let b = key(
        &article().with("url", "https://example.com/story"),
        &UriId::new("feed-b"),
        &Identity::default(),
    );
    assert_eq!(
        a, b,
        "one story should be one object, whichever feed carried it"
    );
    assert_eq!(a.len(), 64, "a blake3 hex digest");
}

#[test]
fn two_stories_never_collide() {
    let a = key(
        &article().with("url", "https://example.com/a"),
        &uri(),
        &Identity::default(),
    );
    let b = key(
        &article().with("url", "https://example.com/b"),
        &uri(),
        &Identity::default(),
    );
    assert_ne!(a, b);
}

#[test]
fn a_bare_guid_is_scoped_to_its_feed() {
    // RSS only requires a guid to be unique within one feed, so `1234` from
    // two publishers is two stories. Hashing it unscoped made them one, and
    // whichever arrived second was silently dropped.
    let a = key(
        &article().with("guid", "1234"),
        &UriId::new("feed-a"),
        &Identity::default(),
    );
    let b = key(
        &article().with("guid", "1234"),
        &UriId::new("feed-b"),
        &Identity::default(),
    );
    assert_ne!(a, b, "a bare token means nothing outside its feed");
}

#[test]
fn a_guid_with_a_scheme_is_global() {
    // An Atom `<id>` is required to be a universally unique IRI, and a
    // publisher's main feed and section feed carry the same one for the same
    // story. Scoping it would store that story twice.
    for id in [
        "tag:example.com,2026:1",
        "urn:uuid:6e8bc430-9c3a-11d9-9669-0800200c9a66",
    ] {
        let a = key(
            &article().with("guid", id),
            &UriId::new("feed-a"),
            &Identity::default(),
        );
        let b = key(
            &article().with("guid", id),
            &UriId::new("feed-b"),
            &Identity::default(),
        );
        assert_eq!(a, b, "`{id}` identifies the story itself");
    }
}

#[test]
fn the_url_wins_over_the_guid_unless_told_otherwise() {
    let with_url = article()
        .with("url", "https://example.com/story")
        .with("guid", "https://example.com/story?guid=1");
    let by_url = key(
        &article().with("url", "https://example.com/story"),
        &uri(),
        &Identity::default(),
    );
    assert_eq!(key(&with_url, &uri(), &Identity::default()), by_url);

    let prefer_guid = Identity {
        prefer_guid: true,
        ..Default::default()
    };
    let by_guid = key(
        &article().with("guid", "https://example.com/story?guid=1"),
        &uri(),
        &prefer_guid,
    );
    assert_eq!(key(&with_url, &uri(), &prefer_guid), by_guid);
    assert_ne!(by_url, by_guid);
}

#[test]
fn without_an_identifier_the_title_and_the_date_together_are_the_identity() {
    // Publishers reuse titles ("Morning briefing"), so the date has to be in
    // there; and they retitle after publishing, so the title alone would
    // store the story again.
    let monday = article().with("published_at", "2026-09-07T08:00:00Z");
    let tuesday = article().with("published_at", "2026-09-08T08:00:00Z");
    assert_ne!(
        key(&monday, &uri(), &Identity::default()),
        key(&tuesday, &uri(), &Identity::default())
    );

    let same_day_later = article().with("published_at", "2026-09-07T17:30:00Z");
    assert_eq!(
        key(&monday, &uri(), &Identity::default()),
        key(&same_day_later, &uri(), &Identity::default()),
        "the DATE, not the instant: a feed that re-stamps items on every poll \
         must not make each poll a new story"
    );

    let retitled = Item::new("article")
        .with("title", "  FED HOLDS RATES STEADY ")
        .with("published_at", "2026-09-07T08:00:00Z");
    assert_eq!(
        key(&monday, &uri(), &Identity::default()),
        key(&retitled, &uri(), &Identity::default()),
        "case and surrounding whitespace are not a different story"
    );
}

#[test]
fn per_source_stores_the_same_story_once_per_feed() {
    let per_source = Identity {
        per_source: true,
        ..Default::default()
    };
    let a = key(
        &article().with("url", "https://example.com/story"),
        &UriId::new("feed-a"),
        &per_source,
    );
    let b = key(
        &article().with("url", "https://example.com/story"),
        &UriId::new("feed-b"),
        &per_source,
    );
    assert_ne!(a, b);
}
