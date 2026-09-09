//! The news sites rssa ships knowing about.
//!
//! Two things live here, at two very different scales, and keeping them apart
//! is the point of the crate.
//!
//! # The bulk list
//!
//! [`news_sites()`] is a portable export of every site rssa ships with —
//! 16,486 of them, 1,661 with a verified feed. It is applied to an empty
//! database on first run and it is **addresses, not content**: it says a
//! publisher exists and where its feed is, and holds not one byte of what that
//! feed serves.
//!
//! Nothing in it has extraction rules. Those sites are read by the shipped
//! microdata defaults, which cover most of the web because publishers converged
//! on Open Graph and schema.org years ago.
//!
//! # Shared rulesets
//!
//! `rulesets/<name>.toml` holds rules that belong to no single site, and
//! [`ruleset()`] fetches one by name. Two kinds live there:
//!
//! - **`microdata`** — the floor under everything. Open Graph, `twitter:` and
//!   schema.org JSON-LD: the metadata almost every news site publishes. It is
//!   applied to every page, and it is why the sixteen thousand sites with no
//!   curation still yield articles.
//! - **A platform ruleset** — one CMS, many publishers. Named by the sites that
//!   want it, in their `rulesets = [...]`.
//!
//! The distinction that keeps this from sprawling: **a ruleset is shared when
//! the sites share a source of markup**, not when their rules happen to look
//! alike. Two sites that both put the byline in `.author` are a coincidence;
//! two sites running the same CMS will keep agreeing after the next redesign.
//!
//! A site's own rules are tried before any ruleset it names, so a site can
//! correct a shared rule without editing the shared file — which matters,
//! because editing it changes every site that named it.
//!
//! # The curated sites
//!
//! [`sites()`] is the other half: a directory per site, holding everything
//! about that one site in one place.
//!
//! ```text
//! sites/bbc.co.uk/
//!   site.toml          identity, feeds, rules, and what each fixture yields
//!   fixtures/
//!     article.html     a real page, recorded, with the URL and date
//! ```
//!
//! **The layout exists so the scope of work for one site is one directory.**
//! Analysing a site means fetching it, seeing which properties the defaults
//! already get, writing rules for the ones they miss, recording the page that
//! proves it, and writing down what should come out — and every one of those
//! touches that directory and nothing else. Rules in a database, fixtures in a
//! shared folder and expectations in a test file is the same work spread over
//! three places, none of which can be read beside the others.
//!
//! There will never be 16,486 of these. A curated site is one where the
//! defaults do badly, or one that matters enough to be worth pinning; the long
//! tail rides the defaults and is only ever an address.
//!
//! # Recorded pages are behind a feature
//!
//! The fixtures are megabytes of other people's HTML and the shipped binary has
//! no use for them. `--features fixtures` is what tests turn on; the rules and
//! identities compile either way, because those are seed data.

use serde::{Deserialize, Serialize};

/// Every site rssa ships knowing about, as a portable export.
///
/// JSON Lines, in dependency order, exactly what `rssa export` writes and
/// `rssa import` reads — so first-run seeding goes through the one import path
/// there is, rather than a second loader that would drift from it.
pub fn news_sites() -> &'static str {
    include_str!("../data/news-sites.jsonl")
}

/// A deterministic subset of [`news_sites()`], for tests.
///
/// **Selected for spread, not by position.** The list is sorted by host, so
/// taking a prefix gives `0223.com.ar`, `0censor.com`, `100r.org` — alphabetical
/// noise with no variety, and a test wanting several languages would be
/// asserting on an accident. This walks the whole list and keeps sites until it
/// has `want` of them, preferring ones whose language it has not seen.
///
/// Derived rather than checked in, because a second file is a second thing to
/// keep in step with the first — and the one that rots is always the sample.
pub fn sample(want: usize) -> Vec<String> {
    let mut seen_langs = std::collections::HashSet::new();
    let mut hosts: Vec<String> = Vec::new();
    let mut fallback: Vec<String> = Vec::new();

    for line in news_sites().lines() {
        if hosts.len() >= want {
            break;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("kind").and_then(|k| k.as_str()) != Some("domain") {
            continue;
        }
        let Some(host) = value.get("host").and_then(|h| h.as_str()) else {
            continue;
        };
        match value.get("lang").and_then(|l| l.as_str()) {
            // A language nobody has yet: take it.
            Some(lang) if seen_langs.insert(lang.to_string()) => hosts.push(host.to_string()),
            // Otherwise remember it, in case the list runs out of variety
            // before it runs out of sites.
            _ => fallback.push(host.to_string()),
        }
    }

    let mut fallback = fallback.into_iter();
    while hosts.len() < want {
        match fallback.next() {
            Some(host) => hosts.push(host),
            None => break,
        }
    }
    hosts.sort();
    hosts
}

/// The shared rulesets, embedded.
///
/// A table rather than a directory walk, because these are `include_str!`d into
/// the binary and `include_str!` takes a literal. That means a new file must be
/// added here by hand, which is exactly the kind of thing people forget — so
/// `shipped_rulesets_are_usable.rs` walks the directory and fails the build when
/// the two disagree, rather than leaving a ruleset that silently does not exist.
const RULESETS: &[(&str, &str)] = &[
    ("microdata", include_str!("../rulesets/microdata.toml")),
    ("open-graph", include_str!("../rulesets/open-graph.toml")),
    (
        "twitter-cards",
        include_str!("../rulesets/twitter-cards.toml"),
    ),
    ("schema-org", include_str!("../rulesets/schema-org.toml")),
    ("html", include_str!("../rulesets/html.toml")),
];

/// Rules that belong to no single site.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleSet {
    /// The name sites refer to it by, and the file's own stem.
    pub name: String,
    /// What it is for, in one line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The object type these rules build.
    ///
    /// Rules define extraction FOR a type: `field = "title"` means nothing
    /// until you know that `title` is a property of `article`. A ruleset for
    /// `/profiles/authors/…` fills `full_name` and `bio` on a `person`, and the
    /// same names would be refused on an article.
    ///
    /// Defaults to `article` because every shipped ruleset builds one, and a
    /// default that matches all present data is the honest one — but it is
    /// declared rather than assumed, so the first `person` ruleset does not
    /// need anything else to change.
    #[serde(default = "article")]
    pub object_type: String,
    /// Other rulesets this one is made of.
    ///
    /// A ruleset that follows a published specification should contain that
    /// specification and nothing else — `open-graph` is Open Graph, so "what
    /// does rssa read from Open Graph?" is answered by opening one file and
    /// reading it against ogp.me. Composition is how the specs are then used
    /// together, and it is by REFERENCE: copying `og:title` into a second file
    /// is how the two copies come to disagree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub includes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<rssa_core::model::ExtractRule>,
}

impl RuleSet {
    /// Every rule: this set's own, then each set it includes, in order.
    ///
    /// Which rule wins is decided by `priority`, compared across the whole
    /// list — so the order here only settles ties. It is fixed rather than
    /// incidental all the same, so two rules at equal priority resolve the same
    /// way on every run.
    pub fn resolved(&self) -> Result<Vec<rssa_core::model::ExtractRule>, String> {
        self.resolve_into(&mut Vec::new(), &mut Vec::new())
    }

    /// # A cycle and a diamond are not the same thing
    ///
    /// Two collections, because the two questions are different and one
    /// collection answered both — wrongly.
    ///
    /// `path` is the chain currently being walked. A name appearing on it again
    /// is a genuine cycle: `a` includes `b` includes `a` recurses until the
    /// stack goes, and reporting it names the two files instead. It is POPPED
    /// on the way out, because leaving a sibling on the path is what turns the
    /// next question into the wrong answer.
    ///
    /// `done` is every set already contributed. A name here is a DIAMOND —
    /// `microdata` includes `amp` and `html`, `amp` also includes `html` — which
    /// is legal, ordinary, and the natural shape once more than one set
    /// composes. It is skipped rather than reported, because emitting `html`'s
    /// rules twice is noise the priority comparison then has to resolve for no
    /// reason.
    ///
    /// One `seen` list served as both, so a diamond was reported as
    /// "`html` includes itself". `microdata()` `.expect()`s on that, so adding
    /// a second composing ruleset would have panicked every call to
    /// `apply_rules` — at startup, on a shape nobody would think to test. The
    /// shipped tree has no diamond yet, which is exactly why this was invisible.
    fn resolve_into(
        &self,
        path: &mut Vec<String>,
        done: &mut Vec<String>,
    ) -> Result<Vec<rssa_core::model::ExtractRule>, String> {
        if path.contains(&self.name) {
            // Reported, rather than recursed into. A naive walk of `a` includes
            // `b` includes `a` overflows the stack at startup, which says
            // nothing about which two files are the problem.
            path.push(self.name.clone());
            return Err(format!(
                "`{}` includes itself: {}",
                self.name,
                path.join(" -> ")
            ));
        }
        path.push(self.name.clone());
        done.push(self.name.clone());

        let mut out = self.rules.clone();
        for name in &self.includes {
            // Skip what is already contributed — UNLESS it is on the current
            // path, which makes it a cycle rather than a diamond. Without the
            // second half the dedupe short-circuits before the check at the top
            // of this function can ever run, so `a` includes `b` includes `a`
            // resolves quietly instead of naming the two files, and the cycle
            // check becomes dead code that looks alive.
            if done.contains(name) && !path.contains(name) {
                continue;
            }
            let set = ruleset(name).ok_or_else(|| {
                format!(
                    "`{}` includes the ruleset `{name}`, which does not exist. Available: {}",
                    self.name,
                    ruleset_names().join(", ")
                )
            })?;
            out.extend(set.resolve_into(path, done)?);
        }
        path.pop();
        Ok(out)
    }
}

fn article() -> String {
    "article".to_string()
}

/// A shared ruleset by name, or `None` if there is no such thing.
///
/// `None` rather than a panic, because the caller with the better error message
/// is the one that knows *who asked* — a site naming a ruleset that does not
/// exist should be reported as that site's problem, naming the site.
pub fn ruleset(name: &str) -> Option<RuleSet> {
    let (_, text) = RULESETS.iter().find(|(n, _)| *n == name)?;
    Some(toml::from_str(text).unwrap_or_else(|e| panic!("rulesets/{name}.toml: {e}")))
}

/// Every shared ruleset's name, in a stable order.
pub fn ruleset_names() -> Vec<&'static str> {
    RULESETS.iter().map(|(n, _)| *n).collect()
}

/// The rules every page gets, whether or not anyone has curated its site.
///
/// Applied LAST and fill-only: it never replaces a value a feed or a site rule
/// already supplied. See `rulesets/microdata.toml` for why the priorities are
/// shaped the way they are.
pub fn microdata() -> Vec<rssa_core::model::ExtractRule> {
    ruleset("microdata")
        .expect("the microdata ruleset ships in the binary")
        .resolved()
        .expect("the shipped rulesets compose — `shipped_rulesets_are_usable` proves it")
}

/// One curated site: everything known about it, in one place.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Site {
    /// The bare host, and the directory's own name. Checked against the
    /// directory so a copied-and-edited site cannot end up filed under the
    /// host it was copied from.
    pub host: String,
    /// The publication's name, as it calls itself.
    pub name: String,
    /// BCP-47. Absent is unknown, which is not the same as English.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// ISO 3166-1 alpha-3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// Why this site is curated at all — which property the defaults miss, or
    /// what makes it worth pinning. One sentence, for whoever reads the diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feeds: Vec<Feed>,
    /// Pages crawled for articles, for a site that publishes no feed or one
    /// that truncates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<Page>,
    /// Rules for this site, which outrank the shipped defaults.
    ///
    /// Empty is a legitimate and useful state: a site with fixtures and
    /// expectations but no rules is a **regression corpus for the defaults
    /// themselves**, which is the cheapest kind of curated site to produce and
    /// the one that catches a default going wrong across the whole web.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<rssa_core::model::ExtractRule>,
    /// Shared rulesets this site opts into, by name.
    ///
    /// For a site whose markup comes from somewhere shared — a CMS, a group's
    /// house template — so the rules live once and every site running it gets
    /// the next fix. `microdata` is not listed here and must not be: every site
    /// already gets it, and listing it would also change its meaning, since a
    /// ruleset a site names is a rule the site is asserting, and `microdata` is
    /// a fallback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rulesets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixtures: Vec<Fixture>,
}

impl Site {
    /// Every rule this site asserts, in the order they should be tried.
    ///
    /// The site's own rules come first, so that at equal priority a site's rule
    /// beats one it merely borrowed. That is the point of borrowing: a site can
    /// take a platform ruleset and correct one field of it without editing a
    /// file that every other site on that platform also reads.
    ///
    /// `microdata` is not in here. It is applied separately and afterwards,
    /// because it is fill-only and these overwrite.
    pub fn all_rules(&self) -> Result<Vec<rssa_core::model::ExtractRule>, String> {
        let mut out = self.rules.clone();
        for name in &self.rulesets {
            if name == "microdata" {
                return Err(format!(
                    "{} names `microdata`. Every site gets it already, and it is \
                     a FALLBACK — naming it here would make it overwrite the \
                     site's own values instead of filling in what is missing.",
                    self.host
                ));
            }
            let set = ruleset(name).ok_or_else(|| {
                format!(
                    "{} names the ruleset `{name}`, which does not exist. \
                     Available: {}",
                    self.host,
                    ruleset_names().join(", ")
                )
            })?;
            out.extend(set.resolved()?);
        }
        Ok(out)
    }

    /// This site as portable records: one domain, and a URI per feed and page.
    ///
    /// # The shape this produces
    ///
    /// ```text
    /// DOMAIN            URI                    RULES
    /// example.com  ──>  /feed.xml         ──>  <rule>…
    ///              ──>  /sports/
    ///              ──>  /politics/        ──>  <rule>… <rule>…
    /// ```
    ///
    /// A domain has many URIs; a URI has its own rules. Both halves of that
    /// matter, and the second is the one with nowhere else to go: **there is no
    /// domain-level rules table.** `uri.extract_rules` is where a rule lives,
    /// so a site's own rules are COPIED onto each of its URIs here rather than
    /// stored once and inherited. That is a real duplication and it is the
    /// honest one — the alternative is a resolution step at fetch time that
    /// reads a table which does not exist, and pretending otherwise would put
    /// rules in the file that never run.
    ///
    /// A feed and a page differ only in the downloader that reads them and the
    /// options it needs; they are the same kind of record under the same
    /// domain, which is what "a domain has many URIs" means concretely.
    ///
    /// Everything arrives **disabled**, like the bulk list, for the same
    /// reason: nothing should start fetching before somebody has chosen it.
    pub fn records(&self) -> Result<Vec<rssa_core::portable::Record>, String> {
        use rssa_core::portable::{DomainRecord, Record};

        let rules = self.all_rules()?;
        let mut out = vec![Record::Domain(DomainRecord {
            host: self.host.clone(),
            title: Some(self.name.clone()),
            lang: self.lang.clone(),
            tags: self
                .country
                .as_ref()
                .map(|c| vec![format!("country:{}", c.to_lowercase())])
                .unwrap_or_default(),
            enabled: true,
        })];

        for feed in &self.feeds {
            out.push(Record::Uri(self.uri(
                &feed.url,
                "feed",
                &feed.schedules,
                &feed.rules,
                &rules,
                Default::default(),
            )?));
        }

        for page in &self.pages {
            out.push(Record::Uri(
                self.uri(
                    &page.url,
                    "html",
                    &page.schedules,
                    &page.rules,
                    &rules,
                    page.options()
                        .map_err(|e| format!("{}: {url}: {e}", self.host, url = page.url))?,
                )?,
            ));
        }

        Ok(out)
    }

    fn uri(
        &self,
        url: &str,
        downloader: &str,
        schedules: &[String],
        own: &[rssa_core::model::ExtractRule],
        site: &[rssa_core::model::ExtractRule],
        config: std::collections::BTreeMap<String, toml::Value>,
    ) -> Result<rssa_core::portable::UriRecord, String> {
        let host = host_of(url).ok_or_else(|| format!("{}: `{url}` has no host", self.host))?;

        Ok(rssa_core::portable::UriRecord {
            url: url.to_string(),
            // The URI's OWN host, not the site's. A publication's feed often
            // lives somewhere else — `feeds.<brand>.com`, a CDN split, an
            // aggregator — and filing it under the site's host would put it on
            // a domain it is not on, where per-host politeness would then
            // meter the wrong thing.
            domain: host,
            title: Some(self.name.clone()),
            parent: None,
            downloaders: vec![downloader.to_string()],
            schedules: schedules.to_vec(),
            config,
            // The URI's own rules first: at equal priority a rule written for
            // one section beats the site-wide one it is refining.
            rules: own.iter().chain(site).cloned().collect(),
            enabled: false,
        })
    }
}

impl Page {
    /// The `html` downloader's options for this page, as `uri.config` carries
    /// them: a map of plugin name to that plugin's table.
    ///
    /// The [`Role`] is not written through as a field — the downloader has no
    /// such option — it is written through as the OPTIONS THAT EXPRESS IT, so
    /// a traverse page cannot end up quietly extracting because somebody set an
    /// item selector on it.
    fn options(&self) -> Result<std::collections::BTreeMap<String, toml::Value>, String> {
        let mut table = toml::value::Table::new();
        let mut set = |k: &str, v: Option<toml::Value>| {
            if let Some(v) = v {
                table.insert(k.to_string(), v);
            }
        };

        match self.role {
            Role::Extract => {
                let selector = self.item_selector.as_ref().ok_or(
                    "an `extract` page needs an `item_selector`. The downloader's \
                     default is `article`, which matches nothing on most news \
                     sites — and a page that matches nothing yields an empty \
                     batch, which is not a failure, so it polls for ever and \
                     reports success",
                )?;
                set("item_selector", Some(toml::Value::String(selector.clone())));
                set(
                    "title_selector",
                    self.title_selector.clone().map(toml::Value::String),
                );
                set(
                    "link_selector",
                    self.link_selector.clone().map(toml::Value::String),
                );
                set(
                    "summary_selector",
                    self.summary_selector.clone().map(toml::Value::String),
                );
                set("discover_links", Some(toml::Value::Boolean(false)));
            }
            Role::Traverse => {
                if self.item_selector.is_some() {
                    return Err("a `traverse` page has an `item_selector`. It is \
                                one or the other: traversal follows links and \
                                produces no items, so the selector would never \
                                run and reads as though it does"
                        .into());
                }
                set("discover_links", Some(toml::Value::Boolean(true)));
                set(
                    "link_selector",
                    self.link_selector.clone().map(toml::Value::String),
                );
                // Zero items, explicitly. The downloader's default is 200, and
                // a traverse page left on it would extract link text as
                // articles — titles with no bodies, which look like stories.
                set("max_items", Some(toml::Value::Integer(0)));
                set(
                    "max_discovered",
                    self.max_discovered.map(toml::Value::Integer),
                );
            }
        }

        Ok(std::collections::BTreeMap::from([(
            "html".to_string(),
            toml::Value::Table(table),
        )]))
    }
}

/// The host of a URL, for filing a URI under its domain.
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Every curated site as portable records, ready to import.
///
/// Applied after the bulk list, so a site curated here overwrites what the bulk
/// list said about the same host — which is the point of curating it.
pub fn site_records() -> Result<Vec<rssa_core::portable::Record>, String> {
    let mut out = Vec::new();
    for site in sites() {
        out.extend(site.records()?);
    }
    Ok(out)
}

/// A feed this site publishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feed {
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<String>,
    /// Rules only this feed gets, on top of the site's.
    ///
    /// A site's sections are not all the same shape — an opinion feed carries
    /// a byline the news feed does not — and rules attach to a URI, so this is
    /// where a difference between two of one site's feeds is expressed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<rssa_core::model::ExtractRule>,
}

/// What a page is FOR.
///
/// A URI that is not a feed is one of two things, and the difference is not a
/// detail of configuration — it is what the URI is:
///
/// - **Extract** — the page holds articles. Pull them out.
/// - **Traverse** — the page is a path to other pages. Follow its links and
///   produce no items of its own.
///
/// A section index is often both in principle and only one in practice: BBC's
/// `/news/politics` carries thirty-six article promos with headline and link,
/// which is enough to extract; a paginated archive is a list of hrefs and
/// nothing else, and extracting from it yields thirty-six titles with no
/// bodies. Saying which, per page, is the difference between a crawl that
/// collects articles and one that collects link text.
///
/// The `html` downloader has done both jobs since it was written. What was
/// missing is anywhere to say which one a given page is for, so every page got
/// the default — items on, discovery of links off — whatever it actually was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Pull articles out of this page.
    Extract,
    /// Follow this page's links to find more URIs; produce no items.
    Traverse,
}

impl Default for Role {
    /// Extraction, because a page nobody has classified is far more often an
    /// index worth reading than a path worth walking — and because traversal
    /// is the one that grows the URI table without bound, so it should be
    /// asked for rather than fallen into.
    fn default() -> Self {
        Self::Extract
    }
}

/// A page of this site that is crawled rather than subscribed to.
///
/// The other half of what a domain contains. `example.com` has `/feed.xml`,
/// and it also has `/sports/` and `/politics/` — section pages that publish no
/// feed. Both are URIs under the same domain; what differs is the downloader
/// that reads them and, therefore, the options it needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page {
    pub url: String,
    /// Whether this page holds articles or leads to them. See [`Role`].
    #[serde(default)]
    pub role: Role,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<String>,
    /// Selector matching one article block on the page.
    ///
    /// Required for an `extract` page and refused on a `traverse` one, checked
    /// by [`Site::records`]. The `html` downloader has a default (`article`)
    /// that is right often enough to be dangerous: a page it does not match
    /// yields nothing, on every poll, silently — and a curated page exists
    /// precisely because somebody looked at its markup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_selector: Option<String>,
    /// Cap on how many links one fetch of a `traverse` page may report.
    ///
    /// Traversal is the switch that turns a crawl into a spider: a news index
    /// links to hundreds of pages and each one becomes a scheduled URI, so the
    /// cap is not a tuning knob but the thing that bounds the URI table. The
    /// `html` downloader's own default is 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_discovered: Option<i64>,
    /// Rules only this page gets, on top of the site's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<rssa_core::model::ExtractRule>,
}

/// A page recorded from this site, and what the rules should get out of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fixture {
    /// File name within the site's `fixtures/` directory.
    pub file: String,
    /// Where it came from. Without this a stale fixture cannot be told from a
    /// current one and re-recording it is archaeology.
    pub url: String,
    /// When it was recorded, `YYYY-MM-DD`. A site that has changed its markup
    /// is what makes a rule stale, and this is what dates the evidence.
    pub recorded: String,
    /// What applying this site's rules — then the shipped defaults — should
    /// produce. Only the properties worth asserting; absent means "not
    /// checked", which is different from "must be empty".
    #[serde(default)]
    pub expect: std::collections::BTreeMap<String, String>,
    /// Properties that hold a list, and every value that must be in it.
    ///
    /// Order is not asserted. A list is built by several rules contributing in
    /// priority order, and pinning that order would make the test fail when a
    /// rule is added rather than when extraction breaks.
    #[serde(default)]
    pub expect_list: std::collections::BTreeMap<String, Vec<String>>,
    /// Properties that must merely CONTAIN a string.
    ///
    /// For `content`, which is a page's worth of markup: asserting it exactly
    /// would mean checking in the article twice, and the second copy is the one
    /// that rots. A distinctive sentence proves the selector found the body and
    /// not the sidebar, which is the whole question.
    #[serde(default)]
    pub expect_contains: std::collections::BTreeMap<String, String>,
    /// Properties that must NOT be set, for a fixture that exists to prove a
    /// rule does not fire — a comments feed, a paywall interstitial.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect_absent: Vec<String>,
}

/// Everything under `sites/`, in a stable order.
///
/// Read from disk rather than embedded: the fixtures are behind a feature and
/// the rules are wanted at runtime, so a caller that has the source tree gets
/// both, and a caller that does not is using the bulk list anyway.
pub fn sites() -> Vec<Site> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(sites_dir()) else {
        return out;
    };
    let mut dirs: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    for dir in dirs {
        match load_site(&dir) {
            Ok(site) => out.push(site),
            // A site that will not parse is reported by the test that walks
            // these, naming the directory. Returning a partial list here would
            // make it look as though the site had simply not been added.
            Err(e) => panic!("{}: {e}", dir.display()),
        }
    }
    out
}

/// Where the site directories live.
pub fn sites_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sites")
}

fn load_site(dir: &std::path::Path) -> Result<Site, String> {
    let path = dir.join("site.toml");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("reading site.toml: {e}"))?;
    let site: Site = toml::from_str(&text).map_err(|e| format!("parsing site.toml: {e}"))?;

    let named = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if site.host != named {
        return Err(format!(
            "the directory is `{named}` and `host` says `{}`. One of them is a \
             copied-and-edited site filed under the host it was copied from.",
            site.host
        ));
    }
    Ok(site)
}

/// A recorded page's bytes.
///
/// Behind the `fixtures` feature: these are megabytes of other people's HTML
/// and only tests want them.
#[cfg(feature = "fixtures")]
pub fn fixture(host: &str, file: &str) -> Result<String, String> {
    let path = sites_dir().join(host).join("fixtures").join(file);
    std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
}
