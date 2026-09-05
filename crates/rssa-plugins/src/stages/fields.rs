//! The `fields` stage: pull item fields out of the HTML a feed gave you.
//!
//! Feeds are inconsistent about what they put in a field. A `<description>` is
//! often a slab of HTML with the real summary somewhere inside it, next to a
//! share widget and a tracking pixel; a `<title>` sometimes carries the site
//! name, the section and the headline joined by pipes. This stage applies the
//! source's own [`ExtractRule`]s to say where the value actually is.
//!
//! # Where it sits, and why it has to
//!
//! **Before `normalize`.** The rules read HTML, and `normalize` is what strips
//! the HTML out. Running this after it would hand every selector a document
//! with no tags in it, and every rule would quietly match nothing — the shape
//! of failure this codebase keeps having to design out, so the stage order is
//! checked at startup rather than left to a comment.
//!
//! # What a rule sees
//!
//! The item's own markup: `content` when the feed sent any, otherwise
//! `summary`. That covers "the feed's field values are HTML". It also covers
//! pulling data out of a fetched page, because `extract` puts the page it
//! fetched into `content` — put `extract` before `fields` and the rules run
//! against the article rather than the teaser.
//!
//! # Nesting
//!
//! A rule with children does not assign anything itself: it narrows the
//! document, and its children run against what it matched. Selecting the
//! article once and then pulling the headline, the byline and the date out of
//! *that* is both easier to write and harder to get wrong than three selectors
//! that each have to be right about the whole page.

use async_trait::async_trait;
use rssa_core::model::{ExtractRule, Item, ItemField, RuleKind};
use rssa_core::plugin::{
    Batch, PipeCtx, PluginConfig, PluginKind, PluginMeta, Stage, StageFactory,
};
use rssa_core::Result;
use rssa_store::Store;
use std::sync::Arc;

pub const NAME: &str = "fields";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Applies a source's extraction rules to its items",
};

pub struct Fields {
    store: Store,
}

impl Fields {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Stage for Fields {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        if batch.items.is_empty() {
            return Ok(batch);
        }

        // One lookup for the batch, not one per item: every item in a batch
        // comes from the same source by construction.
        let Some(source) = self.store.sources().get(&batch.source).await? else {
            return Ok(batch);
        };
        if source.extract_rules.is_empty() {
            return Ok(batch);
        }

        for item in &mut batch.items {
            let document = item
                .content
                .clone()
                .or_else(|| item.summary.clone())
                .unwrap_or_default();
            if document.trim().is_empty() {
                continue;
            }
            apply_all(&source.extract_rules, &document, item);
        }

        Ok(batch)
    }
}

/// Run every rule at one level against `document`.
fn apply_all(rules: &[ExtractRule], document: &str, item: &mut Item) {
    for rule in rules {
        let Some(matched) = evaluate(rule, document) else {
            // A rule that matches nothing leaves the field as the feed sent it.
            // That is deliberate: a selector written for a layout the publisher
            // has since changed should degrade to the feed's own value, not
            // blank the field.
            continue;
        };

        if rule.rules.is_empty() {
            if let Some(field) = rule.field {
                assign(item, field, matched);
            }
        } else {
            // A rule with children narrows; the children do the assigning.
            apply_all(&rule.rules, &matched, item);
        }
    }
}

/// What one rule matches in `document`, as a string.
///
/// A CSS or XPath match keeps its inner HTML rather than its text, so a child
/// rule still has markup to work with. The value is only flattened to text when
/// it is assigned — `normalize`, which runs next, does that for every field
/// anyway.
fn evaluate(rule: &ExtractRule, document: &str) -> Option<String> {
    match rule.kind {
        RuleKind::Css => {
            let selector = scraper::Selector::parse(&rule.value).ok()?;
            let html = scraper::Html::parse_fragment(document);
            html.select(&selector).next().map(|e| e.inner_html())
        }

        RuleKind::XPath => {
            let package = sxd_html::parse_html(document);
            let doc = package.as_document();
            let value = sxd_xpath::evaluate_xpath(&doc, &rule.value).ok()?;
            let text = value.string();
            (!text.trim().is_empty()).then_some(text)
        }

        RuleKind::Regex => {
            // The same cache the CLI's rules go through, so a pattern is
            // compiled once per process rather than once per item.
            let re = compile(&rule.value)?;
            let caps = re.captures(document)?;
            // The first capturing group is the value; a pattern with no groups
            // means the whole match, which is what someone writing
            // `\d{4}-\d{2}-\d{2}` expects.
            caps.get(1)
                .or_else(|| caps.get(0))
                .map(|m| m.as_str().to_string())
        }
    }
}

fn assign(item: &mut Item, field: ItemField, value: String) {
    let trimmed = value.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    match field {
        ItemField::Title => item.title = trimmed,
        ItemField::Summary => item.summary = Some(trimmed),
        ItemField::Content => item.content = Some(trimmed),
        ItemField::Author => item.author = Some(trimmed),
        ItemField::Url => item.url = trimmed,
        ItemField::Lang => item.lang = Some(trimmed),
    }
}

/// Compiled patterns, cached per process.
fn compile(pattern: &str) -> Option<regex::Regex> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, Option<regex::Regex>>>> = OnceLock::new();

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().ok()?;
    guard
        .entry(pattern.to_string())
        .or_insert_with(|| {
            regex::RegexBuilder::new(pattern)
                .dot_matches_new_line(true)
                .size_limit(1 << 20)
                .build()
                .map_err(|e| tracing::warn!(pattern, "ignoring an invalid extraction regex: {e}"))
                .ok()
        })
        .clone()
}

/// Check that every expression in a rule tree compiles, and that every rule
/// could do something.
///
/// Lives here, next to the code that evaluates the rules, because it is the
/// same question asked earlier: the API validates a `PATCH` with it, and the
/// documentation's example rules file is checked against it in the test suite.
/// It was written a second time in the API handler first, which is how the two
/// would have drifted — the evaluator silently skips what it cannot compile, so
/// a validator that disagreed with it would have shown up as a rule that
/// stored fine and never fired.
///
/// The error is a sentence for a person; the caller decides what status it is.
pub fn validate(rules: &[ExtractRule]) -> std::result::Result<(), String> {
    for rule in rules {
        match rule.kind {
            RuleKind::Css => {
                scraper::Selector::parse(&rule.value)
                    .map_err(|e| format!("`{}` is not a CSS selector: {e}", rule.value))?;
            }
            RuleKind::XPath => {
                sxd_xpath::Factory::new()
                    .build(&rule.value)
                    .map_err(|e| format!("`{}` is not an XPath expression: {e}", rule.value))?
                    .ok_or_else(|| format!("`{}` is an empty XPath", rule.value))?;
            }
            RuleKind::Regex => {
                regex::Regex::new(&rule.value)
                    .map_err(|e| format!("`{}` is not a regex: {e}", rule.value))?;
            }
        }

        if rule.field.is_none() && rule.rules.is_empty() {
            return Err(format!(
                "the rule `{}` has neither a field to assign nor rules beneath it, \
                 so it would do nothing",
                rule.value
            ));
        }

        validate(&rule.rules)?;
    }
    Ok(())
}

pub struct FieldsFactory {
    store: Store,
}

impl FieldsFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl StageFactory for FieldsFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<Arc<dyn Stage>> {
        Ok(Arc::new(Fields::new(self.store.clone())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rssa_core::model::{DomainId, SourceId};

    fn item(content: &str) -> Item {
        Item {
            id: None,
            source: SourceId::new("s1"),
            domain: DomainId::new("d1"),
            url: "https://example.com/a".into(),
            guid: None,
            fingerprint: String::new(),
            title: "the feed's title".into(),
            summary: None,
            content: Some(content.into()),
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

    fn rule(kind: RuleKind, value: &str, field: Option<ItemField>) -> ExtractRule {
        ExtractRule {
            field,
            kind,
            value: value.into(),
            rules: Vec::new(),
        }
    }

    const PAGE: &str = r#"<div class="wrap">
        <nav><h1>Site name</h1></nav>
        <article class="post">
          <h1>The actual headline</h1>
          <p class="byline">by Ada Lovelace</p>
          <div class="body"><p>First paragraph.</p></div>
        </article>
      </div>"#;

    #[test]
    fn a_css_rule_takes_the_field_from_inside_the_html() {
        let mut i = item(PAGE);
        apply_all(
            &[rule(
                RuleKind::Css,
                "article.post h1",
                Some(ItemField::Title),
            )],
            PAGE,
            &mut i,
        );
        assert_eq!(i.title, "The actual headline");
    }

    #[test]
    fn nesting_narrows_first_and_then_assigns() {
        // The point of nesting: `h1` alone matches the site name in the nav.
        // Selecting the article first makes each child rule a local question.
        let mut wrong = item(PAGE);
        apply_all(
            &[rule(RuleKind::Css, "h1", Some(ItemField::Title))],
            PAGE,
            &mut wrong,
        );
        assert_eq!(
            wrong.title, "Site name",
            "a selector written against the whole page finds the wrong h1 — \
             which is exactly why nesting exists"
        );

        let mut right = item(PAGE);
        let nested = ExtractRule {
            field: None,
            kind: RuleKind::Css,
            value: "article.post".into(),
            rules: vec![
                rule(RuleKind::Css, "h1", Some(ItemField::Title)),
                rule(RuleKind::Regex, r"by ([^<]+)", Some(ItemField::Author)),
            ],
        };
        apply_all(&[nested], PAGE, &mut right);

        assert_eq!(right.title, "The actual headline");
        assert_eq!(right.author.as_deref(), Some("Ada Lovelace"));
    }

    #[test]
    fn a_parent_rule_assigns_nothing_itself() {
        // It has a field AND children — the children win, because a rule that
        // both narrowed and assigned would make the tree's meaning depend on
        // the order the two were applied.
        let mut i = item(PAGE);
        let parent = ExtractRule {
            field: Some(ItemField::Summary),
            kind: RuleKind::Css,
            value: "article.post".into(),
            rules: vec![rule(RuleKind::Css, "h1", Some(ItemField::Title))],
        };
        apply_all(&[parent], PAGE, &mut i);

        assert_eq!(i.title, "The actual headline");
        assert!(
            i.summary.is_none(),
            "the narrowing rule must not also assign: {:?}",
            i.summary
        );
    }

    #[test]
    fn an_xpath_rule_reads_the_html_as_a_document() {
        let mut i = item(PAGE);
        apply_all(
            &[rule(
                RuleKind::XPath,
                "//p[@class='byline']/text()",
                Some(ItemField::Author),
            )],
            PAGE,
            &mut i,
        );
        assert_eq!(i.author.as_deref(), Some("by Ada Lovelace"));
    }

    #[test]
    fn a_regex_takes_its_first_group_or_the_whole_match() {
        let mut grouped = item(PAGE);
        apply_all(
            &[rule(RuleKind::Regex, r"by (\w+)", Some(ItemField::Author))],
            PAGE,
            &mut grouped,
        );
        assert_eq!(grouped.author.as_deref(), Some("Ada"));

        let mut whole = item("published 2026-09-05 by us");
        apply_all(
            &[rule(
                RuleKind::Regex,
                r"\d{4}-\d{2}-\d{2}",
                Some(ItemField::Summary),
            )],
            "published 2026-09-05 by us",
            &mut whole,
        );
        assert_eq!(whole.summary.as_deref(), Some("2026-09-05"));
    }

    #[test]
    fn a_rule_that_matches_nothing_leaves_the_feeds_own_value() {
        // A selector written for a layout the publisher has since changed must
        // degrade to what the feed sent, not blank the field. A reader would
        // rather have the wrong-ish title than no title.
        let mut i = item(PAGE);
        apply_all(
            &[rule(
                RuleKind::Css,
                ".does-not-exist",
                Some(ItemField::Title),
            )],
            PAGE,
            &mut i,
        );
        assert_eq!(i.title, "the feed's title");

        // And an invalid selector is ignored rather than aborting the batch.
        apply_all(
            &[rule(
                RuleKind::Css,
                "!!not a selector",
                Some(ItemField::Title),
            )],
            PAGE,
            &mut i,
        );
        assert_eq!(i.title, "the feed's title");
    }
}
