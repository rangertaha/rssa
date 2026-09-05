//! Exporter tests.

use rssa_core::model::{DomainId, Item, SourceId};
use rssa_core::plugin::*;
use rssa_core::registry::Registry;
use rssa_store::Store;

fn item(fingerprint: &str, title: &str) -> Item {
    Item {
        id: None,
        source: SourceId::new("s1"),
        domain: DomainId::new("d1"),
        url: format!("https://example.com/{fingerprint}"),
        guid: None,
        fingerprint: fingerprint.to_string(),
        title: title.to_string(),
        summary: Some("a summary".into()),
        content: Some("the whole body".into()),
        author: None,
        lang: None,
        published_at: None,
        fetched_at: chrono::Utc::now(),
        categories: vec![],
        topics: vec![],
        media: vec![],
        provenance: vec!["feed".into()],
        read: false,
        starred: false,
        extra: Default::default(),
    }
}

fn batch(items: Vec<Item>) -> Batch {
    Batch::new(uuid::Uuid::new_v4(), SourceId::new("s1"), items)
}

async fn registry(store: Store) -> Registry {
    Registry::builder()
        .exporters(rssa_plugins::exporters::builtin(store))
        .build()
        .unwrap()
}

fn cfg(pairs: &[(&str, toml::Value)]) -> PluginConfig {
    PluginConfig::new(toml::Value::Table(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    ))
}

// -------------------------------------------------------------- surrealdb

#[tokio::test]
async fn the_store_exporter_counts_new_items_and_duplicates_separately() {
    let store = Store::memory().await.unwrap();
    // The exporter writes real rows, so the source and domain must exist.
    let key =
        rssa_store::repo::DomainKey::of(&url::Url::parse("https://example.com/").unwrap()).unwrap();
    let domain = store.domains().ensure(&key).await.unwrap();
    let source = store
        .sources()
        .create(
            &domain,
            &url::Url::parse("https://example.com/feed.xml").unwrap(),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .unwrap();

    let exporter = registry(store.clone())
        .await
        .exporter("surrealdb", &PluginConfig::empty())
        .unwrap();

    let mut a = item("fp-1", "One");
    let mut b = item("fp-2", "Two");
    a.source = source.id.clone();
    a.domain = domain.id.clone();
    b.source = source.id.clone();
    b.domain = domain.id.clone();

    let first = exporter
        .export(&batch(vec![a.clone(), b.clone()]))
        .await
        .unwrap();
    assert_eq!(first.exported, 2);
    assert_eq!(first.duplicates, 0);

    // Re-exporting the same batch is what happens when two runs race. It must
    // count as duplicates, not fail.
    let second = exporter.export(&batch(vec![a, b])).await.unwrap();
    assert_eq!(second.exported, 0);
    assert_eq!(second.duplicates, 2);

    assert_eq!(store.items().count().await.unwrap(), 2);
}

// ------------------------------------------------------------------ jsonl

#[tokio::test]
async fn jsonl_writes_one_object_per_line() {
    let dir = std::env::temp_dir().join(format!("rssa-jsonl-{}", uuid::Uuid::new_v4()));
    let path = dir.join("items.jsonl");

    let store = Store::memory().await.unwrap();
    let exporter = registry(store)
        .await
        .exporter(
            "jsonl",
            &cfg(&[("path", toml::Value::String(path.display().to_string()))]),
        )
        .unwrap();

    let report = exporter
        .export(&batch(vec![item("fp-1", "One"), item("fp-2", "Two")]))
        .await
        .unwrap();
    exporter.flush().await.unwrap();

    assert_eq!(report.exported, 2);

    let written = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = written.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 2);

    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
        assert!(value.get("title").is_some());
        // Bodies dominate the file, so they are excluded by default.
        assert!(
            value.get("content").is_none(),
            "content should be omitted by default"
        );
    }

    // Appending, not truncating: a second batch must not lose the first.
    exporter
        .export(&batch(vec![item("fp-3", "Three")]))
        .await
        .unwrap();
    exporter.flush().await.unwrap();
    let again = std::fs::read_to_string(&path).unwrap();
    assert_eq!(again.lines().filter(|l| !l.is_empty()).count(), 3);

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn jsonl_can_be_asked_to_include_the_body() {
    let dir = std::env::temp_dir().join(format!("rssa-jsonl-{}", uuid::Uuid::new_v4()));
    let path = dir.join("items.jsonl");

    let store = Store::memory().await.unwrap();
    let exporter = registry(store)
        .await
        .exporter(
            "jsonl",
            &cfg(&[
                ("path", toml::Value::String(path.display().to_string())),
                ("include_content", toml::Value::Boolean(true)),
            ]),
        )
        .unwrap();

    exporter
        .export(&batch(vec![item("fp-1", "One")]))
        .await
        .unwrap();
    exporter.flush().await.unwrap();

    let written = std::fs::read_to_string(&path).unwrap();
    let value: serde_json::Value = serde_json::from_str(written.lines().next().unwrap()).unwrap();
    assert_eq!(value["content"], "the whole body");

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn jsonl_creates_the_directory_it_was_pointed_at() {
    let dir = std::env::temp_dir().join(format!("rssa-jsonl-{}", uuid::Uuid::new_v4()));
    let path = dir.join("nested").join("deeper").join("items.jsonl");

    let store = Store::memory().await.unwrap();
    let exporter = registry(store)
        .await
        .exporter(
            "jsonl",
            &cfg(&[("path", toml::Value::String(path.display().to_string()))]),
        )
        .unwrap();

    exporter
        .export(&batch(vec![item("fp-1", "One")]))
        .await
        .unwrap();
    exporter.flush().await.unwrap();
    assert!(path.exists());

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn an_empty_batch_reaches_no_exporter_as_work() {
    let store = Store::memory().await.unwrap();
    let exporter = registry(store)
        .await
        .exporter("jsonl", &PluginConfig::empty())
        .unwrap();
    let report = exporter.export(&batch(vec![])).await.unwrap();
    assert_eq!(report.exported, 0);
}

// ---------------------------------------------------------------- webhook

#[tokio::test]
async fn the_webhook_exporter_refuses_to_be_built_without_a_url() {
    // Better to fail at startup than to silently discard every batch.
    let store = Store::memory().await.unwrap();
    let result = registry(store)
        .await
        .exporter("webhook", &PluginConfig::empty());
    match result {
        Err(e) => assert!(e.to_string().contains("url"), "{e}"),
        Ok(_) => panic!("a webhook with no url should not build"),
    }
}

// ------------------------------------------------------------------ nats

#[tokio::test]
async fn nats_builds_without_a_broker_and_reports_itself_degraded() {
    // Connecting lazily means an unreachable broker cannot stop the daemon
    // booting.
    let store = Store::memory().await.unwrap();
    let exporter = registry(store)
        .await
        .exporter("nats", &PluginConfig::empty())
        .unwrap();
    assert!(matches!(exporter.health().await, Health::Degraded { .. }));
}
