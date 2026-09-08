//! The default extraction rules: the metadata almost every news site publishes.
//!
//! # Why one ruleset can cover most of the web
//!
//! Per-site rules do not scale to two thousand sites, and they were never
//! needed for most of them. News publishers converged years ago on two
//! conventions, because search engines and social networks made them worth
//! emitting:
//!
//! - **Open Graph and friends** — `<meta property="og:title">`,
//!   `article:published_time`, `<link rel="canonical">`.
//! - **schema.org JSON-LD** — a `NewsArticle` with a `headline`, a
//!   `datePublished`, an `author`.
//!
//! So the default is not a guess about any one site; it is the format the sites
//! already agreed on. Per-site rules become *exceptions* that outrank it, which
//! is what makes the priority chain worth having.
//!
//! # Why the priorities are shaped like this
//!
//! Higher wins, and the chain short-circuits at the first meaningful match.
//! The order encodes how much a source is worth trusting:
//!
//! | Priority | Source | Why there |
//! |---|---|---|
//! | 30 | `og:` | What the publisher wrote FOR machines to read. Most reliable, most universal. |
//! | 20 | other `<meta>` | `article:`, `twitter:`, bare `name="author"` — the same intent, less consistently emitted. |
//! | 10 | JSON-LD | Richer and more often wrong: several unrelated objects per page, and generators that emit stale copies. |
//! | 0 | the page itself | `<h1>`, `<title>`. Always present, least precise. |
//!
//! JSON-LD sits *below* the meta tags deliberately. It carries more, but a page
//! routinely holds an `Organization`, a `WebSite` and a `BreadcrumbList`
//! alongside the article, and a path that matches the wrong one is confidently
//! wrong in a way a missing `og:title` is not.
//!
//! Every rule here is a **fallback**: nothing overwrites a value a feed already
//! supplied, because the pipeline only asks these of a document when the
//! property is not already set.

use crate::model::{ExtractRule, RuleKind};

/// Build one rule.
fn rule(kind: RuleKind, field: &str, value: &str, priority: i32) -> ExtractRule {
    ExtractRule {
        field: Some(field.to_string()),
        kind,
        value: value.to_string(),
        priority,
        validation: None,
        rules: Vec::new(),
    }
}

/// A published date has to look like one.
///
/// The single most-often-wrong field: a template that emits
/// `article:published_time` with a placeholder, or a JSON-LD generator that
/// writes `0000-00-00`, produces a date the parser then rejects — and without a
/// validation pattern the chain **stops there** rather than trying the next
/// rule. The pattern is deliberately loose: any ISO-8601-looking start. It is
/// there to make a bad match fall through, not to parse.
const LOOKS_LIKE_A_DATE: &str = r"^\d{4}-\d{2}-\d{2}";

/// An author is a name, not a URL.
///
/// `article:author` is *specified* as a profile URL and about half of
/// publishers put a name in it anyway. Both spellings are common, so refusing
/// the URL and falling through beats storing
/// `https://example.com/authors/jsmith` as a byline.
///
/// **"Contains no colon", not "does not start with `https://`.** The `regex`
/// crate has no look-around — deliberately, it is what buys linear-time
/// matching — so the natural spelling `^(?!https?://)` does not compile, and
/// the validator refuses it. This says the same thing about the input that
/// matters: every URL scheme carries a colon and essentially no byline does.
const NOT_A_URL: &str = r"^[^:]*$";

/// The rules a site gets when nobody has written any for it.
///
/// Ordered by field then priority, which is how `rssa feed rules` prints them
/// and the order somebody reading this file would expect.
pub fn microdata() -> Vec<ExtractRule> {
    use RuleKind::{Attr, Css, JsonLd};

    // Property names, spelled once. Every one is declared by the `article` type
    // in the default catalog, and the API refuses a rule naming anything else.
    const TITLE: &str = "title";
    const SUMMARY: &str = "summary";
    const AUTHOR: &str = "author";
    const URL: &str = "url";
    const LANG: &str = "lang";
    const PUBLISHED_AT: &str = "published_at";

    let mut rules = vec![
        // ------------------------------------------------------------ title
        rule(Attr, TITLE, r#"meta[property="og:title"]@content"#, 30),
        rule(Attr, TITLE, r#"meta[name="twitter:title"]@content"#, 20),
        rule(JsonLd, TITLE, "NewsArticle/headline", 10),
        rule(JsonLd, TITLE, "Article/headline", 10),
        // `<title>` carries the site name and the section as often as not
        // ("Fed holds rates | Business | The Herald"), so it sits below `<h1>`.
        rule(Css, TITLE, "h1", 1),
        rule(Css, TITLE, "title", 0),
        // ---------------------------------------------------------- summary
        rule(
            Attr,
            SUMMARY,
            r#"meta[property="og:description"]@content"#,
            30,
        ),
        rule(Attr, SUMMARY, r#"meta[name="description"]@content"#, 20),
        rule(
            Attr,
            SUMMARY,
            r#"meta[name="twitter:description"]@content"#,
            20,
        ),
        rule(JsonLd, SUMMARY, "NewsArticle/description", 10),
        rule(JsonLd, SUMMARY, "Article/description", 10),
        // ------------------------------------------------------------ author
        rule(Attr, AUTHOR, r#"meta[name="author"]@content"#, 30),
        rule(
            Attr,
            AUTHOR,
            r#"meta[property="article:author"]@content"#,
            20,
        ),
        rule(JsonLd, AUTHOR, "NewsArticle/author.name", 10),
        rule(JsonLd, AUTHOR, "Article/author.name", 10),
        rule(Css, AUTHOR, r#"[rel="author"]"#, 1),
        // --------------------------------------------------------------- url
        // The canonical URL, which is what deduplication wants: the same story
        // reached through a tracking parameter, an AMP path or a syndication
        // partner has one canonical address and several others.
        rule(Attr, URL, r#"link[rel="canonical"]@href"#, 30),
        rule(Attr, URL, r#"meta[property="og:url"]@content"#, 20),
        rule(JsonLd, URL, "NewsArticle/url", 10),
        // -------------------------------------------------------------- lang
        rule(Attr, LANG, "html@lang", 30),
        rule(
            Attr,
            LANG,
            r#"meta[http-equiv="content-language"]@content"#,
            20,
        ),
        rule(JsonLd, LANG, "NewsArticle/inLanguage", 10),
    ];

    // Dates and authors get their validation patterns after the fact, so the
    // list above stays readable as a list of selectors.
    for r in &mut rules {
        if r.field.as_deref() == Some(AUTHOR) && r.kind == Attr {
            r.validation = Some(NOT_A_URL.to_string());
        }
    }

    rules.extend([
        rule(
            Attr,
            PUBLISHED_AT,
            r#"meta[property="article:published_time"]@content"#,
            30,
        ),
        rule(Attr, PUBLISHED_AT, r#"meta[name="date"]@content"#, 20),
        rule(Attr, PUBLISHED_AT, "time[datetime]@datetime", 15),
        rule(JsonLd, PUBLISHED_AT, "NewsArticle/datePublished", 10),
        rule(JsonLd, PUBLISHED_AT, "Article/datePublished", 10),
    ]);
    for r in &mut rules {
        if r.field.as_deref() == Some(PUBLISHED_AT) {
            r.validation = Some(LOOKS_LIKE_A_DATE.to_string());
        }
    }

    rules
}
