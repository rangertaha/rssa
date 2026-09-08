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
use rssa_core::model::{ExtractRule, Item, ItemField, RuleKind, DEFAULT_PRIORITY};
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

/// Run the rules against `document` and assign what each field's chain yields.
///
/// # How a field is decided
///
/// Rules that assign a field are collected, sorted by priority (highest first,
/// ties in declaration order), and then run **in turn until one produces
/// meaningful data**. The first that does wins and the rest are never
/// evaluated.
///
/// The short-circuit is the design, not an optimisation. It is how "try the
/// precise selector, fall back to the general one" is expressed, and it means a
/// page whose byline is where you expect never pays for the four fallbacks
/// behind it. Under a crawl, where every rule is a document parse repeated
/// across fifty pages, that is most of the work.
fn apply_all(rules: &[ExtractRule], document: &str, item: &mut Item) {
    // Narrowing rules are evaluated first and once. A parent exists to give its
    // children a smaller document, and that document is shared by all of them,
    // so there is nothing to short-circuit at this level — and evaluating a
    // parent per child would parse the same markup repeatedly.
    let mut documents: Vec<String> = vec![document.to_string()];
    let mut leaves: Vec<Leaf> = Vec::new();
    flatten(rules, 0, &mut documents, &mut leaves);

    // Group by field, so each field's chain is ordered and short-circuited on
    // its own. Priorities are per property: `title`'s ordering says nothing
    // about `author`'s.
    let mut by_field: HashMap<ItemField, Vec<Leaf>> = HashMap::new();
    for leaf in leaves {
        by_field.entry(leaf.field).or_default().push(leaf);
    }

    for (field, mut chain) in by_field {
        // Highest priority first; equal priorities keep declaration order, so a
        // rule set that sets none behaves as a plain ordered list.
        chain.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.seq.cmp(&b.seq)));

        for leaf in chain {
            let rule = leaf.rule;
            let Some(matched) = evaluate(rule, &documents[leaf.document]) else {
                continue;
            };
            if let Some(value) = meaningful(rule, matched) {
                assign(item, field, value);
                // Won. Everything below it in the chain is a fallback that is
                // now not needed, and is never run.
                break;
            }
        }
    }
}

/// Run a rule set against a document and return what each field settled on.
///
/// Exposed so the priority chain can be tested for the thing that matters —
/// which rule wins, and which are never run — without building an `Item`, a
/// `Batch` and a store around it. The stage itself goes through the same
/// `apply_all`, so this is the real path and not a parallel one.
pub fn extract_for_test(rules: &[ExtractRule], document: &str) -> HashMap<ItemField, String> {
    let mut item = Item {
        id: None,
        source: rssa_core::model::SourceId::new("test"),
        domain: rssa_core::model::DomainId::new("test"),
        url: String::new(),
        guid: None,
        fingerprint: String::new(),
        title: String::new(),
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
    };
    apply_all(rules, document, &mut item);

    let mut out = HashMap::new();
    if !item.title.is_empty() {
        out.insert(ItemField::Title, item.title);
    }
    for (field, value) in [
        (ItemField::Summary, item.summary),
        (ItemField::Content, item.content),
        (ItemField::Author, item.author),
        (ItemField::Lang, item.lang),
    ] {
        if let Some(value) = value {
            out.insert(field, value);
        }
    }
    if !item.url.is_empty() {
        out.insert(ItemField::Url, item.url);
    }
    out
}

/// One rule that assigns a field, with the document it applies to.
struct Leaf<'a> {
    field: ItemField,
    priority: i32,
    /// Declaration order, so equal priorities stay stable.
    seq: usize,
    rule: &'a ExtractRule,
    /// Index into the document arena. An index rather than a reference because
    /// a narrowed document is created during the walk and has to outlive it.
    document: usize,
}

/// Walk the tree, evaluating narrowing rules and collecting the leaves.
fn flatten<'a>(
    rules: &'a [ExtractRule],
    document: usize,
    documents: &mut Vec<String>,
    out: &mut Vec<Leaf<'a>>,
) {
    for rule in rules {
        if !rule.rules.is_empty() {
            // A rule with children narrows and assigns nothing itself.
            let Some(narrowed) = evaluate(rule, &documents[document]) else {
                // The parent matched nothing, so its children have nothing to
                // look at. Their fields fall to whatever else targets them.
                continue;
            };
            documents.push(narrowed);
            let idx = documents.len() - 1;
            flatten(&rule.rules, idx, documents, out);
            continue;
        }

        let Some(field) = rule.field else { continue };
        let seq = out.len();
        out.push(Leaf {
            field,
            priority: rule.priority,
            seq,
            rule,
            document,
        });
    }
}

/// Is this match worth taking, or should the next rule in the chain be tried?
///
/// Two ways to be worthless. Empty is obvious: a selector that matched an empty
/// element found the place and not the value. Failing the rule's own validation
/// regex is the interesting one — a selector can be right about *where* a value
/// lives and wrong about *what* it found, and a `.byline` on a page with no
/// byline happily returns a share prompt.
///
/// Both are treated as "no match", so the chain continues. That is what makes a
/// fallback chain trustworthy rather than merely ordered.
fn meaningful(rule: &ExtractRule, matched: String) -> Option<String> {
    let trimmed = matched.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(pattern) = &rule.validation {
        // Through the shared cache, so a validation pattern is compiled once
        // per process rather than once per item — and through the same builder
        // a `regex` rule uses, so a pattern that the validator accepted cannot
        // fail to build here.
        let re = compile(pattern)?;
        if !re.is_match(trimmed) {
            return None;
        }
    }

    Some(matched)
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

        if rule.priority != DEFAULT_PRIORITY && !rule.rules.is_empty() {
            // A rule with children assigns nothing, so its priority orders
            // nothing. Written on the parent it looks like it should cover the
            // children, and silently does not — the same trap as naming a field
            // there, which is refused just above.
            return Err(format!(
                "the rule `{}` has a priority and rules beneath it. Priority orders \
                 the rules that assign one field, and a rule with children assigns \
                 nothing — put the priority on the child that names the field",
                rule.value
            ));
        }

        if let Some(pattern) = &rule.validation {
            // Compiled here so a pattern that cannot build is a 400 at
            // authoring time. Left unchecked it would fail on every fetch, where
            // a failure to compile is indistinguishable from a value that simply
            // did not match — and the rule would silently never win its field.
            build_regex(pattern).map_err(|e| {
                format!(
                    "the rule `{}` has an invalid validation regex `{pattern}`: {e}",
                    rule.value
                )
            })?;

            if !rule.rules.is_empty() {
                return Err(format!(
                    "the rule `{}` has a validation regex and rules beneath it. \
                     Validation checks the value a rule assigns, and a rule with \
                     children assigns nothing — put it on the child that names the \
                     field",
                    rule.value
                ));
            }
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
