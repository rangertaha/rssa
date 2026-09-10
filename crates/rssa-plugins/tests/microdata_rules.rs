//! The two rule kinds that make the microdata defaults expressible.
//!
//! # Why these exist
//!
//! News sites publish their metadata in two places, and before these kinds
//! neither could be reached.
//!
//! **Open Graph and friends put the value in an ATTRIBUTE.** A `css` rule
//! returns an element's inner HTML, and `<meta property="og:title"
//! content="…">` has none — it is a void element. So a ruleset covering the
//! tags almost every publisher emits could not be written down at all.
//!
//! **schema.org puts it in JSON inside a `<script>`.** No selector language
//! reaches into that, and it is the richer of the two: a byline, a section, a
//! modification time.
//!
//! Together they are what lets ONE default ruleset cover most of the web,
//! rather than one per site.

use rssa_core::model::{ExtractRule, RuleKind};
use rssa_plugins::stages::fields::{extract_for_test, extract_layered_for_test, validate};

fn rule(kind: RuleKind, field: &str, value: &str, priority: i32) -> ExtractRule {
    ExtractRule {
        field: Some(field.to_string()),
        kind,
        value: value.into(),
        priority,
        validation: None,
        normalizer: None,
        target: None,
        rules: Vec::new(),
    }
}

/// A page shaped like the ones publishers actually generate.
const PAGE: &str = r##"<html lang="en-GB">
<head>
  <meta charset="utf-8">
  <meta name="author" content="">
  <meta property="og:title" content="Fed holds rates steady">
  <meta property="og:description" content="Rates unchanged for a fourth meeting.">
  <meta property="article:published_time" content="2026-09-08T09:00:00Z">
  <link rel="canonical" href="https://example.com/fed-holds">
  <meta name="author" content="Jane Smith">
  <script type="application/ld+json">{ not json }</script>
  <script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@graph": [
      { "@type": "Organization", "name": "The Example Herald" },
      { "@type": ["Article", "NewsArticle"],
        "headline": "Fed holds rates steady",
        "datePublished": "2026-09-08T09:00:00Z",
        "articleSection": "Business",
        "author": [ { "@type": "Person", "name": "Jane Smith" } ] }
    ]
  }
  </script>
</head>
<body><h1>Fed holds rates steady</h1></body>
</html>"##;

#[test]
fn an_attribute_rule_reads_a_meta_tag() {
    let found = extract_for_test(
        &[rule(
            RuleKind::Attr,
            "title",
            r#"meta[property="og:title"]@content"#,
            10,
        )],
        PAGE,
    );
    assert_eq!(
        found.get("title").map(String::as_str),
        Some("Fed holds rates steady"),
        "a `css` rule on the same tag returns its inner HTML, which for a void \
         element is the empty string — which is why this kind had to exist \
         before the microdata defaults could be written"
    );
}

#[test]
fn a_css_rule_on_the_same_tag_finds_nothing() {
    // The motivating case, pinned. If this ever starts working, `attr` is no
    // longer load-bearing and the defaults could be simplified — but check what
    // changed first, because a `<meta>` has no children to return.
    let found = extract_for_test(
        &[rule(
            RuleKind::Css,
            "title",
            r#"meta[property="og:title"]"#,
            10,
        )],
        PAGE,
    );
    assert_eq!(found.get("title"), None);
}

#[test]
fn an_attribute_rule_skips_an_element_that_has_the_attribute_empty() {
    // This page carries `<meta name="author" content="">` before the real one,
    // which is ordinary: a template emits the tag whether or not it has a
    // value. Taking the first MATCHING element and stopping would report the
    // author as absent while the real one sits two lines below.
    let found = extract_for_test(
        &[rule(
            RuleKind::Attr,
            "author",
            r#"meta[name="author"]@content"#,
            10,
        )],
        PAGE,
    );
    assert_eq!(found.get("author").map(String::as_str), Some("Jane Smith"));
}

#[test]
fn an_attribute_rule_reads_a_link_and_an_html_lang() {
    let found = extract_for_test(
        &[
            rule(RuleKind::Attr, "url", r#"link[rel="canonical"]@href"#, 10),
            rule(RuleKind::Attr, "lang", "html@lang", 10),
        ],
        PAGE,
    );
    assert_eq!(
        found.get("url").map(String::as_str),
        Some("https://example.com/fed-holds")
    );
    assert_eq!(found.get("lang").map(String::as_str), Some("en-GB"));
}

#[test]
fn a_json_ld_rule_reads_a_path_out_of_the_graph() {
    // `@graph` is what every WordPress site running Yoast emits, so a reader
    // that only understood a bare object would work on hand-written markup and
    // silently find nothing on the sites that generate it.
    let found = extract_for_test(&[rule(RuleKind::JsonLd, "title", "headline", 10)], PAGE);
    assert_eq!(
        found.get("title").map(String::as_str),
        Some("Fed holds rates steady")
    );
}

#[test]
fn a_json_ld_path_steps_through_an_array_on_the_way() {
    // `author` is routinely a list even when there is one author, and
    // `author.name` meaning "the first author's name" is what anybody writing
    // that path intends.
    let found = extract_for_test(&[rule(RuleKind::JsonLd, "author", "author.name", 10)], PAGE);
    assert_eq!(found.get("author").map(String::as_str), Some("Jane Smith"));
}

#[test]
fn a_type_scope_picks_the_right_object_out_of_several() {
    // The reason the scope exists. This page has an `Organization` with a
    // `name` and a `Person` with a `name`; an unscoped path takes whichever the
    // publisher happened to emit first, which here is the newspaper rather than
    // the journalist.
    let unscoped = extract_for_test(&[rule(RuleKind::JsonLd, "author", "name", 10)], PAGE);
    assert_eq!(
        unscoped.get("author").map(String::as_str),
        Some("The Example Herald"),
        "unscoped, `name` finds the publisher — which is the mistake the scope \
         is for"
    );

    let scoped = extract_for_test(
        &[rule(
            RuleKind::JsonLd,
            "author",
            "NewsArticle/author.name",
            10,
        )],
        PAGE,
    );
    assert_eq!(scoped.get("author").map(String::as_str), Some("Jane Smith"));
}

#[test]
fn a_type_scope_matches_one_entry_of_a_multi_valued_type() {
    // `"@type": ["Article", "NewsArticle"]` is ordinary — an object is often
    // both — and matching only a bare string would miss every page that says so.
    let found = extract_for_test(
        &[rule(RuleKind::JsonLd, "title", "NewsArticle/headline", 10)],
        PAGE,
    );
    assert_eq!(
        found.get("title").map(String::as_str),
        Some("Fed holds rates steady")
    );
}

#[test]
fn a_malformed_block_does_not_take_the_good_one_with_it() {
    // This page's first `ld+json` block is not JSON at all, which is
    // surprisingly common: one broken widget must not cost the page its real
    // metadata.
    let found = extract_for_test(&[rule(RuleKind::JsonLd, "title", "headline", 10)], PAGE);
    assert!(found.contains_key("title"));
}

#[test]
fn a_json_ld_path_that_lands_on_an_object_yields_nothing() {
    // `author` without `.name` is a `Person` object. Rendering it would store
    // `{"@type":"Person","name":"Jane Smith"}` as the byline — which is worse
    // than an empty author, because it looks extracted.
    let found = extract_for_test(
        &[rule(RuleKind::JsonLd, "author", "NewsArticle/author", 10)],
        PAGE,
    );
    assert_eq!(found.get("author"), None);
}

// ------------------------------------------------------------- validation

#[test]
fn an_attribute_rule_without_an_attribute_is_refused() {
    let err =
        validate(&[rule(RuleKind::Attr, "title", "meta[name=x]", 0)]).expect_err("no `@attribute`");
    assert!(err.contains("selector@attribute"), "got: {err}");
}

#[test]
fn a_selector_containing_an_at_sign_still_splits_correctly() {
    // Split on the LAST `@`: a selector may legitimately contain one inside a
    // quoted value, and splitting on the first would cut it in half.
    validate(&[rule(
        RuleKind::Attr,
        "title",
        r#"meta[content="a@b"]@content"#,
        0,
    )])
    .expect("the selector is `meta[content=\"a@b\"]` and the attribute `content`");
}

#[test]
fn a_text_yielding_rule_cannot_have_children() {
    // Asked of the KIND, so a kind added later cannot be forgotten. Each of
    // these yields text: children would be handed prose, match nothing, and
    // still print in `rssa feed rules` as though they were in force.
    // A value each kind actually accepts, so the refusal under test is the one
    // about children and not a parse error wearing its coat.
    for (kind, value) in [
        (RuleKind::XPath, "//h1"),
        (RuleKind::Attr, "html@lang"),
        (RuleKind::JsonLd, "headline"),
    ] {
        let mut parent = rule(kind, "title", value, 0);
        parent.field = None;
        parent.rules = vec![rule(RuleKind::Css, "title", "h1", 0)];

        let Err(err) = validate(&[parent]) else {
            panic!("{} yields text and must refuse children", kind.as_str());
        };
        assert!(
            err.contains("yields text, not markup"),
            "{}: {err}",
            kind.as_str()
        );
    }
}

#[test]
fn the_kinds_that_do_yield_markup_still_accept_children() {
    for kind in [RuleKind::Css, RuleKind::Regex] {
        let mut parent = rule(kind, "title", "article", 0);
        parent.field = None;
        parent.rules = vec![rule(RuleKind::Css, "title", "h1", 0)];
        validate(&[parent])
            .unwrap_or_else(|e| panic!("{} narrows and must keep working: {e}", kind.as_str()));
    }
}

// ------------------------------------------------------- the shipped defaults

/// A page carrying only Open Graph — no JSON-LD, no useful body.
const OG_ONLY: &str = r#"<html lang="fr">
<head>
  <meta property="og:title" content="La BCE maintient ses taux">
  <meta property="og:description" content="Quatrième réunion sans changement.">
  <meta property="article:published_time" content="2026-09-08T09:00:00Z">
  <meta property="article:author" content="https://example.fr/auteurs/dupont">
  <link rel="canonical" href="https://example.fr/bce-taux">
</head>
<body><div>…</div></body></html>"#;

/// A page carrying only JSON-LD, in the `@graph` shape a generator emits.
const JSONLD_ONLY: &str = r#"<html><head>
  <script type="application/ld+json">
  { "@graph": [
      { "@type": "Organization", "name": "Example Herald" },
      { "@type": "NewsArticle",
        "headline": "Fed holds rates steady",
        "description": "Unchanged for a fourth meeting.",
        "datePublished": "2026-09-08T09:00:00Z",
        "url": "https://example.com/fed",
        "inLanguage": "en",
        "author": { "@type": "Person", "name": "Jane Smith" } } ] }
  </script>
</head><body><h1>Fed holds rates steady</h1></body></html>"#;

#[test]
fn the_defaults_are_valid_rules() {
    // The whole set goes through the same validator the API uses. Nothing else
    // compiles this file, so without it a typo in a selector ships as a rule
    // that silently never fires.
    validate(&rssa_data::microdata()).expect("the shipped default rules must be valid");
}

#[test]
fn the_defaults_read_an_open_graph_page() {
    let found = extract_for_test(&rssa_data::microdata(), OG_ONLY);

    assert_eq!(
        found.get("title").map(String::as_str),
        Some("La BCE maintient ses taux")
    );
    assert_eq!(
        found.get("summary").map(String::as_str),
        Some("Quatrième réunion sans changement.")
    );
    assert_eq!(
        found.get("url").map(String::as_str),
        Some("https://example.fr/bce-taux"),
        "the canonical URL is what deduplication wants: one story reached \
         through a tracking parameter, an AMP path or a syndication partner has \
         one canonical address and several others"
    );
    assert_eq!(found.get("lang").map(String::as_str), Some("fr"));
    assert_eq!(
        found.get("published_at").map(String::as_str),
        Some("2026-09-08T09:00:00Z"),
        "`published_at` is the property the enum could not name, which is why \
         rules are keyed by property now"
    );
    assert_eq!(
        found.get("author"),
        None,
        "`article:author` is specified as a PROFILE URL and this page uses it \
         that way. Storing it would put `https://example.fr/auteurs/dupont` in \
         the byline; the validation pattern makes it fall through instead."
    );
}

#[test]
fn the_defaults_read_a_json_ld_page() {
    let found = extract_for_test(&rssa_data::microdata(), JSONLD_ONLY);

    assert_eq!(
        found.get("title").map(String::as_str),
        Some("Fed holds rates steady")
    );
    assert_eq!(
        found.get("author").map(String::as_str),
        Some("Jane Smith"),
        "scoped to NewsArticle, so it is the journalist and not the \
         `Organization` sitting above it in the same graph"
    );
    assert_eq!(
        found.get("published_at").map(String::as_str),
        Some("2026-09-08T09:00:00Z")
    );
    assert_eq!(found.get("lang").map(String::as_str), Some("en"));
    assert_eq!(
        found.get("url").map(String::as_str),
        Some("https://example.com/fed")
    );
}

#[test]
fn open_graph_outranks_json_ld_when_a_page_has_both() {
    // The order of authority, and the reason for it: JSON-LD carries more but
    // is more often wrong, because a page holds several unrelated objects and a
    // generator will happily emit a stale copy.
    let both = OG_ONLY.replace(
        "</head>",
        r#"<script type="application/ld+json">
           {"@type":"NewsArticle","headline":"A stale headline"}</script></head>"#,
    );
    let found = extract_for_test(&rssa_data::microdata(), &both);
    assert_eq!(
        found.get("title").map(String::as_str),
        Some("La BCE maintient ses taux")
    );
}

#[test]
fn a_placeholder_date_falls_through_rather_than_stopping_the_chain() {
    // The single most-often-wrong field. Without a validation pattern the chain
    // STOPS at the first match, so a template emitting a placeholder would cost
    // the page its real date — which sits two rules below.
    let page = r#"<html><head>
      <meta property="article:published_time" content="unknown">
      <script type="application/ld+json">
      {"@type":"NewsArticle","datePublished":"2026-09-08T09:00:00Z"}</script>
    </head></html>"#;
    let found = extract_for_test(&rssa_data::microdata(), page);
    assert_eq!(
        found.get("published_at").map(String::as_str),
        Some("2026-09-08T09:00:00Z")
    );
}

#[test]
fn a_page_with_nothing_but_a_headline_still_gives_a_title() {
    // The floor. Every rule above this is a fallback chain and `<h1>` is what
    // is left, so a page with no metadata at all is still worth something.
    let found = extract_for_test(
        &rssa_data::microdata(),
        "<html><body><h1>Just a headline</h1></body></html>",
    );
    assert_eq!(
        found.get("title").map(String::as_str),
        Some("Just a headline")
    );
}

#[test]
fn a_site_rule_beats_the_default_for_the_same_property() {
    // A rule written for a site exists to correct what the feed and the page
    // say. It runs first and it overwrites.
    let page = r#"<html><head>
      <meta property="og:title" content="What the publisher told Facebook">
    </head><body><h1 class="headline">What the site actually says</h1></body></html>"#;

    let found = extract_layered_for_test(&[rule(RuleKind::Css, "title", "h1.headline", 0)], page);
    assert_eq!(
        found.get("title").map(String::as_str),
        Some("What the site actually says"),
        "a rule written for this site must beat the shipped default, whatever \
         priorities either carries — they are different layers, not one chain"
    );
}

#[test]
fn the_defaults_still_fill_what_a_site_rule_does_not_cover() {
    // The layer is a floor, not an alternative: one rule for `title` still
    // leaves everything else to the defaults.
    let page = r#"<html lang="de"><head>
      <meta property="og:description" content="Eine Zusammenfassung.">
      <link rel="canonical" href="https://example.de/artikel">
    </head><body><h1 class="headline">Die Schlagzeile</h1></body></html>"#;

    let found = extract_layered_for_test(&[rule(RuleKind::Css, "title", "h1.headline", 0)], page);
    assert_eq!(
        found.get("title").map(String::as_str),
        Some("Die Schlagzeile")
    );
    assert_eq!(
        found.get("summary").map(String::as_str),
        Some("Eine Zusammenfassung.")
    );
    assert_eq!(found.get("lang").map(String::as_str), Some("de"));
    assert_eq!(
        found.get("url").map(String::as_str),
        Some("https://example.de/artikel")
    );
}

#[test]
fn the_defaults_never_overwrite_what_the_feed_already_gave() {
    // THE REGRESSION THIS PREVENTS, and it would have hit everybody.
    //
    // On the default stage chain `fields` runs against the feed's own
    // `<content:encoded>` — an article fragment with no `<meta>` in it, so the
    // Open Graph rules find nothing. But `h1` at priority 1 matches a
    // subheading inside the article body perfectly well, and allowed to
    // overwrite it would silently replace a good feed title with that
    // subheading, on every feed that ships full content.
    let fragment = "<div><h1>A subheading inside the body</h1><p>…</p></div>";

    let mut object = rssa_core::model::Object::empty("article");
    object.set_text("title", "The title the feed gave");

    rssa_plugins::stages::fields::apply_rules(&[], fragment, &mut object);

    assert_eq!(
        object.text("title"),
        Some("The title the feed gave"),
        "the shipped defaults must fill gaps, never replace. The feed's title is \
         what the publisher chose for syndication; an `<h1>` inside the body is \
         whatever the layout happened to put there."
    );
}

/// schema.org is a type hierarchy, and matching `@type` exactly reads a page
/// that uses a subtype as having no article on it at all.
///
/// This is not hypothetical: BBC emits `ReportageNewsArticle` on every story it
/// publishes, and until the shipped rules asked for `*NewsArticle` its JSON-LD
/// was invisible to rssa — no headline, no author, no `dateModified`, and no
/// error anywhere, because "the rules matched nothing" and "the page has no
/// structured data" look identical from inside the extractor.
mod schema_org_subtypes {
    const REPORTAGE: &str = r#"<html><head><script type="application/ld+json">
      {"@context":"http://schema.org","@type":"ReportageNewsArticle",
       "headline":"A story someone reported",
       "datePublished":"2026-09-08T17:09:39.406Z",
       "dateModified":"2026-09-08T19:11:39.033Z"}
    </script></head><body></body></html>"#;

    fn extracted(document: &str) -> rssa_core::model::Object {
        let mut object = rssa_core::model::Object::empty("article");
        rssa_plugins::stages::fields::apply_rules(&[], document, &mut object);
        object
    }

    #[test]
    fn a_newsarticle_subtype_is_read_like_a_newsarticle() {
        let found = extracted(REPORTAGE);
        assert_eq!(found.text("title"), Some("A story someone reported"));
        assert_eq!(
            found.text("modified_at"),
            Some("2026-09-08T19:11:39.033Z"),
            "modified_at has no source on this page but the JSON-LD, so it is \
             the property that proves the subtype was matched"
        );
    }

    #[test]
    fn the_plain_types_still_match_themselves() {
        for kind in ["NewsArticle", "Article", "BlogPosting"] {
            let document = format!(
                r#"<script type="application/ld+json">
                   {{"@type":"{kind}","headline":"Headline for {kind}"}}</script>"#
            );
            assert_eq!(
                extracted(&document).text("title"),
                Some(format!("Headline for {kind}").as_str()),
                "`{kind}` must still match after the wildcard was introduced"
            );
        }
    }

    #[test]
    fn the_wildcard_does_not_reach_the_other_objects_on_the_page() {
        // The specific way JSON-LD rules go wrong: a page carries an
        // Organization, a WebSite and a BreadcrumbList beside the article, and
        // a matcher that widened too far would take the publisher's name as
        // the headline.
        let document = r#"<script type="application/ld+json">
          [{"@type":"Organization","name":"The Herald","headline":"NOT THE STORY"},
           {"@type":"WebSite","name":"herald.example","headline":"ALSO NOT"},
           {"@type":"BreadcrumbList","headline":"DEFINITELY NOT"}]
        </script>"#;
        assert_eq!(
            extracted(document).text("title"),
            None,
            "none of these is an article, so the JSON-LD rules must match none \
             of them"
        );
    }

    #[test]
    fn a_suffix_match_is_a_suffix_and_not_a_substring() {
        // `*Article` must not match a type that merely CONTAINS "Article".
        let document = r#"<script type="application/ld+json">
          {"@type":"ArticleCollectionPage","headline":"A listing page"}</script>"#;
        assert_eq!(extracted(document).text("title"), None);
    }
}

/// A `many` property collects from every rule in its chain instead of stopping
/// at the first.
///
/// Two failures live here, and only the second is obvious.
///
/// The obvious one: `article:section` gives the section and `article:tag` the
/// tags, so a page emitting both should end with both. Short-circuiting on the
/// first match discards whichever sorted second, which for equal priorities is
/// a coin toss decided by file order.
///
/// The quiet one: a single value written to a list property landed as
/// `PropertyValue::Text` where every reader expects `List` — the topics code,
/// the exporters and `normalize`'s cleaning pass all match on `List` and fall
/// through anything else. The category was stored and was invisible, and
/// nothing errored.
mod many_valued_properties {
    use rssa_core::entity::PropertyValue;

    fn categories(document: &str) -> Vec<String> {
        let mut object = rssa_core::model::Object::empty("article");
        rssa_plugins::stages::fields::apply_rules(&[], document, &mut object);
        match object.properties.get("categories") {
            Some(PropertyValue::List(values)) => values
                .iter()
                .filter_map(|v| match v {
                    PropertyValue::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect(),
            Some(other) => panic!(
                "`categories` is declared `many` and must be a List, not {other:?} \
                 — a Text here is stored and then invisible to every reader"
            ),
            None => Vec::new(),
        }
    }

    #[test]
    fn a_section_and_a_tag_both_survive() {
        let found = categories(
            r#"<html><head>
              <meta property="article:section" content="Middle East" />
              <meta property="article:tag" content="Sanctions" />
            </head></html>"#,
        );
        assert!(
            found.contains(&"Middle East".to_string()) && found.contains(&"Sanctions".to_string()),
            "both rules must contribute, got {found:?}"
        );
    }

    #[test]
    fn one_category_is_still_a_list() {
        assert_eq!(
            categories(r#"<meta property="article:section" content="Business" />"#),
            vec!["Business".to_string()]
        );
    }

    #[test]
    fn the_same_category_twice_is_stored_once() {
        // A page emitting a section that is also one of its tags. Two elements
        // reading "Technology" is not two categories.
        let found = categories(
            r#"<meta property="article:section" content="Technology" />
               <meta property="article:tag" content="Technology" />"#,
        );
        assert_eq!(found, vec!["Technology".to_string()]);
    }

    #[test]
    fn a_page_with_no_categories_gains_none() {
        assert!(categories("<html><head><title>A story</title></head></html>").is_empty());
    }

    #[test]
    fn a_single_valued_property_still_stops_at_the_first_match() {
        // The other half of the change. `title` must NOT collect: og:title wins
        // and the JSON-LD headline below it is never even evaluated.
        let mut object = rssa_core::model::Object::empty("article");
        rssa_plugins::stages::fields::apply_rules(
            &[],
            r#"<html><head>
              <meta property="og:title" content="The Open Graph title" />
              <script type="application/ld+json">
                {"@type":"NewsArticle","headline":"The JSON-LD headline"}</script>
            </head></html>"#,
            &mut object,
        );
        assert_eq!(object.text("title"), Some("The Open Graph title"));
        assert!(
            matches!(object.properties.get("title"), Some(PropertyValue::Text(_))),
            "a single-valued property must stay Text"
        );
    }
}
