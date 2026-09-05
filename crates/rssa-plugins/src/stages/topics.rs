//! The `topics` stage: tag items by rule.
//!
//! Topics and their rules come from the database, but this stage does not
//! query it: the engine hands the current topic list in through [`PipeCtx`] and
//! refreshes it when topics change. Tagging a batch therefore costs no I/O.

use async_trait::async_trait;
use regex::RegexBuilder;
use rssa_core::model::{Item, Topic, TopicField, TopicId, TopicRule, TopicRuleKind};
use rssa_core::plugin::*;
use rssa_core::Result;
use serde::Deserialize;
use std::collections::HashMap;

pub const NAME: &str = "topics";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Tags items with topics whose rules they match",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TopicsOptions {
    /// Also match a feed's own categories against topic names.
    pub match_categories: bool,
    /// Drop items that match no topic. Off by default; on, rssa becomes a
    /// filtered reader rather than an archive.
    pub require_match: bool,
}

impl Default for TopicsOptions {
    fn default() -> Self {
        Self {
            match_categories: true,
            require_match: false,
        }
    }
}

pub struct Topics {
    options: TopicsOptions,
}

impl Topics {
    pub fn new(options: TopicsOptions) -> Self {
        Self { options }
    }

    /// Which topics an item matches.
    pub fn matches(&self, item: &Item, topics: &[Topic]) -> Vec<TopicId> {
        let mut out = Vec::new();

        for topic in topics {
            let matched = topic.rules.iter().any(|rule| rule_matches(rule, item))
                || (self.options.match_categories && category_matches(item, topic));

            if matched && !out.contains(&topic.id) {
                out.push(topic.id.clone());
            }
        }
        out
    }
}

fn field_text(item: &Item, field: TopicField) -> Vec<&str> {
    match field {
        TopicField::Title => vec![item.title.as_str()],
        TopicField::Summary => item.summary.as_deref().into_iter().collect(),
        TopicField::Content => item.content.as_deref().into_iter().collect(),
        TopicField::Url => vec![item.url.as_str()],
        TopicField::Any => {
            let mut v = vec![item.title.as_str(), item.url.as_str()];
            v.extend(item.summary.as_deref());
            v.extend(item.content.as_deref());
            v
        }
    }
}

fn rule_matches(rule: &TopicRule, item: &Item) -> bool {
    let haystacks = field_text(item, rule.field);
    match rule.kind {
        TopicRuleKind::Contains => {
            // Through the same cached, case-insensitive regex the `Regex` kind
            // uses, with the pattern escaped so it stays a literal.
            //
            // It used to lowercase the pattern and then every haystack — which
            // for `TopicField::Any` includes the whole article body — once per
            // rule, per topic, per item. Thirty topics with two rules each,
            // over a batch of two hundred items carrying 150 KB bodies, copied
            // and freed something like 1.8 GB, synchronously, in the one lane
            // every other source's batches queue behind. The regex crate
            // searches a literal without allocating at all.
            match compile(&regex::escape(&rule.pattern)) {
                Some(re) => haystacks.iter().any(|h| re.is_match(h)),
                None => false,
            }
        }
        TopicRuleKind::Regex => {
            // A rule with a broken pattern matches nothing rather than
            // poisoning the whole batch.
            match compile(&rule.pattern) {
                Some(re) => haystacks.iter().any(|h| re.is_match(h)),
                None => {
                    tracing::warn!(pattern = %rule.pattern, "ignoring an invalid topic regex");
                    false
                }
            }
        }
    }
}

/// Regex compilation is not free, so patterns are cached per process.
fn compile(pattern: &str) -> Option<regex::Regex> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, Option<regex::Regex>>>> = OnceLock::new();

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().ok()?;
    guard
        .entry(pattern.to_string())
        .or_insert_with(|| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .size_limit(1 << 20)
                .build()
                .ok()
        })
        .clone()
}

fn category_matches(item: &Item, topic: &Topic) -> bool {
    item.categories.iter().any(|c| {
        let c = c.trim();
        c.eq_ignore_ascii_case(&topic.name) || c.eq_ignore_ascii_case(&topic.slug)
    })
}

#[async_trait]
impl Stage for Topics {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        if ctx.topics.is_empty() {
            return Ok(batch);
        }

        for item in &mut batch.items {
            let matched = self.matches(item, &ctx.topics);
            for id in matched {
                if !item.topics.contains(&id) {
                    item.topics.push(id);
                }
            }
        }

        if self.options.require_match {
            let before = batch.items.len();
            batch.items.retain(|item| !item.topics.is_empty());
            batch.stats.filtered += (before - batch.items.len()) as u64;
        }

        Ok(batch)
    }
}

pub struct TopicsFactory;

impl StageFactory for TopicsFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Stage>> {
        Ok(std::sync::Arc::new(Topics::new(cfg.get()?)))
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use rssa_core::model::{DomainId, SourceId};

    pub fn item(title: &str, categories: &[&str]) -> Item {
        Item {
            id: None,
            source: SourceId::new("s1"),
            domain: DomainId::new("d1"),
            url: "https://example.com/a".into(),
            guid: None,
            fingerprint: "fp".into(),
            title: title.into(),
            summary: None,
            content: None,
            author: None,
            lang: None,
            published_at: None,
            fetched_at: chrono::Utc::now(),
            categories: categories.iter().map(|s| s.to_string()).collect(),
            topics: vec![],
            media: vec![],
            provenance: vec![],
            read: false,
            starred: false,
            extra: Default::default(),
        }
    }

    pub fn topic(name: &str, rules: Vec<TopicRule>) -> Topic {
        Topic {
            id: TopicId::new(name),
            name: name.into(),
            slug: name.to_lowercase(),
            rules,
            created_at: chrono::Utc::now(),
        }
    }

    pub fn contains(pattern: &str) -> TopicRule {
        TopicRule {
            field: TopicField::Any,
            kind: TopicRuleKind::Contains,
            pattern: pattern.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::*;
    use super::*;
    use rssa_core::model::SourceId;

    #[test]
    fn a_contains_rule_matches_case_insensitively() {
        let t = Topics::new(TopicsOptions::default());
        let topics = vec![topic("crypto", vec![contains("bitcoin")])];
        assert_eq!(
            t.matches(&item("BITCOIN hits a high", &[]), &topics).len(),
            1
        );
        assert_eq!(
            t.matches(&item("Bitcoin hits a high", &[]), &topics).len(),
            1
        );
        assert!(t.matches(&item("Stocks fall", &[]), &topics).is_empty());
    }

    #[test]
    fn a_regex_rule_matches_and_a_broken_one_matches_nothing() {
        let t = Topics::new(TopicsOptions::default());
        let good = vec![topic(
            "crypto",
            vec![TopicRule {
                field: TopicField::Title,
                kind: TopicRuleKind::Regex,
                pattern: r"bit(coin|bucket)".into(),
            }],
        )];
        assert_eq!(t.matches(&item("Bitcoin news", &[]), &good).len(), 1);

        // An unclosed group must not take down the batch.
        let broken = vec![topic(
            "broken",
            vec![TopicRule {
                field: TopicField::Title,
                kind: TopicRuleKind::Regex,
                pattern: "(unclosed".into(),
            }],
        )];
        assert!(t.matches(&item("anything", &[]), &broken).is_empty());
    }

    #[test]
    fn a_feed_category_matches_a_topic_by_name_or_slug() {
        let t = Topics::new(TopicsOptions::default());
        let topics = vec![topic("Sports", vec![])];
        assert_eq!(t.matches(&item("A match", &["sports"]), &topics).len(), 1);
        assert_eq!(t.matches(&item("A match", &["Sports"]), &topics).len(), 1);
        assert!(t
            .matches(&item("A match", &["politics"]), &topics)
            .is_empty());
    }

    #[test]
    fn category_matching_can_be_turned_off() {
        let t = Topics::new(TopicsOptions {
            match_categories: false,
            ..Default::default()
        });
        let topics = vec![topic("Sports", vec![])];
        assert!(t.matches(&item("A match", &["sports"]), &topics).is_empty());
    }

    #[test]
    fn rules_are_scoped_to_the_field_they_name() {
        let t = Topics::new(TopicsOptions::default());
        let topics = vec![topic(
            "urlonly",
            vec![TopicRule {
                field: TopicField::Url,
                kind: TopicRuleKind::Contains,
                pattern: "example.com".into(),
            }],
        )];
        // The URL matches even though the title does not mention it.
        assert_eq!(t.matches(&item("Unrelated", &[]), &topics).len(), 1);

        let title_only = vec![topic(
            "titleonly",
            vec![TopicRule {
                field: TopicField::Title,
                kind: TopicRuleKind::Contains,
                pattern: "example.com".into(),
            }],
        )];
        assert!(t.matches(&item("Unrelated", &[]), &title_only).is_empty());
    }

    #[tokio::test]
    async fn require_match_filters_untagged_items() {
        let t = Topics::new(TopicsOptions {
            require_match: true,
            match_categories: true,
        });
        let ctx = PipeCtx {
            http: std::sync::Arc::new(crate::http::FakeHttpClient::new()),
            topics: std::sync::Arc::new(vec![topic("crypto", vec![contains("bitcoin")])]),
            cancel: Default::default(),
        };
        let batch = Batch::new(
            uuid::Uuid::new_v4(),
            SourceId::new("s1"),
            vec![item("Bitcoin rises", &[]), item("Weather report", &[])],
        );

        let out = t.process(&ctx, batch).await.unwrap();
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].title, "Bitcoin rises");
        assert_eq!(out.stats.filtered, 1);
    }

    #[tokio::test]
    async fn with_no_topics_configured_the_stage_is_a_no_op() {
        let t = Topics::new(TopicsOptions::default());
        let ctx = PipeCtx {
            http: std::sync::Arc::new(crate::http::FakeHttpClient::new()),
            topics: std::sync::Arc::new(Vec::new()),
            cancel: Default::default(),
        };
        let batch = Batch::new(
            uuid::Uuid::new_v4(),
            SourceId::new("s1"),
            vec![item("Anything", &[])],
        );
        let out = t.process(&ctx, batch).await.unwrap();
        assert_eq!(out.items.len(), 1);
        assert!(out.items[0].topics.is_empty());
    }
}

#[cfg(test)]
mod retag_semantics {
    //! `rssa topic apply` reuses [`Topics::matches`], so these pin the
    //! behaviour both paths share.

    use super::tests_support::*;
    use super::*;

    #[test]
    fn matching_is_the_same_whether_an_item_is_new_or_already_stored() {
        // The retag path calls exactly this, so an item cannot be tagged one way
        // on arrival and another way afterwards.
        let t = Topics::new(TopicsOptions::default());
        let topics = vec![topic("crypto", vec![contains("bitcoin")])];

        let mut fresh = item("Bitcoin rises", &[]);
        let matched_on_arrival = t.matches(&fresh, &topics);

        fresh.id = Some(rssa_core::model::ItemId::new("item:1"));
        fresh.fetched_at = chrono::Utc::now() - chrono::Duration::days(30);
        let matched_later = t.matches(&fresh, &topics);

        assert_eq!(matched_on_arrival, matched_later);
        assert_eq!(matched_on_arrival.len(), 1);
    }

    #[test]
    fn an_already_tagged_item_matches_the_same_topic_again() {
        // The retag unions rather than replacing, so this must be idempotent:
        // running it twice must not duplicate the topic.
        let t = Topics::new(TopicsOptions::default());
        let topics = vec![topic("crypto", vec![contains("bitcoin")])];

        let mut tagged = item("Bitcoin rises", &[]);
        tagged.topics = vec![TopicId::new("crypto")];

        let matched = t.matches(&tagged, &topics);
        assert_eq!(matched, vec![TopicId::new("crypto")]);

        // Unioning it in changes nothing.
        let mut result = tagged.topics.clone();
        for id in matched {
            if !result.contains(&id) {
                result.push(id);
            }
        }
        assert_eq!(result.len(), 1, "applying twice must not duplicate a topic");
    }
}

#[cfg(test)]
mod contains_tests {
    use super::*;
    use rssa_core::model::{TopicRule, TopicRuleKind};

    fn item_titled(title: &str) -> Item {
        Item {
            id: None,
            source: rssa_core::model::SourceId::new("s1"),
            domain: rssa_core::model::DomainId::new("d1"),
            url: "https://example.com/a".into(),
            guid: None,
            fingerprint: "fp".into(),
            title: title.into(),
            summary: None,
            content: None,
            author: None,
            lang: None,
            published_at: None,
            fetched_at: chrono::Utc::now(),
            categories: Vec::new(),
            topics: Vec::new(),
            media: Vec::new(),
            provenance: Vec::new(),
            read: false,
            starred: false,
            extra: Default::default(),
        }
    }

    fn contains(pattern: &str) -> TopicRule {
        TopicRule {
            field: TopicField::Title,
            kind: TopicRuleKind::Contains,
            pattern: pattern.into(),
        }
    }

    #[test]
    fn a_contains_rule_is_still_case_insensitive() {
        assert!(rule_matches(
            &contains("bitcoin"),
            &item_titled("BITCOIN rallies")
        ));
        assert!(rule_matches(
            &contains("BitCoin"),
            &item_titled("the bitcoin story")
        ));
        assert!(!rule_matches(
            &contains("bitcoin"),
            &item_titled("ethereum only")
        ));
    }

    #[test]
    fn a_contains_rule_treats_regex_metacharacters_as_literal_text() {
        // `Contains` now runs through the regex engine for speed, which would
        // change what a rule MEANS if the pattern were not escaped: `c++` would
        // stop compiling and `a.b` would match `axb`. Users write rules like
        // `C++` and `$AAPL`.
        assert!(rule_matches(
            &contains("c++"),
            &item_titled("Learning C++ today")
        ));
        assert!(rule_matches(
            &contains("$AAPL"),
            &item_titled("$AAPL up 3%")
        ));
        assert!(
            !rule_matches(&contains("a.b"), &item_titled("axb")),
            "a dot in a Contains pattern is a dot, not any character"
        );
        assert!(rule_matches(&contains("a.b"), &item_titled("the a.b case")));
    }
}
