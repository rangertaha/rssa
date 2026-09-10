//! `DOMAIN -> URI -> RULES`, with the third node a table.
//!
//! A rule was a JSON object inside `uri.extract_rules`, an `array<object>
//! FLEXIBLE`. That worked, and it hid the third node of the model: a domain has
//! many URIs and a URI has many rules, and only the first of those was a
//! relation anything could query.
//!
//! What these pin is the part a move like this loses quietly. The tree, because
//! a rule with children narrows the document and its children run against what
//! it matched — flatten it wrong and the children simply never run. The order,
//! because equal priorities are tried in declaration order, so a chain that
//! comes back reordered picks a different winner with nothing to show for it.
//! And the cascade, because `rule.uri` is a record link that SurrealDB does not
//! follow on delete.

use rssa_core::model::{ExtractRule, FetchableUrl, RuleKind, UriId};
use rssa_store::Store;
use url::Url;

fn rule(field: &str, kind: RuleKind, value: &str, priority: i32) -> ExtractRule {
    ExtractRule {
        field: Some(field.to_string()),
        kind,
        value: value.to_string(),
        priority,
        validation: None,
        normalizer: None,
        target: None,
        rules: Vec::new(),
    }
}

async fn store_with_uri() -> (Store, UriId) {
    let store = Store::memory().await.expect("an in-memory store");
    let url = Url::parse("https://example.com/feed.xml").expect("a url");
    let uri = store
        .uris()
        .create(
            &FetchableUrl::of(&url).expect("fetchable"),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .expect("creating a uri");
    (store, uri.id)
}

/// How many `rule` rows exist at all, whoever they belong to.
async fn rule_rows(store: &Store) -> usize {
    let uris = store.uris().list().await.expect("listing");
    let mut n = 0;
    for uri in uris {
        n += count(&uri.extract_rules);
    }
    fn count(rules: &[ExtractRule]) -> usize {
        rules.iter().map(|r| 1 + count(&r.rules)).sum()
    }
    n
}

#[tokio::test]
async fn a_uris_rules_survive_a_round_trip() {
    let (store, id) = store_with_uri().await;
    let written = vec![
        rule("title", RuleKind::Css, "h1.headline", 30),
        rule(
            "author",
            RuleKind::Attr,
            r#"meta[name="author"]@content"#,
            20,
        ),
    ];
    store
        .uris()
        .set_extract_rules(&id, &written)
        .await
        .expect("setting");

    let read = store
        .uris()
        .get(&id)
        .await
        .expect("reading")
        .expect("the uri")
        .extract_rules;
    assert_eq!(read, written);
}

#[tokio::test]
async fn a_nested_rule_keeps_its_children() {
    // A rule with children narrows the document and its children run against
    // what it matched. Flattened onto `parent` and rebuilt on read — get that
    // wrong and the children never run, on a source that still reports having
    // rules.
    let (store, id) = store_with_uri().await;
    let mut parent = rule("", RuleKind::Css, ".story-head", 0);
    parent.field = None;
    parent.rules = vec![
        rule("author", RuleKind::Regex, "<p>By ([^<]+)</p>", 30),
        rule("published_at", RuleKind::Css, "time", 10),
    ];
    let written = vec![parent];

    store
        .uris()
        .set_extract_rules(&id, &written)
        .await
        .expect("setting");
    let read = store.uris().get(&id).await.unwrap().unwrap().extract_rules;
    assert_eq!(read, written);
    assert_eq!(read[0].rules.len(), 2);
    assert!(read[0].field.is_none(), "a narrowing rule assigns nothing");
}

#[tokio::test]
async fn declaration_order_survives() {
    // Equal priorities are tried in declaration order, which is what makes "a
    // rule set that sets no priorities behaves as a plain ordered list" true.
    // A round trip that reorders picks a different winner and says nothing.
    let (store, id) = store_with_uri().await;
    let written: Vec<ExtractRule> = ["first", "second", "third", "fourth"]
        .iter()
        .map(|v| rule("title", RuleKind::Css, v, 0))
        .collect();
    store
        .uris()
        .set_extract_rules(&id, &written)
        .await
        .expect("setting");

    let read = store.uris().get(&id).await.unwrap().unwrap().extract_rules;
    let values: Vec<&str> = read.iter().map(|r| r.value.as_str()).collect();
    assert_eq!(values, vec!["first", "second", "third", "fourth"]);
}

#[tokio::test]
async fn setting_rules_replaces_rather_than_appends() {
    // A rule has no natural key — two `css` rules on `.byline` at different
    // priorities are two rules and neither is an update of the other — so there
    // is nothing to merge on. Appending would grow the chain on every PATCH.
    let (store, id) = store_with_uri().await;
    store
        .uris()
        .set_extract_rules(&id, &[rule("title", RuleKind::Css, "h1", 0)])
        .await
        .unwrap();
    store
        .uris()
        .set_extract_rules(&id, &[rule("title", RuleKind::Css, "h2", 0)])
        .await
        .unwrap();

    let read = store.uris().get(&id).await.unwrap().unwrap().extract_rules;
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].value, "h2");
}

#[tokio::test]
async fn clearing_rules_leaves_none() {
    let (store, id) = store_with_uri().await;
    store
        .uris()
        .set_extract_rules(&id, &[rule("title", RuleKind::Css, "h1", 0)])
        .await
        .unwrap();
    store.uris().set_extract_rules(&id, &[]).await.unwrap();
    assert!(store
        .uris()
        .get(&id)
        .await
        .unwrap()
        .unwrap()
        .extract_rules
        .is_empty());
    assert_eq!(rule_rows(&store).await, 0);
}

#[tokio::test]
async fn one_uris_rules_do_not_leak_onto_another() {
    let (store, first) = store_with_uri().await;
    let other = Url::parse("https://example.com/other.xml").unwrap();
    let second = store
        .uris()
        .create(
            &FetchableUrl::of(&other).unwrap(),
            vec!["feed".into()],
            vec![],
            None,
            Default::default(),
        )
        .await
        .unwrap()
        .id;

    store
        .uris()
        .set_extract_rules(&first, &[rule("title", RuleKind::Css, "h1.first", 0)])
        .await
        .unwrap();
    store
        .uris()
        .set_extract_rules(&second, &[rule("title", RuleKind::Css, "h1.second", 0)])
        .await
        .unwrap();

    assert_eq!(
        store
            .uris()
            .get(&first)
            .await
            .unwrap()
            .unwrap()
            .extract_rules[0]
            .value,
        "h1.first"
    );
    assert_eq!(
        store
            .uris()
            .get(&second)
            .await
            .unwrap()
            .unwrap()
            .extract_rules[0]
            .value,
        "h1.second"
    );

    // And replacing one must not touch the other, which is the failure a
    // `DELETE rule` without a `WHERE uri =` would produce: correct for the URI
    // being written and catastrophic for every other.
    store
        .uris()
        .set_extract_rules(&first, &[rule("title", RuleKind::Css, "h1.changed", 0)])
        .await
        .unwrap();
    assert_eq!(
        store
            .uris()
            .get(&second)
            .await
            .unwrap()
            .unwrap()
            .extract_rules[0]
            .value,
        "h1.second"
    );
}

#[tokio::test]
async fn deleting_a_uri_takes_its_rules_with_it() {
    // `rule.uri` is a record link and SurrealDB does not cascade. Without the
    // extra statement in `Uris::delete` the rules stay: rows pointing at a
    // record that no longer exists, invisible to every query that starts from a
    // URI and removable by nothing.
    let (store, id) = store_with_uri().await;
    store
        .uris()
        .set_extract_rules(&id, &[rule("title", RuleKind::Css, "h1", 0)])
        .await
        .unwrap();
    store.uris().delete(&id).await.expect("deleting");
    assert_eq!(rule_rows(&store).await, 0, "orphan rules were left behind");
}

#[tokio::test]
async fn every_read_path_carries_the_rules() {
    // The failure this guards is total silence. A read that does not attach
    // rules returns a source with none, which is indistinguishable from a
    // source nobody has written rules for — and the pipeline then extracts with
    // the defaults and stores the result.
    let (store, id) = store_with_uri().await;
    let written = vec![rule("title", RuleKind::Css, "h1.headline", 30)];
    let updated = store
        .uris()
        .set_extract_rules(&id, &written)
        .await
        .expect("setting");
    assert_eq!(updated.extract_rules, written, "the value a PATCH returns");

    assert_eq!(
        store.uris().get(&id).await.unwrap().unwrap().extract_rules,
        written,
        "get"
    );
    assert_eq!(
        store.uris().list().await.unwrap()[0].extract_rules,
        written,
        "list — the read the scheduler uses at startup"
    );
    let url = Url::parse("https://example.com/feed.xml").unwrap();
    assert_eq!(
        store
            .uris()
            .by_url(&url)
            .await
            .unwrap()
            .unwrap()
            .extract_rules,
        written,
        "by_url — how every `rssa feed` verb addresses a source"
    );
    let domain = store.uris().get(&id).await.unwrap().unwrap().domain;
    assert_eq!(
        store.uris().list_by_domain(&domain).await.unwrap()[0].extract_rules,
        written,
        "list_by_domain — the Sources view's middle pane"
    );
}
