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
use rssa_core::entity::{Catalog, PropertyValue};
use rssa_core::model::{ExtractRule, Object, RuleKind, DEFAULT_PRIORITY};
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
    description: "Applies a URI's extraction rules to its items",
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

    /// Articles. Rules target an article's properties, and the document a rule
    /// reads is this stage's `content` or `summary`.
    fn types(&self) -> &'static [&'static str] {
        &["article"]
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        if batch.objects.is_empty() {
            return Ok(batch);
        }

        // One lookup for the batch, not one per item: every item in a batch
        // comes from the same source by construction.
        let Some(source) = self.store.uris().get(&batch.uri).await? else {
            return Ok(batch);
        };
        // The store's catalog, not the default one: a property declared at
        // runtime has a kind and a `many` the defaults have never heard of.
        let catalog = self.store.types();
        // Taken out before the loop, because the loop borrows the objects
        // mutably and the markup lives beside them on the batch.
        let markup = std::mem::take(&mut batch.markup);

        for object in &mut batch.objects {
            // ONLY a page a stage before this one fetched and kept the markup
            // of. The feed's own document was handled at extraction, before
            // the item was keyed — see `runs::to_item` — and by the time an
            // object is here its `content` is prose: `normalize` and
            // `extract` both keep readable TEXT, so a rule run against it
            // would find no `<meta>`, no `link[rel=canonical]`, no JSON-LD,
            // and a regex rule would match the wrong thing in the prose.
            let Some(document) = markup.get(Batch::markup_key(object)) else {
                continue;
            };
            if document.trim().is_empty() {
                continue;
            }
            // Identity was settled at extraction, from the URL the item had
            // then; the key is fixed and the markup is filed under that URL.
            // A canonical-URL rule on the fetched page cannot re-key the
            // object, so it must not rewrite what the key was made from
            // either — that was the AMP-versus-canonical duplication, moved
            // one stage later.
            let url = object.text("url").map(str::to_string);
            let url_source = object.property_source.get("url").cloned();
            apply_rules_in(&catalog, &source.extract_rules, document, object);
            if let Some(url) = url {
                if object.text("url") != Some(url.as_str()) {
                    tracing::debug!(
                        %url,
                        "a rule on the fetched page changed `url`; kept the one the \
                         key was made from"
                    );
                    object.set_text("url", url);
                    // And whichever rule wrote THAT one at extraction, if any:
                    // the value is restored, so its provenance is too.
                    match url_source {
                        Some(source) => {
                            object.property_source.insert("url".into(), source);
                        }
                        None => {
                            object.property_source.remove("url");
                        }
                    }
                }
            }
        }

        // Put it back: a stage does not consume what it did not produce, and a
        // later one may want it.
        batch.markup = markup;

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
/// Everything the `fields` stage does to one object: the site's own rules,
/// then the shipped defaults beneath them.
///
/// **The stage calls this and so does the test helper**, so there is one
/// description of the layering rather than a second one that drifts. It was
/// nearly two: the obvious shape is for the stage to make both calls itself and
/// for a test to imitate it, and then the thing under test is the imitation.
pub fn apply_rules(site_rules: &[ExtractRule], document: &str, object: &mut Object) {
    apply_rules_in(
        &rssa_core::entity::default_catalog(),
        site_rules,
        document,
        object,
    )
}

/// [`apply_rules`] against a given catalog.
///
/// The catalog decides a property's kind — which normalizer a value gets when
/// the rule names none — and whether it is `many`. Read from the DEFAULT
/// catalog, a property declared at runtime was one the rules had never heard
/// of: a `datetime` it wrote reached the gate raw and the whole article was
/// refused. The stage and the assembly pass the store's; the test helper and
/// the corpus analyser pass the default, which is all they have.
pub fn apply_rules_in(
    catalog: &Catalog,
    site_rules: &[ExtractRule],
    document: &str,
    object: &mut Object,
) {
    // The site's own rules overwrite: a rule written for a site exists
    // precisely to correct what the feed said.
    apply(catalog, site_rules, document, object, Overwrite::Yes);
    // The defaults fill only what is still missing. Allowed to overwrite, `h1`
    // would silently replace a good feed title with a subheading from inside
    // `<content:encoded>` — see `rssa_data`’s `rulesets/microdata.toml`.
    apply(
        catalog,
        &rssa_data::microdata(),
        document,
        object,
        Overwrite::OnlyIfUnset,
    );
}

/// One rule set, overwriting whatever it matches. The narrow entry point, for
/// tests that are about the priority chain rather than the layering.
fn apply_all(rules: &[ExtractRule], document: &str, object: &mut Object) {
    apply(
        &rssa_core::entity::default_catalog(),
        rules,
        document,
        object,
        Overwrite::Yes,
    )
}

/// Whether a rule set may replace a property that already has a value.
///
/// The distinction between a site's own rules and the shipped defaults. A rule
/// written for a site exists precisely to correct what the feed said, so it
/// overwrites. The defaults fill gaps only — see `rssa_data`’s `rulesets/microdata.toml`.
#[derive(Clone, Copy, PartialEq)]
enum Overwrite {
    Yes,
    /// Only assign where the property is absent.
    OnlyIfUnset,
}

fn apply(
    catalog: &Catalog,
    rules: &[ExtractRule],
    document: &str,
    object: &mut Object,
    overwrite: Overwrite,
) {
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
    let mut by_field: HashMap<&str, Vec<Leaf>> = HashMap::new();
    for leaf in leaves {
        by_field.entry(leaf.field).or_default().push(leaf);
    }

    // The base every relative match resolves against: the document's own
    // address, read ONCE before any rule runs. Read per field, a `url` rule
    // that happened to be processed first — `by_field` is a HashMap, so
    // which field goes first is the hash seed's choice — changed the base
    // for the `img@src` after it, and the same page resolved its image
    // differently from one run to the next.
    let base = object.text("url").and_then(|u| url::Url::parse(u).ok());

    for (property, mut chain) in by_field {
        // A list COLLECTS, so every rule in its chain runs and there is nothing
        // to short-circuit: `article:section` gives the section and
        // `article:tag` the tags, and a page emitting both should end with
        // both rather than whichever rule sorted first.
        //
        // This also settles what "fill only" means for a list, which is not
        // obvious. Adding a category is not overwriting one, so the defaults
        // are allowed to contribute to a list the feed already populated —
        // union, not replacement — where for a single value they would step
        // aside. That falls out of the check below reading `text()`, which is
        // `None` for a list, but it is intentional and not an accident of it.
        let collects = is_many(catalog, &object.kind, property);

        // Asked before any rule in the chain runs, not after one matches: a
        // fallback that cannot assign should not be evaluated at all, and on a
        // full-content feed that is most of them.
        if overwrite == Overwrite::OnlyIfUnset && object.text(property).is_some() {
            continue;
        }

        // Highest priority first; equal priorities keep declaration order, so a
        // rule set that sets none behaves as a plain ordered list.
        chain.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.seq.cmp(&b.seq)));

        for leaf in chain {
            let rule = leaf.rule;
            let Some(matched) = evaluate(rule, &documents[leaf.document]) else {
                continue;
            };
            if let Some(value) = meaningful(rule, matched) {
                // Normalized HERE, while the rule and the page are both still
                // in hand. The rule may name a normalizer; otherwise the
                // property's declared kind chooses one. Either way what leaves
                // this stage is clean, so nothing downstream has to know that
                // an article's prose is called `content`.
                let Some(value) =
                    normalized(catalog, rule, property, &object.kind, value, base.as_ref())
                else {
                    continue;
                };
                assign(catalog, object, property, value);
                // Which rule wrote it, as `kind:value` — the selector, which
                // is what "the author is wrong" has to resolve to before
                // anybody can act on it. `Object::property_source` was
                // declared, stored and read back for this, and nothing wrote
                // it until now.
                object.property_source.insert(
                    property.to_string(),
                    format!("{}:{}", rule.kind.as_str(), rule.value),
                );
                if !collects {
                    // Won. Everything below it in the chain is a fallback that
                    // is now not needed, and is never run.
                    break;
                }
            }
        }
    }
}

/// Run a rule set against a document and return what each field settled on.
///
/// Exposed so the priority chain can be tested for the thing that matters —
/// which rule wins, and which are never run — without building an `Object`, a
/// `Batch` and a store around it. The stage itself goes through the same
/// `apply_all`, so this is the real path and not a parallel one.
pub fn extract_for_test(rules: &[ExtractRule], document: &str) -> HashMap<String, String> {
    run_for_test(rules, document, false)
}

/// The same, through the layering the stage actually applies: these rules, then
/// the shipped defaults filling what is left.
pub fn extract_layered_for_test(
    site_rules: &[ExtractRule],
    document: &str,
) -> HashMap<String, String> {
    run_for_test(site_rules, document, true)
}

fn run_for_test(rules: &[ExtractRule], document: &str, layered: bool) -> HashMap<String, String> {
    let mut object = Object::empty("article");
    if layered {
        apply_rules(rules, document, &mut object);
    } else {
        apply_all(rules, document, &mut object);
    }

    let mut out = HashMap::new();
    for (name, value) in &object.properties {
        if let rssa_core::entity::PropertyValue::Text(text) = value {
            out.insert(name.clone(), text.clone());
        }
    }
    out
}

/// One rule that assigns a property, with the document it applies to.
struct Leaf<'a> {
    field: &'a str,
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

        let Some(field) = rule.field.as_deref() else {
            continue;
        };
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
            first_meaningful(html.select(&selector).map(|e| e.inner_html()))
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

        RuleKind::Attr => {
            let (selector, attribute) = split_attr(&rule.value)?;
            let selector = scraper::Selector::parse(selector).ok()?;
            let html = scraper::Html::parse_fragment(document);
            first_meaningful(
                html.select(&selector)
                    .filter_map(|e| e.value().attr(attribute))
                    .map(str::to_string),
            )
        }

        RuleKind::JsonLd => {
            let (kind, path) = split_jsonld(&rule.value);
            json_ld_blocks(document)
                .into_iter()
                .flat_map(flatten_json_ld)
                .filter(|node| kind.is_none_or(|k| has_type(node, k)))
                .find_map(|node| lookup(&node, path))
        }
    }
}

/// The first match with something in it, rather than simply the first match.
///
/// Templates emit empty tags. `<meta name="author" content="">` above the real
/// byline, `<h1></h1>` in a header before the article's own — both ordinary,
/// and both make "take the first match" report the field as ABSENT while the
/// value sits two elements below. The rule then falls through to the next in
/// its priority chain, or the property is simply missing, and nothing says why.
///
/// Shared by `css` and `attr` because they are the same question asked of
/// different parts of an element, and two copies of this would drift.
fn first_meaningful(mut matches: impl Iterator<Item = String>) -> Option<String> {
    matches.find(|m| !m.trim().is_empty())
}

/// `selector@attribute`, split on the LAST `@`.
///
/// The last, because a selector may legitimately contain one inside a quoted
/// value — `meta[content="a@b"]@content` — and splitting on the first would cut
/// the selector in half and leave an attribute nobody asked for.
fn split_attr(value: &str) -> Option<(&str, &str)> {
    let (selector, attribute) = value.rsplit_once('@')?;
    let (selector, attribute) = (selector.trim(), attribute.trim());
    (!selector.is_empty() && !attribute.is_empty()).then_some((selector, attribute))
}

/// `Type/path` or just `path`.
///
/// A `/` never appears in a compacted schema.org property name, which is what
/// pages actually publish. The type filter matters because one page carries
/// several unrelated objects — an `Organization` with a `name`, a `Person` with
/// a `name`, a `NewsArticle` with a `headline` — and an unscoped `name` takes
/// whichever the publisher happened to emit first.
fn split_jsonld(value: &str) -> (Option<&str>, &str) {
    match value.split_once('/') {
        Some((kind, path)) if !kind.trim().is_empty() && !path.trim().is_empty() => {
            (Some(kind.trim()), path.trim())
        }
        _ => (None, value.trim()),
    }
}

/// Every `<script type="application/ld+json">` on the page, parsed.
///
/// A block that is not valid JSON is skipped rather than failing the rule: one
/// broken widget must not take the page's real metadata with it, and a
/// surprising number of sites emit two blocks where one is malformed.
fn json_ld_blocks(document: &str) -> Vec<serde_json::Value> {
    let Ok(selector) = scraper::Selector::parse(r#"script[type="application/ld+json"]"#) else {
        return Vec::new();
    };
    scraper::Html::parse_fragment(document)
        .select(&selector)
        .filter_map(|e| serde_json::from_str(&e.inner_html()).ok())
        .collect()
}

/// One block into the objects it actually contains.
///
/// Publishers emit three shapes and all three are common: a bare object, an
/// array of them, and — from every WordPress site running Yoast — a single
/// object whose `@graph` holds the real ones. Reading only the first shape
/// means the tool works on hand-written markup and silently finds nothing on
/// the sites that generate it.
fn flatten_json_ld(node: serde_json::Value) -> Vec<serde_json::Value> {
    match node {
        serde_json::Value::Array(items) => items.into_iter().flat_map(flatten_json_ld).collect(),
        serde_json::Value::Object(ref map) => match map.get("@graph") {
            Some(graph) => flatten_json_ld(graph.clone()),
            None => vec![node],
        },
        _ => Vec::new(),
    }
}

/// Whether a node declares this `@type`.
///
/// `@type` is a string or an array of them — an object can be both a
/// `NewsArticle` and an `Article` — and the comparison ignores case because
/// publishers are not consistent about it.
fn has_type(node: &serde_json::Value, wanted: &str) -> bool {
    match node.get("@type") {
        Some(serde_json::Value::String(t)) => type_matches(t, wanted),
        Some(serde_json::Value::Array(types)) => types
            .iter()
            .filter_map(|t| t.as_str())
            .any(|t| type_matches(t, wanted)),
        _ => false,
    }
}

/// One `@type` against one rule's type name, with a leading `*` meaning
/// "anything ending in this".
///
/// schema.org is a type HIERARCHY and a publisher may legitimately use any
/// subtype: `NewsArticle` has six of them and BBC emits `ReportageNewsArticle`
/// on every story. An exact match reads that page as having no article in it at
/// all, and the failure is total and silent — the rules find nothing, the
/// defaults fall through to `<h1>`, and the JSON-LD sitting right there is
/// never consulted.
///
/// The alternatives were both worse. Writing a rule per subtype means six
/// copies of every JSON-LD rule and a JSON parse per copy, on the hot path.
/// Teaching rssa the schema.org hierarchy means shipping and maintaining
/// somebody else's ontology to answer one question. A suffix match answers it
/// exactly: every `*NewsArticle` subtype is named for what it is.
///
/// Deliberately not a general glob. `*` only leads, and only ever matches a
/// suffix, so a rule cannot quietly widen into matching the `Organization` and
/// `BreadcrumbList` objects that sit beside the article on the same page —
/// which is the specific way JSON-LD rules go wrong.
fn type_matches(found: &str, wanted: &str) -> bool {
    match wanted.strip_prefix('*') {
        // `get`, not an index. `found` is an `@type` taken verbatim from
        // somebody else's page, and `found.len() - suffix.len()` is a BYTE
        // offset that need not fall on a character boundary: a Russian
        // publisher emitting `"@type":"Статья"` (12 bytes, 6 characters)
        // against the shipped `*Article` rule computes byte 5, which is a
        // continuation byte, and indexing there panics — in the `fields`
        // stage, taking the whole batch with it.
        //
        // `get` returns `None` for that offset instead, which is also the
        // right ANSWER: a suffix that is not aligned to a character boundary
        // cannot be equal to one, so a non-boundary index is a non-match.
        Some(suffix) => found
            .get(found.len().wrapping_sub(suffix.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix)),
        None => found.eq_ignore_ascii_case(wanted),
    }
}

/// Follow a dotted path and render what is there as a string.
///
/// An array on the way through takes its first element: `author` is routinely
/// a list even when there is one author, and `author.name` meaning "the first
/// author's name" is what anybody writing that path intends.
fn lookup(node: &serde_json::Value, path: &str) -> Option<String> {
    let mut at = node;
    for segment in path.split('.') {
        let segment = segment.trim();
        if segment.is_empty() {
            return None;
        }
        // Step into a list before looking up the key, so `author.name` works
        // whether `author` is an object or an array of them.
        if let serde_json::Value::Array(items) = at {
            at = items.first()?;
        }
        at = at.get(segment)?;
    }
    if let serde_json::Value::Array(items) = at {
        at = items.first()?;
    }
    match at {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        // An object or a null is not a value a property can hold. Returning its
        // JSON would store `{"@type":"Person","name":"…"}` as an author.
        _ => None,
    }
}

/// Write a matched value onto the object.
///
/// The field enum still names WHICH property, because rules are not yet keyed
/// by property name — that is the next step. What changed is where the value
/// lands: a declared property rather than a struct field, so a rule can fill
/// something the article type gained without this function knowing about it.
///
/// # A `many` property collects rather than replaces
///
/// `categories` is declared `many`, and a rule filling it with a single string
/// stored `PropertyValue::Text` where every reader expects a `List` — so the
/// category was written, and then invisible to the topics code, to the
/// exporters and to `normalize`'s cleaning pass, all of which match on `List`
/// and fall through anything else. Nothing errored.
///
/// It also means several rules can contribute: `article:section` gives the
/// section and `article:tag` the tags, and an article that emits both should
/// end up with both rather than whichever rule ran last. That is why this is a
/// union and not an overwrite, and why the `many` case does not participate in
/// the first-match short-circuit the same way — see [`collect`].
fn assign(catalog: &Catalog, object: &mut Object, property: &str, value: String) {
    let trimmed = value.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    if is_many(catalog, &object.kind, property) {
        let mut values: Vec<PropertyValue> = match object.properties.get(property) {
            Some(PropertyValue::List(existing)) => existing.clone(),
            // A `Text` already there is what this function used to write. Keep
            // it as the first element rather than discarding somebody's value.
            Some(PropertyValue::Text(one)) => vec![PropertyValue::Text(one.clone())],
            _ => Vec::new(),
        };
        let already = values
            .iter()
            .any(|v| matches!(v, PropertyValue::Text(t) if t == &trimmed));
        if !already {
            values.push(PropertyValue::Text(trimmed));
        }
        object
            .properties
            .insert(property.to_string(), PropertyValue::List(values));
        return;
    }
    object.set_text(property, trimmed);
}

/// Whether `property` of `kind` holds a list, by the catalog in hand.
fn is_many(catalog: &Catalog, kind: &str, property: &str) -> bool {
    catalog
        .get_type(kind)
        .and_then(|t| t.properties.iter().find(|p| p.name == property))
        .is_some_and(|p| p.many)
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
            RuleKind::Attr => {
                let (selector, _) = split_attr(&rule.value).ok_or_else(|| {
                    format!(
                        "`{}` is not an attribute rule: write it as \
                         `selector@attribute`, e.g. `meta[property=\"og:title\"]@content`",
                        rule.value
                    )
                })?;
                scraper::Selector::parse(selector)
                    .map_err(|e| format!("`{selector}` is not a CSS selector: {e}"))?;
            }
            RuleKind::JsonLd => {
                let (_, path) = split_jsonld(&rule.value);
                if path.is_empty() || path.split('.').any(|s| s.trim().is_empty()) {
                    return Err(format!(
                        "`{}` is not a JSON-LD path: write a dotted path, \
                         optionally scoped to a type — `headline`, `author.name`, \
                         `NewsArticle/datePublished`",
                        rule.value
                    ));
                }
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

        if !rule.kind.yields_markup() && !rule.rules.is_empty() {
            // Asked of the KIND rather than named here, so a kind added later
            // cannot be forgotten — see `RuleKind::yields_markup`. XPath yields
            // a node's string value with every tag stripped, an attribute is a
            // string, and a JSON-LD path is a JSON value; children of any of
            // them would be handed prose and match nothing, silently, on a rule
            // that stores fine and prints as though it were in force.
            return Err(format!(
                "the {} rule `{}` has rules beneath it, which cannot work: it \
                 yields text, not markup, so its children would have no elements \
                 left to match. Narrow with a CSS selector (or a regex) and use \
                 {} for the value itself",
                rule.kind.as_str(),
                rule.value,
                rule.kind.as_str()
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

/// Normalize what a rule matched.
///
/// The rule's own `normalizer` when it names one — it read the page and may
/// know something the property cannot — otherwise the one for the target
/// property's declared kind, which is right almost always.
///
/// `None` drops the match and lets the next rule in the chain try, which is the
/// same treatment a failed `validation` gets: a value that normalizes to
/// nothing did not really match.
fn normalized(
    catalog: &Catalog,
    rule: &ExtractRule,
    property: &str,
    kind: &str,
    value: String,
    base: Option<&url::Url>,
) -> Option<String> {
    let by_rule = rule
        .normalizer
        .as_deref()
        .and_then(crate::normalizers::by_name);

    let by_property = || {
        catalog
            .get_type(kind)
            .and_then(|t| t.properties.iter().find(|p| p.name == property))
            .map(|p| p.kind)
    };

    let Some(with) = by_rule.or_else(by_property) else {
        // Nothing says how to treat it. Leave it as the page gave it rather
        // than guessing at a kind.
        return Some(value);
    };

    let ctx = crate::normalizers::Context {
        base: base.cloned(),
        now: chrono::Utc::now(),
    };
    match crate::normalizers::normalize(with, &value, &ctx) {
        Some(rssa_core::entity::PropertyValue::Text(s)) => Some(s),
        Some(other) => Some(match other {
            rssa_core::entity::PropertyValue::Int(i) => i.to_string(),
            rssa_core::entity::PropertyValue::Float(f) => f.to_string(),
            rssa_core::entity::PropertyValue::Bool(b) => b.to_string(),
            rssa_core::entity::PropertyValue::Text(s) => s,
            rssa_core::entity::PropertyValue::List(_) => return None,
        }),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    //! The private parsers behind `attr` and `jsonld`.
    //!
    //! Reached through `evaluate` from outside, which means an edge case here
    //! surfaces as "the rule matched nothing" — indistinguishable from a
    //! selector that is simply wrong about the page. These pin the parsing
    //! itself, where the answer is unambiguous.

    use super::*;

    // ------------------------------------------------------------ split_attr

    #[test]
    fn an_attribute_rule_splits_on_the_last_at_sign() {
        assert_eq!(
            split_attr(r#"meta[property="og:title"]@content"#),
            Some((r#"meta[property="og:title"]"#, "content"))
        );
    }

    #[test]
    fn a_selector_may_contain_an_at_sign_of_its_own() {
        // Splitting on the FIRST `@` cuts the selector in half and leaves an
        // attribute nobody asked for — and the result still parses as *a*
        // selector, so the rule stores fine and matches nothing.
        assert_eq!(
            split_attr(r#"meta[content="a@b"]@content"#),
            Some((r#"meta[content="a@b"]"#, "content"))
        );
    }

    #[test]
    fn either_half_missing_is_not_an_attribute_rule() {
        for value in ["meta[name=x]", "@content", "meta@", "@", "", "   @  "] {
            assert_eq!(split_attr(value), None, "`{value}` must be refused");
        }
    }

    #[test]
    fn surrounding_space_is_not_part_of_either_half() {
        assert_eq!(split_attr("  html  @  lang  "), Some(("html", "lang")));
    }

    // ---------------------------------------------------------- split_jsonld

    #[test]
    fn a_json_ld_path_may_be_scoped_to_a_type() {
        assert_eq!(
            split_jsonld("NewsArticle/author.name"),
            (Some("NewsArticle"), "author.name")
        );
    }

    #[test]
    fn an_unscoped_path_is_left_whole() {
        assert_eq!(split_jsonld("author.name"), (None, "author.name"));
    }

    #[test]
    fn a_half_written_scope_is_treated_as_no_scope() {
        // `/headline` and `NewsArticle/` are typos. Reading either as a scope
        // would silently filter to a type called "" or look up a path of "",
        // and both find nothing — so they fall through to the unscoped
        // reading, which at least does something, and `validate` refuses the
        // empty path outright.
        assert_eq!(split_jsonld("/headline"), (None, "/headline"));
        assert_eq!(split_jsonld("NewsArticle/"), (None, "NewsArticle/"));
    }

    // ---------------------------------------------------------------- lookup

    fn json(s: &str) -> serde_json::Value {
        serde_json::from_str(s).expect("valid json")
    }

    #[test]
    fn a_dotted_path_walks_nested_objects() {
        let node = json(r#"{"author":{"name":"Jane Smith"}}"#);
        assert_eq!(lookup(&node, "author.name"), Some("Jane Smith".into()));
    }

    #[test]
    fn a_list_on_the_way_takes_its_first_element() {
        // `author` is routinely a list even with one author, and "the first
        // author's name" is what anybody writing `author.name` intends.
        let node = json(r#"{"author":[{"name":"First"},{"name":"Second"}]}"#);
        assert_eq!(lookup(&node, "author.name"), Some("First".into()));
    }

    #[test]
    fn a_list_at_the_end_takes_its_first_element_too() {
        let node = json(r#"{"keywords":["business","rates"]}"#);
        assert_eq!(lookup(&node, "keywords"), Some("business".into()));
    }

    #[test]
    fn numbers_and_booleans_render_as_themselves() {
        let node = json(r#"{"wordCount":812,"isAccessibleForFree":true}"#);
        assert_eq!(lookup(&node, "wordCount"), Some("812".into()));
        assert_eq!(lookup(&node, "isAccessibleForFree"), Some("true".into()));
    }

    #[test]
    fn a_path_landing_on_an_object_yields_nothing() {
        // Rendering it would store `{"@type":"Person","name":"…"}` as an
        // author, which is worse than an empty one because it looks extracted.
        let node = json(r#"{"author":{"@type":"Person","name":"Jane"}}"#);
        assert_eq!(lookup(&node, "author"), None);
    }

    #[test]
    fn a_missing_or_null_segment_yields_nothing() {
        let node = json(r#"{"author":{"name":null}}"#);
        assert_eq!(lookup(&node, "author.name"), None);
        assert_eq!(lookup(&node, "author.email"), None);
        assert_eq!(lookup(&node, "nothing.here"), None);
    }

    #[test]
    fn an_empty_segment_is_refused_rather_than_skipped() {
        // `author..name` is a typo. Skipping the empty segment would quietly
        // find the right value and teach somebody the wrong syntax.
        let node = json(r#"{"author":{"name":"Jane"}}"#);
        assert_eq!(lookup(&node, "author..name"), None);
        assert_eq!(lookup(&node, ""), None);
    }

    // -------------------------------------------------------------- has_type

    #[test]
    fn a_type_matches_a_string_or_one_entry_of_a_list() {
        // An object is often both an `Article` and a `NewsArticle`, and
        // matching only a bare string would miss every page that says so.
        assert!(has_type(&json(r#"{"@type":"NewsArticle"}"#), "NewsArticle"));
        assert!(has_type(
            &json(r#"{"@type":["Article","NewsArticle"]}"#),
            "NewsArticle"
        ));
        assert!(!has_type(
            &json(r#"{"@type":"Organization"}"#),
            "NewsArticle"
        ));
        assert!(!has_type(&json(r#"{"headline":"x"}"#), "NewsArticle"));
    }

    #[test]
    fn a_type_is_matched_without_regard_to_case() {
        // Publishers are not consistent about it.
        assert!(has_type(&json(r#"{"@type":"newsarticle"}"#), "NewsArticle"));
    }

    #[test]
    fn a_non_ascii_type_does_not_panic_the_stage() {
        // `@type` comes verbatim from somebody else's page, and the suffix
        // match computed a BYTE offset into it. A Russian publisher's
        // `"@type":"Статья"` is 12 bytes and 6 characters; against the shipped
        // `*Article` rule that is byte 5, a continuation byte, and indexing
        // there panics inside the `fields` stage and takes the batch with it.
        //
        // The shipped default ruleset applies `*NewsArticle`, `*Article` and
        // `*Posting` JSON-LD rules to EVERY page rssa fetches, so this was one
        // publisher away at all times.
        for found in ["Статья", "記事", "Ș", "🙂🙂", ""] {
            for wanted in ["*NewsArticle", "*Article", "*Posting"] {
                assert!(
                    !type_matches(found, wanted),
                    "`{found}` is not a `{wanted}` — and asking must not panic"
                );
            }
        }
    }

    #[test]
    fn a_suffix_still_matches_what_it_should() {
        // The boundary fix must not have turned the suffix match off: these are
        // the real subtypes it exists for.
        assert!(type_matches("ReportageNewsArticle", "*NewsArticle"));
        assert!(type_matches("NewsArticle", "*NewsArticle"));
        assert!(type_matches("BlogPosting", "*Posting"));
        // And must not have widened: `*` only ever matches a suffix.
        assert!(!type_matches("Organization", "*NewsArticle"));
        assert!(!type_matches("NewsArticleExtra", "*NewsArticle"));
    }

    // ------------------------------------------------------- flatten_json_ld

    #[test]
    fn a_bare_object_is_one_node() {
        let nodes = flatten_json_ld(json(r#"{"@type":"NewsArticle"}"#));
        assert_eq!(nodes.len(), 1);
    }

    #[test]
    fn an_array_becomes_its_elements() {
        let nodes = flatten_json_ld(json(r#"[{"@type":"A"},{"@type":"B"}]"#));
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn a_graph_becomes_what_it_holds() {
        // The shape every WordPress site running Yoast emits. A reader that
        // only understood a bare object would work on hand-written markup and
        // silently find nothing on the sites that generate it.
        let nodes = flatten_json_ld(json(
            r#"{"@context":"https://schema.org","@graph":[{"@type":"A"},{"@type":"B"}]}"#,
        ));
        assert_eq!(nodes.len(), 2);
        assert!(has_type(&nodes[0], "A"));
    }

    #[test]
    fn a_scalar_block_holds_no_nodes() {
        assert!(flatten_json_ld(json("42")).is_empty());
        assert!(flatten_json_ld(json("null")).is_empty());
    }

    // ------------------------------------------------------ first_meaningful

    #[test]
    fn the_first_match_with_something_in_it_wins() {
        // `<meta name="author" content="">` above the real byline is ordinary:
        // a template emits the tag whether or not it has a value. Taking the
        // first match reports the field ABSENT while the value sits below.
        let matches = ["".to_string(), "   ".to_string(), "Jane".to_string()];
        assert_eq!(
            first_meaningful(matches.into_iter()),
            Some("Jane".to_string())
        );
    }

    #[test]
    fn nothing_meaningful_is_nothing() {
        let matches = ["".to_string(), "  \n ".to_string()];
        assert_eq!(first_meaningful(matches.into_iter()), None);
        assert_eq!(first_meaningful(std::iter::empty()), None);
    }
}
