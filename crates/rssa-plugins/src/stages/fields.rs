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
use rssa_core::model::{ExtractRule, Item, ItemField, RuleKind, DEFAULT_WEIGHT};
use rssa_core::plugin::{
    Batch, PipeCtx, PluginConfig, PluginKind, PluginMeta, Stage, StageFactory,
};
use rssa_core::Result;
use rssa_store::Store;
use std::collections::HashMap;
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

/// Run every rule against `document` and assign what wins.
///
/// Two passes rather than one, because a rule cannot be assigned the moment it
/// matches any more: a later rule may match the same field with a lower weight,
/// and the winner is not known until every rule has been tried. Collect first,
/// assign after.
fn apply_all(rules: &[ExtractRule], document: &str, item: &mut Item) {
    let mut winners: HashMap<ItemField, Candidate> = HashMap::new();
    collect(rules, document, &mut winners);
    for (field, candidate) in winners {
        assign(item, field, candidate.value);
    }
}

/// The best value found for a field so far.
struct Candidate {
    weight: f32,
    value: String,
}

/// Walk the rules, keeping the best candidate for each field.
fn collect(rules: &[ExtractRule], document: &str, winners: &mut HashMap<ItemField, Candidate>) {
    for rule in rules {
        let Some(matched) = evaluate(rule, document) else {
            // A rule that matches nothing leaves the field as the feed sent it.
            // That is deliberate: a selector written for a layout the publisher
            // has since changed should degrade to the feed's own value, not
            // blank the field.
            continue;
        };

        if !rule.rules.is_empty() {
            // A rule with children narrows; the children do the assigning.
            collect(&rule.rules, &matched, winners);
            continue;
        }

        let Some(field) = rule.field else { continue };

        // Empty is not a value. `assign` refuses one anyway, but a blank match
        // must not take the field from a lower-weighted rule that found text.
        if matched.trim().is_empty() {
            continue;
        }

        // `>=`, not `>`: on equal weights the later rule wins, which is the
        // order-dependent behaviour rules had before weights existed. Every
        // rule set written without weights keeps working unchanged.
        match winners.get(&field) {
            Some(best) if rule.weight < best.weight => {}
            _ => {
                winners.insert(
                    field,
                    Candidate {
                        weight: rule.weight,
                        value: matched,
                    },
                );
            }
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

        if !rule.weight.is_finite() || rule.weight < 0.0 {
            // NaN loses every comparison it is in, so a NaN-weighted rule would
            // never win a field and never say why. A negative weight sorts
            // below the default and reads like it disables the rule, which it
            // does not.
            return Err(format!(
                "the rule `{}` has a weight of {}. A weight ranks rules that assign \
                 the same field, so it must be a number and it cannot be negative — \
                 the default is {DEFAULT_WEIGHT}",
                rule.value, rule.weight
            ));
        }

        if rule.weight != DEFAULT_WEIGHT && !rule.rules.is_empty() {
            // A rule with children assigns nothing, so its weight ranks nothing.
            // Written on the parent it looks like it should cover the children,
            // and silently does not — the same trap as naming a field there,
            // which is refused just above.
            return Err(format!(
                "the rule `{}` has a weight and rules beneath it. A weight ranks the \
                 rules that assign a field, and a rule with children assigns nothing \
                 — put the weight on the child that names the field",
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
