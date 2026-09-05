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
//! document, and its children run against what it matched. Narrow with a CSS
//! selector or a regex: both hand their children markup, while XPath yields a
//! node's text with the tags gone, so `validate` refuses an XPath rule with
//! children instead of letting them silently match nothing. Selecting the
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
/// A CSS match keeps its inner HTML and a regex match is a slice of the raw
/// document, so a child rule of either still has markup to work with. XPath is
/// the exception — it yields a node's string value, tags and all removed —
/// which is why `validate` refuses an XPath rule with children rather than
/// letting them match nothing.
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
            // Cached, so a pattern is compiled once per process rather than
            // once per item.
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

/// The one place a pattern is turned into a `Regex`.
///
/// Both the validator and the evaluator go through it, and that is the point.
/// They were two calls with different settings: `validate` used
/// `Regex::new` — the crate's 10 MiB program limit — while the evaluator built
/// with a 1 MiB one. A pattern between the two compiled at `PATCH` time,
/// returned 200, printed in `rssa feed rules`, and then failed to build on
/// every fetch, where a failure is indistinguishable from a rule that matched
/// nothing. "Will it compile?" and "will it fire?" must be the same question,
/// asked by the same code.
fn build_regex(pattern: &str) -> std::result::Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(pattern)
        .dot_matches_new_line(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
}

/// How large a compiled pattern may get. Bounded because the pattern comes
/// from an API request and is run against every item of every batch.
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// How many compiled patterns to keep.
///
/// The keys come over `PATCH /api/v1/feeds/{id}`, so the map is not ours to
/// grow without end — the same shape as the robots host cache, which has a cap
/// for the same reason. A thousand distinct extraction patterns is far more
/// than any installation writes.
const REGEX_CACHE_MAX: usize = 1024;

/// Compiled patterns, cached per process.
fn compile(pattern: &str) -> Option<regex::Regex> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, Option<regex::Regex>>>> = OnceLock::new();

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().ok()?;

    // Full: start again rather than grow. A cache is a cache, and recompiling
    // the live rules costs microseconds once.
    if guard.len() >= REGEX_CACHE_MAX && !guard.contains_key(pattern) {
        guard.clear();
    }

    guard
        .entry(pattern.to_string())
        .or_insert_with(|| {
            build_regex(pattern)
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
                build_regex(&rule.value)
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

        if rule.field.is_some() && !rule.rules.is_empty() {
            // The evaluator gives the children the match and assigns nothing,
            // so the field would be stored, printed by `rssa feed rules` as
            // though it were in force, and never written. Refuse it instead:
            // whichever the author meant, they can say so.
            return Err(format!(
                "the rule `{}` both names a field and has rules beneath it. A rule \
                 with children narrows the document for them and assigns nothing \
                 itself — give the field to a child, or drop the children",
                rule.value
            ));
        }

        if rule.kind == RuleKind::XPath && !rule.rules.is_empty() {
            // XPath evaluates to a *string value*: for a node, the concatenated
            // text with every tag stripped. Its children would be handed prose
            // and would match nothing, silently. CSS keeps the inner markup and
            // a regex match is a slice of the raw HTML, so both can narrow.
            return Err(format!(
                "the XPath rule `{}` has rules beneath it, which cannot work: XPath \
                 yields text, not markup, so its children would have no elements \
                 left to match. Narrow with a CSS selector (or a regex) and use \
                 XPath for the value itself",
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
        // the order the two were applied. `validate` now refuses this shape at
        // the door (see `a_rule_cannot_both_narrow_and_assign`); this pins what
        // the evaluator does with one anyway, which is what a row stored before
        // that check existed still is.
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

#[cfg(test)]
mod validate_tests {
    use super::*;

    fn css(value: &str, field: Option<ItemField>, rules: Vec<ExtractRule>) -> ExtractRule {
        ExtractRule {
            field,
            kind: RuleKind::Css,
            value: value.into(),
            rules,
        }
    }

    #[test]
    fn a_pattern_the_evaluator_cannot_compile_is_not_accepted() {
        // The validator and the evaluator must agree, or a rule is stored,
        // reported as fine, and never fires. This pattern is inside the crate's
        // default program limit and outside the one the evaluator uses, so it
        // is exactly the gap between two different builders.
        let big = format!("(?:0123456789){{{}}}", 20_000);
        assert!(
            build_regex(&big).is_err(),
            "the fixture must exceed the evaluator's size limit, or this test \
             proves nothing"
        );

        let rule = ExtractRule {
            field: Some(ItemField::Title),
            kind: RuleKind::Regex,
            value: big,
            rules: Vec::new(),
        };
        let err = validate(std::slice::from_ref(&rule)).expect_err("must be refused");
        assert!(err.contains("regex"), "{err}");

        // And the two answers are the same answer: what validate refuses, the
        // evaluator also cannot build.
        assert!(compile(&rule.value).is_none());
    }

    #[test]
    fn a_rule_cannot_both_narrow_and_assign() {
        let rule = css(
            "article.post",
            Some(ItemField::Summary),
            vec![css("h1", Some(ItemField::Title), Vec::new())],
        );
        let err = validate(&[rule]).expect_err("must be refused");
        assert!(
            err.contains("narrows"),
            "the message must say why the field cannot stand: {err}"
        );
    }

    #[test]
    fn an_xpath_rule_cannot_narrow_for_its_children() {
        // XPath yields a node's text, so its children would be handed prose
        // with no elements in it and would match nothing at all.
        let rule = ExtractRule {
            field: None,
            kind: RuleKind::XPath,
            value: "//article".into(),
            rules: vec![css("h1", Some(ItemField::Title), Vec::new())],
        };
        let err = validate(&[rule]).expect_err("must be refused");
        assert!(err.contains("XPath yields text"), "{err}");

        // A leaf XPath rule is still perfectly good.
        validate(&[ExtractRule {
            field: Some(ItemField::Author),
            kind: RuleKind::XPath,
            value: "//p[@class='byline']/text()".into(),
            rules: Vec::new(),
        }])
        .expect("a leaf XPath rule is the normal case");
    }
}
