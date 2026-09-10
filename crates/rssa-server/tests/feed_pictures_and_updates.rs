//! What a feed says about an item's picture and when it last changed.
//!
//! Both were parsed and discarded. `media:thumbnail` and `itunes:image` were
//! read by feed-rs and dropped in `entry_to_raw_item`, so a podcast lost its
//! artwork and a media feed lost its lead image while the enclosure beside it
//! was kept. `<updated>` was used only as a fallback publication date, so a
//! developing story rewritten through the day said nothing about it anywhere.
//!
//! These assert the mapping the assembly does — feed item to event — because
//! that is the boundary where a value either becomes part of a story or
//! quietly does not.

use rssa_core::model::{Media, MediaKind, RawItem};
use rssa_server::engine::runs::{lead_image, modified_at};

fn at(rfc3339: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .expect("a date")
        .with_timezone(&chrono::Utc)
}

fn media(kind: MediaKind, url: &str) -> Media {
    Media {
        url: url.to_string(),
        mime: None,
        length: None,
        kind,
    }
}

#[test]
fn the_first_image_is_the_lead_image() {
    let items = vec![
        media(MediaKind::Audio, "https://cdn.example.com/ep.mp3"),
        media(MediaKind::Image, "https://cdn.example.com/art.png"),
        media(MediaKind::Image, "https://cdn.example.com/other.png"),
    ];
    assert_eq!(
        lead_image(&items).as_deref(),
        Some("https://cdn.example.com/art.png"),
        "the audio must be skipped and the FIRST image taken — a podcast lists \
         its episode before its artwork"
    );
}

#[test]
fn an_item_with_no_picture_has_no_lead_image() {
    let items = vec![media(MediaKind::Audio, "https://cdn.example.com/ep.mp3")];
    assert_eq!(lead_image(&items), None);
    assert_eq!(lead_image(&[]), None);
}

#[test]
fn a_blank_url_is_not_a_picture() {
    assert_eq!(lead_image(&[media(MediaKind::Image, "   ")]), None);
}

#[test]
fn an_item_updated_after_publication_reports_when() {
    let published = at("2026-09-08T09:00:00Z");
    let updated = at("2026-09-08T17:30:00Z");
    assert_eq!(modified_at(Some(published), Some(updated)), Some(updated));
}

#[test]
fn an_item_with_only_one_date_was_not_modified() {
    // THE point of the check. `RawItem.published` falls back to `updated` when
    // a feed gives no publication date, so an item with a single date would
    // otherwise report having been modified at the moment it appeared — every
    // article in the database looking like a story that had been rewritten.
    let only = at("2026-09-08T09:00:00Z");
    assert_eq!(
        modified_at(Some(only), Some(only)),
        None,
        "one date is a publication, not a revision"
    );
    assert_eq!(modified_at(None, None), None);
}

#[test]
fn an_item_with_no_updated_date_reports_nothing() {
    assert_eq!(modified_at(Some(at("2026-09-08T09:00:00Z")), None), None);
}

#[test]
fn an_updated_date_before_publication_is_still_reported() {
    // Wrong-looking, and deliberately kept. Publishers do emit this — a
    // scheduled post edited before it went live — and it is a fact about the
    // feed rather than something to silently correct. `normalize` clamps a
    // future publication date because ORDERING breaks otherwise; nothing
    // orders on this.
    let published = at("2026-09-08T17:00:00Z");
    let updated = at("2026-09-08T09:00:00Z");
    assert_eq!(modified_at(Some(published), Some(updated)), Some(updated));
}

#[test]
fn the_event_a_feed_item_becomes_carries_both() {
    // The mapping end to end, so a rename in `to_event` cannot leave the two
    // helpers above tested and unused.
    let raw = RawItem {
        url: Some("https://example.com/a".into()),
        guid: None,
        title: Some("A story".into()),
        summary: None,
        content: None,
        author: None,
        published: Some(at("2026-09-08T09:00:00Z")),
        updated: Some(at("2026-09-08T17:30:00Z")),
        categories: Vec::new(),
        media: vec![media(MediaKind::Image, "https://cdn.example.com/lead.jpg")],
        extra: Default::default(),
    };

    let event = rssa_server::engine::runs::event_for_test(raw).expect("an event");
    assert_eq!(
        event.text("image"),
        Some("https://cdn.example.com/lead.jpg")
    );
    assert_eq!(event.published, Some(at("2026-09-08T09:00:00Z")));
    assert_eq!(event.modified, Some(at("2026-09-08T17:30:00Z")));
}

#[test]
fn a_downloader_item_fills_the_event_and_keeps_the_rest_in_extra() {
    // An event's fixed fields take what maps to them; everything else the
    // downloader knew goes to `extra` under its own name, so nothing a
    // downloader learned is lost and nothing has to be declared anywhere.
    let raw = RawItem {
        url: Some("https://example.com/a".into()),
        guid: Some("tag:example.com,2026:1".into()),
        title: Some("A story".into()),
        summary: Some("A teaser.".into()),
        content: Some("The whole body.".into()),
        author: Some("Jane Smith".into()),
        published: Some(at("2026-09-08T09:00:00Z")),
        updated: Some(at("2026-09-08T17:30:00Z")),
        categories: vec!["Politics".into(), "UK".into()],
        media: vec![media(MediaKind::Image, "https://cdn.example.com/lead.jpg")],
        extra: Default::default(),
    };

    let event = rssa_server::engine::runs::event_for_test(raw).expect("an event");

    assert_eq!(event.url, "https://example.com/a");
    assert_eq!(event.title, "A story");
    assert_eq!(event.summary.as_deref(), Some("A teaser."));
    assert_eq!(event.published, Some(at("2026-09-08T09:00:00Z")));
    assert_eq!(event.modified, Some(at("2026-09-08T17:30:00Z")));

    assert_eq!(event.text("guid"), Some("tag:example.com,2026:1"));
    assert_eq!(event.author(), Some("Jane Smith"));
    assert_eq!(event.content(), Some("The whole body."));
    assert_eq!(
        event.text("image"),
        Some("https://cdn.example.com/lead.jpg")
    );
    assert_eq!(event.categories(), vec!["Politics", "UK"]);
    assert!(event.extra.contains_key("media"));
}

#[test]
fn an_item_without_a_url_is_not_an_event() {
    // The URL is the identity. An item that has none after normalization
    // cannot be stored, merged with, or deduplicated, so it is nothing.
    let raw = RawItem {
        url: None,
        title: Some("A story".into()),
        ..Default::default()
    };
    assert!(rssa_server::engine::runs::event_for_test(raw).is_none());
}

#[test]
fn a_relative_image_is_resolved_against_the_item_it_came_from() {
    // A feed can carry a relative enclosure, and the entry's own link is the
    // only thing it is relative to. Resolving it later means resolving it
    // against nothing — the crawl that knew has finished.
    let raw = RawItem {
        url: Some("https://example.com/news/a".into()),
        title: Some("A story".into()),
        media: vec![media(MediaKind::Image, "/img/lead.jpg")],
        ..Default::default()
    };

    let event = rssa_server::engine::runs::event_for_test(raw).expect("an event");
    assert_eq!(
        event.text("image"),
        Some("https://example.com/img/lead.jpg"),
        "resolved against the item's own address"
    );
}
