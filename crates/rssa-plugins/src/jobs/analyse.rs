//! Read a cached corpus and propose the URI patterns and rules for it.
//!
//! The other half of `deep-crawl`. That job answers "what does this site have";
//! this one answers "how do we read it" — and it can, because the pages are
//! already on disk and it can try a selector against ten thousand of them in
//! seconds instead of re-fetching a publisher's archive every time a guess is
//! wrong.
//!
//! # What it proposes, and why it PROPOSES
//!
//! Output, not effect. It writes nothing to `uri` or `rule`; it returns
//! candidates for a person or an agent to accept. Two reasons, and the second
//! is the one that matters:
//!
//! - A pattern that is nearly right silently claims links a better pattern
//!   would have taken, because the first matching pattern claims a link and
//!   ordering is load-bearing.
//! - **The rules this produces are a guess with a confidence attached**, and a
//!   guess written straight into the extraction path is indistinguishable
//!   afterwards from a rule somebody reasoned about. Provenance is the whole
//!   value of a curated site; laundering a heuristic through it costs more than
//!   the typing it saves.
//!
//! # How the patterns are found
//!
//! By path shape, not by guessing at navigation. Every cached URL is reduced to
//! a template — numeric and slug-like segments become `.*` — and templates with
//! enough pages behind them are candidate patterns. `/news/articles/c4g7ze`
//! and `/news/articles/c9dw05` collapse to `/news/articles/.*`, which is the
//! pattern somebody would have written, derived from what the site has rather
//! than from what its menu says.
//!
//! # How the rules are found
//!
//! By measuring the shipped rulesets against the corpus. For each candidate
//! pattern, every ruleset is applied to a sample of its pages and the coverage
//! per property is counted. That answers the two questions worth asking before
//! writing anything:
//!
//! - **Which ruleset already works here?** If `microdata` fills every property
//!   on 96% of pages, the site needs no rules at all and the honest proposal is
//!   to reference the ruleset and stop.
//! - **What does it miss?** A property absent across the whole sample is where
//!   a site rule is actually needed — and that is a much smaller and better
//!   posed question than "write rules for this site".

use async_trait::async_trait;
use rssa_core::model::Object;
use rssa_core::plugin::*;
use rssa_core::Result;
use std::collections::BTreeMap;

pub const NAME: &str = "analyse-corpus";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Job,
    version: env!("CARGO_PKG_VERSION"),
    description: "Reads a cached crawl and proposes URI patterns and rules for it",
};

static PARAMS: &[JobParam] = &[
    JobParam {
        name: "dir",
        description: "The directory `deep-crawl` wrote",
        required: true,
        pattern: None,
    },
    JobParam {
        name: "min_pages",
        description: "Pages a path template needs before it is a candidate. Default 5",
        required: false,
        pattern: Some(r"^\d{1,4}$"),
    },
];

/// Pages per pattern to actually parse.
///
/// Parsing is the expensive half and a hundred pages settle a coverage question
/// that ten thousand would settle no better — the answer is a proportion, and
/// its precision stops improving long before the corpus runs out.
const SAMPLE: usize = 100;

/// A path template with enough pages behind it to be worth a pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The regex a URI row would carry.
    pub allow: String,
    /// How many cached pages match it.
    pub pages: usize,
    /// Ruleset name to coverage, best first: what already works here.
    pub coverage: Vec<(String, u32)>,
    /// Properties no ruleset filled on any sampled page — where a site rule is
    /// actually needed.
    pub missing: Vec<String>,
}

/// Reduce a URL path to the pattern that would match its siblings.
///
/// A segment that is numeric, or long and slug-shaped, is an identifier and
/// becomes `.*`. Everything else is structure and is kept. `/news/articles/
/// c4g7zen0vveo` and `/news/articles/c9dw051g53go` both give
/// `^/news/articles/.*$`, which is the pattern a person would write.
pub fn template(path: &str) -> String {
    let segments: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|segment| {
            let numeric = segment.chars().all(|c| c.is_ascii_digit());
            // Long, or carrying digits among letters: an id or a slug, not a
            // section name. Sections are short words.
            let identifier = segment.len() > 12
                || (segment.len() > 6 && segment.chars().any(|c| c.is_ascii_digit()));
            if numeric || identifier {
                ".*".to_string()
            } else {
                regex::escape(segment)
            }
        })
        .collect();

    if segments.is_empty() {
        return "^/$".to_string();
    }
    format!("^/{}/?$", segments.join("/"))
}

pub struct AnalyseCorpus;

#[async_trait]
impl Job for AnalyseCorpus {
    async fn run(&self, ctx: &JobCtx) -> Result<JobOutcome> {
        let dir = ctx
            .args
            .get("dir")
            .ok_or_else(|| rssa_core::Error::Invalid("`dir` is required".into()))?;
        let dir = std::path::PathBuf::from(dir);
        let min_pages: usize = ctx
            .args
            .get("min_pages")
            .and_then(|m| m.parse().ok())
            .unwrap_or(5);

        let index = tokio::fs::read_to_string(dir.join("index.jsonl"))
            .await
            .map_err(|e| {
                rssa_core::Error::Invalid(format!(
                    "{}/index.jsonl: {e} — is this a directory `deep-crawl` wrote?",
                    dir.display()
                ))
            })?;

        // template -> the files that matched it
        let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for line in index.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let (Some(url), Some(file)) = (
                entry.get("url").and_then(|u| u.as_str()),
                entry.get("file").and_then(|f| f.as_str()),
            ) else {
                continue;
            };
            let Ok(parsed) = url::Url::parse(url) else {
                continue;
            };
            groups
                .entry(template(parsed.path()))
                .or_default()
                .push((url.to_string(), file.to_string()));
        }

        let rulesets = rssa_data::ruleset_names();
        let total = groups.len() as u64;
        let mut candidates = Vec::new();

        for (n, (allow, pages)) in groups.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                break;
            }
            ctx.progress(n as u64 + 1, total, allow);
            if pages.len() < min_pages {
                continue;
            }

            let mut coverage: Vec<(String, u32)> = Vec::new();
            let mut ever_filled: BTreeMap<String, bool> = BTreeMap::new();

            for name in &rulesets {
                let Some(set) = rssa_data::ruleset(name) else {
                    continue;
                };
                let Ok(rules) = set.resolved() else {
                    continue;
                };
                let mut filled = 0usize;
                let mut asked = 0usize;

                for (_, file) in pages.iter().take(SAMPLE) {
                    let Ok(html) = tokio::fs::read_to_string(dir.join(file)).await else {
                        continue;
                    };
                    // The ruleset says which type it builds. Hardcoding
                    // `article` meant a `person` ruleset — rules filling
                    // `full_name` and `bio` from an author profile — measured
                    // as covering nothing, because none of its properties
                    // exist on an article.
                    let mut object = Object::empty(&set.object_type);
                    crate::stages::fields::apply_rules(&rules, &html, &mut object);

                    for rule in rules.iter().filter_map(|r| r.field.as_deref()) {
                        asked += 1;
                        let got = object.text(rule).is_some_and(|v| !v.trim().is_empty());
                        if got {
                            filled += 1;
                        }
                        *ever_filled.entry(rule.to_string()).or_insert(false) |= got;
                    }
                }

                if let Some(pct) = (filled * 100).checked_div(asked) {
                    coverage.push((name.to_string(), pct as u32));
                }
            }

            coverage.sort_by_key(|(_, pct)| std::cmp::Reverse(*pct));
            let missing: Vec<String> = ever_filled
                .into_iter()
                .filter(|(_, filled)| !filled)
                .map(|(property, _)| property)
                .collect();

            candidates.push(Candidate {
                allow: allow.clone(),
                pages: pages.len(),
                coverage,
                missing,
            });
        }

        // Most pages first: the biggest group is the site's article shape, and
        // it is the pattern worth writing before any other.
        candidates.sort_by_key(|c| std::cmp::Reverse(c.pages));

        let summary = match candidates.first() {
            Some(best) => format!(
                "{} candidate pattern(s); the largest is `{}` with {} page(s){}",
                candidates.len(),
                best.allow,
                best.pages,
                match best.coverage.first() {
                    Some((name, pct)) => format!(", best covered by `{name}` at {pct}%"),
                    None => String::new(),
                }
            ),
            None => format!("no path template reached {min_pages} page(s)"),
        };

        Ok(JobOutcome {
            summary,
            detail: candidates
                .iter()
                .take(20)
                .map(|c| {
                    (
                        c.allow.clone(),
                        serde_json::json!({
                            "pages": c.pages,
                            "coverage": c.coverage.iter().map(|(n, p)| (n.clone(), *p))
                                .collect::<BTreeMap<_, _>>(),
                            // Where a site rule is actually needed: no shipped
                            // ruleset filled these on any sampled page.
                            "needs_rules_for": c.missing,
                        }),
                    )
                })
                .collect(),
        })
    }
}

pub struct AnalyseCorpusFactory;

impl JobFactory for AnalyseCorpusFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn params(&self) -> &'static [JobParam] {
        PARAMS
    }

    fn build(&self, _cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Job>> {
        Ok(std::sync::Arc::new(AnalyseCorpus))
    }
}
