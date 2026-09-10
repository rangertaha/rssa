//! The domain types that flow between lanes.
//!
//! These deliberately do **not** depend on SurrealDB. `rssa-store` maps them to
//! and from records, so a plugin author never links a database.
//!
//! The shape follows the diagram: a [`Domain`] owns a tree of [`Uri`]s
//! (the `DOMAIN -> URI -> URI` chain, via [`Uri::parent`]), each URI is
//! fetched by one or more downloaders, and each fetch yields [`RawItem`]s that
//! the pipeline turns into [`Object`]s.

use crate::entity::PropertyValue;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use url::Url;

macro_rules! id_type {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(s: impl Into<String>) -> Self { Self(s.into()) }
            pub fn as_str(&self) -> &str { &self.0 }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name { fn from(s: String) -> Self { Self(s) } }
        impl From<&str> for $name { fn from(s: &str) -> Self { Self(s.to_string()) } }
    };
}

id_type!(/// Identifier of a [`Domain`] record.
    DomainId);
id_type!(/// Identifier of a [`Uri`] record.
    UriId);
id_type!(/// Identifier of a [`Topic`] record.
    TopicId);
id_type!(/// Identifier of a [`Subscription`] record.
    SubscriptionId);
id_type!(/// Identifier of an [`Object`] record.
    ObjectId);
id_type!(/// Identifier of a [`Mapping`] record.
    MappingId);

/// A site items are collected from — the root of a `DOMAIN -> URI` tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Domain {
    pub id: DomainId,
    /// Bare host, e.g. `news.ycombinator.com`.
    pub host: String,
    pub title: Option<String>,
    pub enabled: bool,
    pub tags: Vec<String>,
    /// How many distinct objects this site's URIs found. Derived per read from
    /// the `found` edges, never stored: summing the URIs' own counts counted a
    /// story every section feed carries once per feed.
    #[serde(default)]
    pub object_count: u64,
    /// The language this site publishes in, as a BCP-47 tag: `en`, `fr`,
    /// `pt-BR`.
    ///
    /// A site's language is a property of the site, and knowing it up front is
    /// worth more than detecting it per article: it seeds the detector, it lets
    /// a reader filter by language before anything has been fetched, and it is
    /// the difference between "a global news service" and "a news service that
    /// assumes English".
    ///
    /// `None` means unknown, not English. The `language` stage still detects
    /// per object, because a site can carry a wire story in another language and
    /// the article is the thing being searched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Health of a URI, as shown in the TUI's `ST` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UriStatus {
    /// Never fetched.
    New,
    /// Last run succeeded.
    Ok,
    /// Last run failed; still being retried.
    Error,
    /// Failing repeatedly; the scheduler is holding off until `backoff_until`.
    Backoff,
    /// Disabled by the user; the scheduler skips it entirely.
    Disabled,
}

impl UriStatus {
    /// Whether this URI is failing.
    ///
    /// "Unhealthy" means `Error` or `Backoff` — not `Disabled`, which is a
    /// choice the user made and not a fault, and not `New`, which has not been
    /// tried yet. Both exclusions are easy to get wrong from memory, and the
    /// definition was written out at five call sites — the engine's health
    /// count, the CLI summary, the TUI header, the desktop window and a test —
    /// before it lived here. Count failing URIs through this method rather
    /// than matching the variants again, so the four displays cannot disagree
    /// about how many feeds are broken.
    pub fn is_unhealthy(self) -> bool {
        matches!(self, Self::Error | Self::Backoff)
    }
}

/// A URI that is fetched on a schedule — the `URI` nodes in the diagram.
///
/// A URI names *several* downloaders. The engine runs each of them against
/// this URL and merges their item sets, which is the `RSS`/`HTML` fan-out and
/// `MERGE` node from the architecture sketch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Uri {
    pub id: UriId,
    pub domain: DomainId,
    /// The URI that was discovered under this one, forming the `URI -> URI` chain.
    pub parent: Option<UriId>,
    pub url: Url,
    pub title: Option<String>,
    /// Names of registered downloader plugins to run, e.g. `["feed", "html"]`.
    pub downloaders: Vec<String>,
    /// Cron expressions or `@` macros. Repeatable `-s` on the CLI lands here.
    pub schedules: Vec<String>,
    /// What the `optimise-schedule` job worked out from this URI's history.
    ///
    /// Separate from `schedules`, which is what the OPERATOR asked for. The
    /// planner prefers this when set, so the two never both fire — a URI polled
    /// on a cron AND a learned interval would be polled twice.
    ///
    /// Writing the learned value into `schedules` would destroy the operator's
    /// expression, and turning prediction off would then mean restoring config
    /// from memory rather than clearing a field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_schedule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_at: Option<DateTime<Utc>>,
    /// Why the job chose it, for whoever asks why a feed is polled every four
    /// hours. A learned schedule with no stated reason is a number nobody can
    /// argue with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_reason: Option<String>,
    /// Per-URI plugin options, keyed by plugin name.
    #[serde(default)]
    pub config: BTreeMap<String, toml::Value>,
    /// How to pull fields out of this URI's documents, when the feed's own
    /// values need it. Empty for the overwhelming majority of feeds.
    #[serde(default)]
    pub extract_rules: Vec<ExtractRule>,
    pub enabled: bool,
    /// The column as stored. **Read [`Uri::status`] instead**, unless you are
    /// the code that writes this row.
    ///
    /// The name is deliberately awkward. Runnability has always depended on two
    /// fields, `enabled` and this one, and every renderer that read only this
    /// one was wrong: a disabled feed kept whatever it had — `ok`, or `error`
    /// from before it was switched off — and was displayed and counted as
    /// though it were still being fetched. Three renderers were fixed by
    /// hand and a fourth, the `/stats` failure counters, was found still
    /// reading the raw column a day later.
    ///
    /// So the field is renamed rather than merely documented: every reader is
    /// now a compile error until it goes through the accessor, which is the
    /// only way this codebase has of enumerating the population a fix has to
    /// cover.
    #[serde(rename = "status")]
    pub stored_status: UriStatus,
    /// HTTP validators, so an unchanged feed costs one 304.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_run: Option<DateTime<Utc>>,
    pub next_run: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub failure_count: u32,
    pub backoff_until: Option<DateTime<Utc>>,
    pub object_count: u64,
    /// Whether a live WebSub subscription is delivering this feed.
    ///
    /// **Derived on every read**, not a column: a cached copy of it is the
    /// "derived state, silently stale" shape this project has retired once
    /// already, and the failure it produces here is the worst available — a
    /// subscription that lapsed while the daemon was stopped would leave the
    /// feed permanently unpolled and permanently reported healthy.
    ///
    /// Read by [`Self::is_runnable`], which is the only reason it exists.
    #[serde(default)]
    pub push_active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The status to SHOW for a source, which is not always the one stored.
///
/// Runnability has always depended on two fields — `enabled` and `status` — and
/// only one of them was ever displayed. Nothing writes `UriStatus::Disabled`
/// (the store's `update` sets `enabled` and leaves `status` alone), so
/// `rssa feed update --disable` left the row reading `ok` and both the CLI and
/// the TUI reported the feed healthy and green while it would never be fetched
/// again. The whole-domain switch disables children through the same call, so
/// turning off a site did the same thing to every feed under it.
///
/// Every place that renders a URI's state goes through this, and so does
/// [`Uri::is_runnable`], so the answer shown and the answer acted on cannot
/// drift apart. That the `Disabled` variant existed with a label, a colour and
/// no writer is what the three "declared and never consumed" guards are about.
pub fn display_status(enabled: bool, status: UriStatus) -> UriStatus {
    if enabled {
        status
    } else {
        UriStatus::Disabled
    }
}

impl Uri {
    /// What this URI's state actually is, and what every reader wants.
    ///
    /// `enabled` and [`stored_status`](Self::stored_status) together; see that
    /// field for why reading it directly is a mistake with a history.
    pub fn status(&self) -> UriStatus {
        display_status(self.enabled, self.stored_status)
    }

    /// Whether the scheduler should consider this URI right now.
    ///
    /// A feed with a **live WebSub subscription is not polled**. That is the
    /// whole return on push: latency falls from half the poll interval to a
    /// couple of seconds *and* request volume falls with it, because the poll
    /// stops. Keeping both would be paying for the feature twice.
    ///
    /// Only `Active` counts. A `pending` subscription may never be verified and
    /// a `failed` one certainly will not deliver, so anything short of live
    /// falls back to polling — the safe direction, because an unnecessary poll
    /// costs a conditional GET and a missed one costs silence.
    pub fn is_runnable(&self, now: DateTime<Utc>) -> bool {
        self.status() != UriStatus::Disabled
            && !self.push_active
            && self.backoff_until.is_none_or(|until| now >= until)
    }
}

/// How to pull one field out of a document.
///
/// Feeds are inconsistent about what they put in a field. A `<description>` is
/// often a slab of HTML with the real summary somewhere inside it, next to a
/// share widget and a tracking pixel; a `<title>` sometimes carries the site
/// name, the section and the headline joined by pipes. A rule says where the
/// value actually is.
///
/// Rules **nest**. A rule with children does not assign anything itself: it
/// narrows the document, and its children run against what it matched. That is
/// what makes a page with the data spread around it tractable — select the
/// article, then pull the headline, the byline and the date out of that, rather
/// than writing three selectors that each have to be right about the whole
/// page.
///
/// ```toml
/// [[extract_rules]]                 # narrow to the article
/// type = "css"
/// value = "article.post"
///
///   [[extract_rules.rules]]         # and inside it:
///   field = "title"
///   type = "css"
///   value = "h1"
///
///   [[extract_rules.rules]]
///   field = "author"
///   type = "regex"
///   value = "by ([^<]+)"
/// ```
// `PartialEq` but not `Eq`, because `weight` is an `f32`. Rules are compared for
// equality in tests and when deciding whether an update changed anything;
// neither needs the reflexivity `Eq` promises, and no rule is ever a key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ExtractRule {
    /// Which **property** to assign the match to — `title`, `published_at`,
    /// `full_name`. Absent on a rule that only narrows, that is, one with
    /// children.
    ///
    /// A name rather than a closed enum, because a rule targets a property of a
    /// TYPE and types are declared at runtime. The enum it replaced held six
    /// variants fixed at compile time, so a rule could not name `published_at`
    /// — which the article type has declared all along — and could never name
    /// anything on a type an agent added. A variant per property would have
    /// meant a release for every type somebody declares.
    ///
    /// Checked against the type when rules are WRITTEN, not here: an
    /// unrecognised property is a `400` listing the declared names, rather than
    /// a rule that stores fine and silently assigns nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// How `value` is interpreted.
    #[serde(rename = "type")]
    pub kind: RuleKind,
    /// The selector, the XPath expression, or the pattern.
    pub value: String,
    /// The order rules for one field are tried in. Higher goes first.
    ///
    /// Rules targeting a field are sorted by priority and run **in order until
    /// one yields meaningful data** — non-empty after trimming, and (once
    /// properties carry a declared kind) coercible to it. The first that does
    /// wins, and the rest are never evaluated.
    ///
    /// That short-circuit is the point, not an optimisation detail. It is how
    /// "try the precise selector, fall back to the general one" is expressed:
    /// `.byline .author` at 10 and a `meta[name=author]` fallback at 0 do the
    /// right thing whichever order they are written in, and on a page where the
    /// byline exists the fallback is never run at all. Under a crawl that is
    /// the difference between parsing a document once per property and once per
    /// rule.
    ///
    /// Equal priorities are tried in declaration order, so a rule set that sets
    /// no priorities behaves exactly as a plain ordered list.
    ///
    /// Meaningless on a rule with children, which assigns nothing and so orders
    /// nothing; `validate` rejects one there rather than ignoring it, because a
    /// priority on the parent looks like it should apply to the children and
    /// silently does not.
    ///
    /// Distinct from a `weight` on a domain or a URI, which is a score rather
    /// than an ordering. This is deliberately not called weight: a weight
    /// invites comparison, and nothing here is compared — the rules are simply
    /// tried in turn.
    #[serde(default, alias = "weight")]
    pub priority: i32,
    /// What the values this rule extracts NAME, if the site's author knows.
    ///
    /// A declaration on the rule, not a fact in the code: `.byline` on this
    /// site yields people, linked by `authored_by`. The classifier that maps
    /// values to objects (see `rssa_core::classify`) treats it as a strong
    /// prior — a candidate of the declared kind scores higher, and a value
    /// that matches nothing may be created as that kind once the classifier
    /// has learned to trust the declaration — and a reviewer can still say it
    /// is wrong. Checked when rules are written: the relation must exist on
    /// the URI's type and point at `kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<RuleTarget>,
    /// A regex the extracted value must match to count as meaningful.
    ///
    /// This is what makes a priority chain more than a list of guesses. A
    /// selector can be right about *where* a value is and wrong about *what* it
    /// found — `.byline` on a page that has no byline may return a share
    /// prompt, a date, or the site's name, and without a check that becomes the
    /// article's author.
    ///
    /// A value that fails validation is treated exactly as no match at all, so
    /// the next rule by priority is tried. That is the whole mechanism:
    ///
    /// ```text
    /// priority 10  .article-byline .name   validation "^[A-Z][a-z]"
    /// priority  0  meta[name=author]@content
    /// ```
    ///
    /// The precise selector is tried first and, when it returns something that
    /// is not a name, the page falls back to the metadata rather than storing
    /// nonsense confidently.
    ///
    /// Compiled through the same path a `regex` rule's pattern is, so "will it
    /// compile?" and "will it fire?" stay one question asked by one piece of
    /// code — the distinction that a `regex` rule already had to learn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<String>,
    /// Which normalizer to run on what this rule matched.
    ///
    /// Absent — the usual case — means the one for the target property's KIND,
    /// which is right almost always: a `datetime` property wants the datetime
    /// normalizer whichever selector found the value.
    ///
    /// Naming one is for when the selector knows something the property cannot.
    /// A `string` property fed from a `<div>` whose text carries entities wants
    /// `text` handling; a value that is a URL but lands in a property declared
    /// `string` wants resolving against the page. The rule is what read the
    /// page, so the rule is what knows.
    ///
    /// Checked when the rule is SAVED, against `normalizers::NAMES`. An
    /// unrecognised name is refused there rather than ignored at extraction
    /// time, which would leave a rule that looks configured and is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalizer: Option<String>,
    /// Rules applied to what this one matched, rather than to the whole
    /// document.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<ExtractRule>,
}

/// The priority a rule has when its author does not say: zero.
///
/// Zero is the floor as well as the default, so ordering is always a matter of
/// promoting a rule above the unranked crowd rather than demoting others below
/// it. Every rule starting equal is what makes an unprioritised rule set behave
/// as a plain ordered list.
///
/// Public because the validator has to recognise "the author did not set a
/// priority", and a second literal over there would be a copy of this decision
/// rather than a reference to it.
pub const DEFAULT_PRIORITY: i32 = 0;

/// How a rule's `value` is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    /// A CSS selector, as the `html` downloader uses.
    Css,
    /// An XPath expression, evaluated against the HTML parsed as a document.
    #[serde(rename = "xpath")]
    XPath,
    /// A regular expression. The first capturing group is the value, or the
    /// whole match when the pattern has no groups.
    Regex,
    /// A CSS selector and an **attribute**, written `selector@attribute`.
    ///
    /// The kind that makes the microdata defaults possible at all. A `css` rule
    /// returns an element's inner HTML, and the tags news sites publish their
    /// metadata in have none — `<meta property="og:title" content="...">`,
    /// `<link rel="canonical" href="...">`, `<time datetime="...">`. Every one
    /// carries the value in an attribute, so before this existed a ruleset
    /// covering Open Graph could not be written down.
    Attr,
    /// A dotted path into the page's JSON-LD, optionally scoped to a `@type`
    /// with `Type/path` — `headline`, `author.name`, `NewsArticle/datePublished`.
    ///
    /// schema.org is the other half of what news sites publish, and it is
    /// richer than Open Graph: a byline, a section, a modification time. It is
    /// JSON inside a `<script>`, so no selector language reaches it.
    #[serde(rename = "jsonld")]
    JsonLd,
}

impl RuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleKind::Css => "css",
            RuleKind::XPath => "xpath",
            RuleKind::Regex => "regex",
            RuleKind::Attr => "attr",
            RuleKind::JsonLd => "jsonld",
        }
    }

    /// The inverse of [`RuleKind::as_str`].
    ///
    /// Exists because a rule is a ROW now, and a row's `kind` comes back as a
    /// string. `None` rather than a default, so a hand-edited row naming
    /// nothing is refused by whoever asked rather than quietly becoming a `css`
    /// selector for a regex somebody wrote.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "css" => RuleKind::Css,
            "xpath" => RuleKind::XPath,
            "regex" => RuleKind::Regex,
            "attr" => RuleKind::Attr,
            "jsonld" => RuleKind::JsonLd,
            _ => return None,
        })
    }

    /// Whether a match keeps its markup, and can therefore have child rules
    /// asked of it.
    ///
    /// **A property of the kind, not a special case in the validator.** It began
    /// as one `if kind == XPath` there, and the moment a second and third
    /// text-yielding kind arrived that shape needed three copies of the same
    /// check — with the failure for a forgotten one being silent: children
    /// handed prose, matching nothing, on a rule that stores fine and is printed
    /// by `rssa feed rules` as though it were in force.
    ///
    /// A `css` match is inner HTML and a `regex` match is a slice of the raw
    /// document, so both can narrow. XPath yields a node's string value, an
    /// attribute is a string, and a JSON-LD path is a JSON value — none of them
    /// leaves an element behind.
    pub fn yields_markup(self) -> bool {
        match self {
            RuleKind::Css | RuleKind::Regex => true,
            RuleKind::XPath | RuleKind::Attr | RuleKind::JsonLd => false,
        }
    }
}

/// A URL rssa can actually fetch.
///
/// http or https, with a host. Everything else — `ftp:`, `mailto:`, `data:`,
/// a relative path that parsed by accident — is not something the scheduler can
/// poll, and a source created from one fails on every run for ever, driving
/// itself up the backoff curve for a fault it can never recover from.
///
/// **[`FetchableUrl::of`] is the only way to make one, and
/// `Uris::create` takes nothing else.** That is the point: the check was
/// re-implemented at each entry point instead, and the copies drifted —
/// `POST /api/v1/feeds` had one, the domain-scan handler had another that also
/// accepted a bare host, the `normalize` stage a third, and the path that
/// creates URIs from *remote markup* had none at all. A publisher's page
/// advertising `<link rel="alternate" href="ftp://...">` created a feed rssa
/// could never fetch. This is the same move that retired the domain-key
/// disagreement: one producer, and the compiler enumerates the callers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FetchableUrl(Url);

impl FetchableUrl {
    /// Accept a URL rssa can poll, or say why not.
    pub fn of(url: &Url) -> crate::Result<FetchableUrl> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(crate::Error::Invalid(format!(
                "rssa can only fetch http(s) URLs, not `{}`",
                url.scheme()
            )));
        }
        if url.host_str().is_none() {
            return Err(crate::Error::Invalid(format!("`{url}` has no host")));
        }
        Ok(FetchableUrl(url.clone()))
    }

    /// Parse and accept in one step.
    pub fn parse(input: &str) -> crate::Result<FetchableUrl> {
        let url = Url::parse(input.trim())
            .map_err(|e| crate::Error::Invalid(format!("`{input}` is not a URL: {e}")))?;
        Self::of(&url)
    }

    pub fn as_url(&self) -> &Url {
        &self.0
    }

    pub fn into_url(self) -> Url {
        self.0
    }
}

impl std::fmt::Display for FetchableUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

/// A tag applied to items by hand.
///
/// Nothing derives a topic. It is a label a person puts on an item and takes
/// off again — `rssa item tag <id> <topic>`. There was a rule engine here once,
/// matching substrings and regexes against an item's fields to tag it
/// automatically; it is gone, and a topic is now exactly what its name says.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topic {
    pub id: TopicId,
    pub name: String,
    /// The name, lowercased and hyphenated. Stable across a rename of the
    /// display name only in the sense that the id is — the slug follows the
    /// name, and both address the topic.
    pub slug: String,
    /// What the topic is for, in the tagger's own words.
    ///
    /// Optional, because a tag called `rust` explains itself and one called
    /// `wip` does not.
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
    /// How many objects carry this tag.
    ///
    /// Derived from the `tagged` edges on every read rather than kept as a
    /// counter, because a counter would have to be maintained by every writer
    /// and would be wrong the first time one of them was forgotten. It is also
    /// the only thing that would notice an edge left behind by a delete.
    #[serde(default)]
    pub usage: u64,
}

/// What a downloader produces, before the pipeline has touched it.
///
/// Everything is optional because feeds lie, are truncated, or omit fields; it
/// is the `normalize` stage's job to turn this into a well-formed [`Object`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawItem {
    pub url: Option<String>,
    /// The feed's own identifier, when it supplies one.
    pub guid: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub author: Option<String>,
    pub published: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
    pub categories: Vec<String>,
    pub media: Vec<Media>,
    /// Anything the downloader wants to keep that has no typed home.
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// An enclosure, image or other attachment on an item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Media {
    pub url: String,
    pub mime: Option<String>,
    pub length: Option<u64>,
    pub kind: MediaKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Other,
}

/// Where a feed says its hub is, and what it publishes under.
///
/// Two URLs that must travel together. `hub` alone is unsubscribable and
/// `topic` alone is meaningless, and the pair is what a downloader found in one
/// document — so they are one value rather than two `Option`s that a caller
/// could get out of step.
///
/// **The topic is the feed's own `rel="self"`, never the URL rssa fetched.** A
/// hub matches on the topic it publishes; subscribing with our address is
/// accepted, verified, and then delivers nothing, for ever.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushEndpoints {
    pub hub: String,
    pub topic: String,
}

/// A WebSub subscription: a hub that pushes to us instead of us polling it.
///
/// # Why this exists
///
/// Polling sets a floor under latency that tuning cannot remove — an `@hourly`
/// feed is thirty minutes stale on average. A feed advertising
/// `<link rel="hub">` can be subscribed to instead, and the hub posts within
/// seconds of publication. Latency falls to about two seconds and request
/// volume falls with it, because a subscribed feed is no longer polled.
///
/// # A delivery is a trigger, not content
///
/// When a hub posts, rssa **fetches the feed itself** rather than believing the
/// body it was handed. That is deliberate:
///
/// - There is no path for foreign content to enter the pipeline, so a forged
///   delivery can at worst make rssa re-read a feed it already tracks.
/// - The fetch is conditional, so an unchanged feed costs a 304.
/// - It needs no new plumbing: the merge lane keeps one entry point.
///
/// The cost is one request per *publication* rather than per *poll*, which is
/// far cheaper than what it replaces. Using the delivered body directly is a
/// later optimisation, and it would have to carry its own verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub id: SubscriptionId,
    pub uri: UriId,
    /// The hub we subscribed at.
    pub hub: String,
    /// The feed's canonical `rel="self"`, which is what the hub publishes
    /// under — not necessarily the URL rssa fetches it from.
    pub topic: String,
    pub state: SubscriptionState,
    /// When the hub's lease lapses. A lapsed subscription does not fail loudly;
    /// it goes quiet, so this is renewed ahead of time rather than on error.
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// When the subscribe request was last sent.
    ///
    /// A hub that never verifies leaves a row in `pending` for ever; without
    /// this there is no telling "asked ten seconds ago" from "asked last March",
    /// so the sweep would either give up immediately or never.
    pub requested_at: Option<DateTime<Utc>>,
    pub last_delivery_at: Option<DateTime<Utc>>,
    pub deliveries: u64,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Where a subscription is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionState {
    /// A hub is known and nothing has been sent to it yet.
    ///
    /// Written by the fetch path, which has the document in hand, and picked up
    /// by the websub task, which is allowed to make requests to third parties.
    /// Distinct from [`Self::Pending`] because the two point at different
    /// culprits: `pending` is a hub that has not answered, `discovered` is rssa
    /// that has not asked.
    Discovered,
    /// Subscribe sent; the hub has not verified yet.
    Pending,
    /// Verified. Deliveries expected.
    Active,
    /// The hub refused, or verification never arrived.
    Failed,
    /// Unsubscribed, or the feed stopped advertising a hub.
    Disabled,
}

impl SubscriptionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Failed => "failed",
            Self::Disabled => "disabled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "discovered" => Self::Discovered,
            "pending" => Self::Pending,
            "active" => Self::Active,
            "failed" => Self::Failed,
            "disabled" => Self::Disabled,
            _ => return None,
        })
    }

    /// Whether the scheduler should skip polling this URI.
    ///
    /// Only `Active`. A pending subscription may never be verified, and a
    /// failed one certainly will not deliver — treating either as push would
    /// mean a feed that silently stops updating, which is worse than polling it
    /// unnecessarily.
    pub fn replaces_polling(self) -> bool {
        matches!(self, Self::Active)
    }
}

/// An extracted thing: an article, a person, a place.
///
/// # Why this replaced `Item`
///
/// `Item` was a fixed struct of six fields, which is the right shape for an RSS
/// reader and the wrong one for a service that extracts whatever a type
/// declares. An `Object` carries its type's properties instead, so adding a
/// property is a write to the catalog rather than a change to this file, a
/// migration, and an edit to every consumer.
///
/// # Properties are one map here and two columns in the database
///
/// The store splits them by the type's column bindings — bound ones land in the
/// indexed spine, the rest in a flexible bag — and reassembles them on the way
/// out. That split is a storage decision, and nothing above the store should
/// know about it: a reader asks for `title` and gets it whether or not it
/// happens to be indexed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Object {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    /// The entity type's name. `kind`, not `type`, matching the column — see
    /// the object migration for why that name was chosen.
    pub kind: String,
    /// Natural identity, unique across the table. For an article this is the
    /// item's key — `rssa_plugins::item::key`, computed from the normalized
    /// item before the pipeline — and for a promoted object the identity its
    /// type composes.
    pub key: String,
    /// Every declared property, bound and unbound alike.
    #[serde(default)]
    pub properties: BTreeMap<String, PropertyValue>,
    /// Which rule produced each property, as `kind:selector` — the rule's
    /// kind and its value, e.g. `attr:link[rel="canonical"]@href`.
    ///
    /// Written at extraction time because it cannot be recovered afterwards:
    /// "the author is wrong" is only actionable if it resolves to a selector.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub property_source: BTreeMap<String, String>,
    pub fetched_at: DateTime<Utc>,
    /// What the object is called: the value of its type's identity, the
    /// first property. Derived by the store on every read from the indexed
    /// `name` column, and empty on an object that has not been stored yet.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Topics this object carries.
    ///
    /// An **edge**, not a column: `object -tagged-> topic`. It reads back as a
    /// list here because that is what every front end wants, but it is written
    /// with `RELATE` and a tag is therefore a row of its own — which is what
    /// lets a tag record who applied it and whether a rule did.
    #[serde(default)]
    pub topics: Vec<TopicId>,
    /// The URIs whose crawls found this object.
    ///
    /// An **edge**, `uri -found-> object`, read back as a list the same way
    /// `topics` is. Not a column, and not one URI: an object is not specific
    /// to a website. The same story is carried by a publisher's main feed and
    /// its section feed, the same person is named in bylines on three sites,
    /// and a single `uri` on the object could hold one of those and lose the
    /// rest. Empty for an object that was never crawled — one an agent
    /// asserted, or one imported from an installation whose sites this one
    /// does not track.
    #[serde(default)]
    pub sources: Vec<UriId>,
    /// Which downloaders contributed, after the merge.
    #[serde(default)]
    pub provenance: Vec<String>,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub starred: bool,
    /// Untyped plugin scratch. Distinct from `properties`, which is the
    /// declared and validated surface.
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Object {
    /// An object of `kind` with nothing in it.
    ///
    /// For the callers that build an object to see what rules put in it, rather
    /// than to store it: the curated-site tests, and `POST /rulesets/preview`.
    /// They must not have to write out every field — the two tests that
    /// predate this each did, and the interesting one was `properties`.
    ///
    /// Not a path to a stored object. A real object comes from the assembly
    /// with a key, and `Objects::insert` takes a `TypedObject` that only
    /// `Catalog::object` can make.
    pub fn empty(kind: &str) -> Self {
        Object {
            id: None,
            kind: kind.to_string(),
            key: String::new(),
            properties: std::collections::BTreeMap::new(),
            property_source: Default::default(),
            fetched_at: chrono::Utc::now(),
            name: String::new(),
            topics: Vec::new(),
            sources: Vec::new(),
            provenance: Vec::new(),
            read: false,
            starred: false,
            extra: Default::default(),
        }
    }

    /// A property as a string, for the many callers that only want text.
    pub fn text(&self, name: &str) -> Option<&str> {
        match self.properties.get(name) {
            Some(PropertyValue::Text(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Set a text property.
    pub fn set_text(&mut self, name: &str, value: impl Into<String>) {
        self.properties
            .insert(name.to_string(), PropertyValue::Text(value.into()));
    }

    /// The title, which every kind of object has somewhere.
    ///
    /// Named rather than looked up ad hoc because every front end needs it and
    /// a string literal repeated in six places is a typo waiting to be silent.
    pub fn title(&self) -> &str {
        if !self.name.is_empty() {
            return &self.name;
        }
        self.text("title")
            .or_else(|| self.text("full_name"))
            .or_else(|| self.text("name"))
            .unwrap_or("")
    }

    /// Where this object came from — an article's link, a person's homepage.
    pub fn url(&self) -> &str {
        self.text("url")
            .or_else(|| self.text("homepage"))
            .unwrap_or("")
    }

    pub fn summary(&self) -> Option<&str> {
        self.text("summary")
    }

    pub fn content(&self) -> Option<&str> {
        self.text("content")
    }

    pub fn author(&self) -> Option<&str> {
        self.text("author")
    }

    pub fn lang(&self) -> Option<&str> {
        self.text("lang")
    }

    /// When the object says it was published.
    ///
    /// Parsed on read rather than stored as a `DateTime`, because a property is
    /// a `PropertyValue` and the catalog's `datetime` kind is carried as its
    /// RFC 3339 text. A property that does not parse reads as absent, which is
    /// the same answer a front end gives an article with no date at all.
    pub fn published_at(&self) -> Option<DateTime<Utc>> {
        let raw = self.text("published_at")?;
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    }

    /// The categories a feed declared, in order.
    pub fn categories(&self) -> Vec<&str> {
        match self.properties.get("categories") {
            Some(PropertyValue::List(items)) => items
                .iter()
                .filter_map(|i| match i {
                    PropertyValue::Text(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect(),
            Some(PropertyValue::Text(s)) => vec![s.as_str()],
            _ => Vec::new(),
        }
    }
}

/// One execution of one URI, for history and for the TUI's activity view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub uri: UriId,
    pub trigger: Trigger,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    pub objects_found: u64,
    pub objects_new: u64,
    pub error: Option<String>,
}

/// Why a run happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    /// A cron schedule fired.
    Schedule,
    /// A user asked for it (`rssa feed fetch`, or `F7` in the TUI).
    Manual,
    /// Discovery under a domain scan.
    Scan,
    /// The engine started and caught up a source whose schedule elapsed while down.
    Startup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Running,
    Ok,
    /// Nothing changed — the server answered 304.
    Unchanged,
    Failed,
    /// Dropped because the fetch queue was full.
    Skipped,
}

/// What an extraction rule says its values name. See [`ExtractRule::target`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RuleTarget {
    /// The entity type the values are of.
    pub kind: String,
    /// The relationship, on the URI's type, that links an object to them.
    pub relation: String,
}

// ------------------------------------------------------------------ mappings

/// One value an item carried, and what the classifier made of it.
///
/// This is the review queue and the training set in one table: a row is
/// written when a value is first seen on a URI, decided by the classifier or
/// left as a proposal, and a reviewer — a person, or an agent over MCP —
/// marks it `valid` or not, naming the target it should have had. Reviewed
/// rows are what the classifier is trained on. See `rssa_core::classify`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mapping {
    pub id: MappingId,
    /// The property of the source object the value came from.
    pub property: String,
    /// The value as extracted.
    pub input: String,
    /// The kind of the objects the value was seen on.
    pub source_kind: String,
    /// The objects the value was seen on, most recent last.
    #[serde(default)]
    pub sources: Vec<ObjectId>,
    /// How many times the value was seen on this URI.
    pub count: u64,
    /// Where it was seen. Cleared, not deleted, when the site or URI goes:
    /// the review is still a lesson.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<DomainId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<UriId>,
    /// The topics the value was seen with, counted.
    #[serde(default)]
    pub topics: Vec<TopicFreq>,
    /// What the classifier did.
    pub decision: MappingDecision,
    /// The nearest stored objects when the row was written, best first, for
    /// a reviewer to pick from.
    #[serde(default)]
    pub candidates: Vec<Candidate>,
    /// The object the value maps to: chosen by the classifier, or by the
    /// reviewer. Absent on a proposal and on a value that names nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ObjectId>,
    /// The target's kind. On a proposal, the kind the classifier predicts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The relationship from the source object to the target. On a proposal,
    /// the one the classifier predicts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    /// The classifier's probability for its decision, 0 to 1.
    pub score: f32,
    /// The reviewer's verdict. `None` is unreviewed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A topic and how often a value was seen with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicFreq {
    pub name: String,
    pub freq: u32,
}

/// A stored object the classifier considered, with its similarity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub object: ObjectId,
    pub kind: String,
    /// Cosine similarity, 0 to 1.
    pub score: f32,
}

/// What the classifier did with a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MappingDecision {
    /// Left for a reviewer. Nothing was written to the objects.
    Proposed,
    /// Linked to an existing object.
    Mapped,
    /// A new object was made for it and linked.
    Created,
    /// The value names nothing — a reviewer said so.
    None,
}

impl MappingDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Mapped => "mapped",
            Self::Created => "created",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "proposed" => Self::Proposed,
            "mapped" => Self::Mapped,
            "created" => Self::Created,
            "none" => Self::None,
            _ => return None,
        })
    }
}

/// A reviewer's verdict on a [`Mapping`].
///
/// `valid: true` needs to say what the value means: an existing `target`, or
/// a `kind` and `relation` to create one of. Naming a target whose kind the
/// catalog allows no relationship to is refused, not stored — a row that
/// cannot be applied would only teach the classifier to propose it again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub valid: bool,
    /// The object the value names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ObjectId>,
    /// The kind to create, when no object exists yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The relationship from the source object. Optional when the catalog
    /// has exactly one from the source's kind to the target's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
}

/// Which mappings to list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingFilter {
    /// `unreviewed`, `valid` or `invalid`. Absent lists all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<MappingDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property: Option<String>,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

/// The classifier's state: its models and the size of its queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassifierStatus {
    /// The vector space objects and mappings are currently embedded in.
    pub space: String,
    pub models: Vec<crate::classify::Model>,
    pub unreviewed: u64,
    pub valid: u64,
    pub invalid: u64,
    /// Objects with no vector in the current space, which a reindex would
    /// embed.
    pub unembedded: u64,
}

/// What one training run did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrainReport {
    /// One entry per decision the classifier makes.
    pub outcomes: Vec<TrainOutcome>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrainOutcome {
    pub decision: crate::classify::Decision,
    /// Reviewed rows that could be used.
    pub samples: usize,
    /// Held-out accuracy of the new fit, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<f32>,
    /// Whether the new fit replaced the live model.
    pub promoted: bool,
    /// Why not, in words, when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// -------------------------------------------------------------------- events

/// One story as a crawl collected it: the URL, the headline, the summary
/// and the dates, before anything was made of it.
///
/// An event is what a feed *said*, kept as said. The object it became is
/// found by `key`, which is the same item key `object.key` carries, so an
/// event is never orphaned by an object's deletion and never has to be
/// re-pointed. One event per story; a second collection of the same story
/// updates `collected` and whatever the feed changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// The item key — the same key the object stored from it carries.
    pub key: String,
    /// The URI whose crawl collected it, most recently.
    pub uri: UriId,
    pub url: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// When the publisher says it was published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<DateTime<Utc>>,
    /// When a crawl last collected it.
    pub collected: DateTime<Utc>,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
}

/// An event as the assembly hands it to the store.
#[derive(Debug, Clone, PartialEq)]
pub struct NewEvent {
    pub key: String,
    pub url: String,
    pub title: String,
    pub summary: Option<String>,
    pub published: Option<DateTime<Utc>>,
}
