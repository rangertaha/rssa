//! Walk a site deeply, cache the pages, and put nothing through the pipeline.
//!
//! # Why this cannot be a crawl
//!
//! The engine is built for time-to-first-item. A deep walk of a news archive is
//! tens of thousands of pages over hours, and running it through the lanes
//! would put that behind — and in front of — every feed the daemon polls: the
//! download lane's permits, the merge lane's channels and the pipeline's
//! budget are all sized for a batch of feed items, not for an archive.
//!
//! So this is a **job**. It fetches through the same HTTP stack (robots,
//! per-host politeness, redirect policy, body caps — none of that is optional
//! and none of it is duplicated here), and stops there. Nothing is normalised,
//! deduplicated, fingerprinted, extracted or exported.
//!
//! # Why cache rather than store
//!
//! Because the point is to be able to decide LATER. A deep crawl is what you
//! run before you know the rules: fetch the archive once, then write selectors
//! against a corpus that is already on disk and re-run them in seconds instead
//! of re-fetching a publisher's ten thousand pages every time a selector is
//! wrong.
//!
//! Storing objects would require rules that do not exist yet, and would put
//! provisional extractions in the graph. Caching separates "I have the bytes"
//! from "I know what they mean", and only the first is expensive.
//!
//! That is also the polite order: one pass over a site, then as many
//! extractions as it takes.
//!
//! Pages go to a **directory**, not to the response cache and not to a table.
//! The response cache — both tiers — is keyed by URL hash and expires on a
//! window: right for a crawl that re-reaches yesterday's articles, wrong for a
//! corpus you come back to next week. And a directory of recorded pages beside
//! an index is precisely what `crates/rssa-data/sites/<host>/fixtures/` already
//! is, so what this produces can become a curated site's fixtures without
//! conversion.
//!
//! So the fetches carry `no_store`. Without it the same archive is written
//! twice — once here, once into the disk cache — and the second copy is worse
//! than useless: every page is fetched exactly once, so no entry can ever be
//! hit, and the writes evict the entries the engine's scheduled polls would
//! have reused.
//!
//! # It defines rules as it goes
//!
//! What comes back is the shape of a site: which paths exist, how many pages
//! are under each, what depth they sit at. That is the raw material for the URI
//! patterns somebody has to write, and the job reports it — the commonest path
//! prefixes, with counts — so the patterns are derived from what the site
//! actually has rather than guessed from its navigation.

use async_trait::async_trait;
use rssa_core::plugin::*;
use rssa_core::Result;
use std::collections::{BTreeMap, HashSet, VecDeque};

pub const NAME: &str = "deep-crawl";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Job,
    version: env!("CARGO_PKG_VERSION"),
    description: "Walks a site deeply and caches the pages, without touching the pipeline",
};

static PARAMS: &[JobParam] = &[
    JobParam {
        name: "url",
        description: "Where to start",
        required: true,
        pattern: Some(r"^https?://\S+$"),
    },
    JobParam {
        name: "allow",
        description: "Regex a URL must match to be followed. Defaults to same-host",
        required: false,
        pattern: None,
    },
    JobParam {
        name: "depth",
        description: "How many hops from the start. Default 2",
        required: false,
        pattern: Some(r"^\d{1,2}$"),
    },
    JobParam {
        name: "out",
        description: "Directory for the cached pages. Defaults to <data>/crawls/<host>",
        required: false,
        pattern: None,
    },
    JobParam {
        name: "budget",
        description: "Most pages to fetch. Default 500, and there is a hard ceiling",
        required: false,
        pattern: Some(r"^\d{1,6}$"),
    },
];

/// However large a budget is asked for, this is the most one job will fetch.
///
/// A ceiling rather than a default, because the argument comes over an API and
/// "500000" is one keystroke from "50000". The cost of being wrong is borne by
/// a publisher who did not ask to be crawled.
const HARD_CEILING: usize = 50_000;

/// `[jobs.deep-crawl]` options.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeepCrawlOptions {
    /// Where cached pages go when the caller names no directory.
    pub out: std::path::PathBuf,
}

impl Default for DeepCrawlOptions {
    fn default() -> Self {
        Self {
            out: std::path::PathBuf::from("crawls"),
        }
    }
}

pub struct DeepCrawl {
    options: DeepCrawlOptions,
}

#[async_trait]
impl Job for DeepCrawl {
    async fn run(&self, ctx: &JobCtx) -> Result<JobOutcome> {
        let start = ctx
            .args
            .get("url")
            .ok_or_else(|| rssa_core::Error::Invalid("`url` is required".into()))?;
        let start =
            url::Url::parse(start).map_err(|e| rssa_core::Error::Invalid(format!("`url`: {e}")))?;

        let max_depth: usize = ctx
            .args
            .get("depth")
            .and_then(|d| d.parse().ok())
            .unwrap_or(2);
        let budget = ctx
            .args
            .get("budget")
            .and_then(|b| b.parse().ok())
            .unwrap_or(500usize)
            .min(HARD_CEILING);

        // Same host unless told otherwise. A deep crawl that wanders off the
        // site is a crawl of the web.
        let host = start.host_str().unwrap_or_default().to_string();
        let allow = match ctx.args.get("allow") {
            Some(pattern) => Some(
                regex::Regex::new(pattern)
                    .map_err(|e| rssa_core::Error::Invalid(format!("`allow`: {e}")))?,
            ),
            None => None,
        };

        let out = match ctx.args.get("out") {
            Some(dir) => std::path::PathBuf::from(dir),
            None => self.options.out.join(&host),
        };
        tokio::fs::create_dir_all(&out)
            .await
            .map_err(|e| rssa_core::Error::Invalid(format!("{}: {e}", out.display())))?;
        // The index is what makes the directory a corpus rather than a pile of
        // files: without the URL beside each one, nothing can tell which page
        // is which, and a rule cannot be checked against the page it was
        // written for.
        let mut index = Vec::new();

        let mut queue: VecDeque<(url::Url, usize)> = VecDeque::from([(start.clone(), 0)]);
        let mut seen: HashSet<String> = HashSet::from([start.to_string()]);
        let mut fetched = 0usize;
        let mut failed = 0usize;
        // Path prefixes and how many pages sit under each — the shape of the
        // site, and the raw material for the URI patterns somebody writes next.
        let mut shape: BTreeMap<String, u64> = BTreeMap::new();

        while let Some((url, depth)) = queue.pop_front() {
            if fetched >= budget || ctx.cancel.is_cancelled() {
                break;
            }

            // Through the shared stack: robots, per-host politeness, redirect
            // policy, body caps. A job may take an hour; it may not be rude.
            //
            // `no_store` because the corpus below IS this job's copy; see the
            // module header for why a second one costs rather than saves.
            let request = HttpRequest {
                no_store: true,
                ..HttpRequest::default()
            };
            let response = match ctx.http.get(&url, request).await {
                Ok(response) => response,
                Err(e) => {
                    tracing::debug!(%url, "deep crawl could not fetch: {e}");
                    failed += 1;
                    continue;
                }
            };

            let body = response.text();
            let name = format!("{}.html", blake3::hash(url.as_str().as_bytes()).to_hex());
            if let Err(e) = tokio::fs::write(out.join(&name), body.as_bytes()).await {
                tracing::warn!(%url, "could not cache the page: {e}");
                failed += 1;
                continue;
            }
            index.push(serde_json::json!({
                "url": url.to_string(),
                "file": name,
                "depth": depth,
                "fetched_at": chrono::Utc::now(),
            }));
            fetched += 1;
            *shape.entry(prefix(&url)).or_default() += 1;
            ctx.progress(fetched as u64, budget as u64, url.to_string());

            if depth >= max_depth {
                continue;
            }
            for link in links(&body, &response.final_url) {
                if link.host_str().unwrap_or_default() != host {
                    continue;
                }
                if let Some(allow) = &allow {
                    if !allow.is_match(link.as_str()) {
                        continue;
                    }
                }
                if seen.insert(link.to_string()) {
                    queue.push_back((link, depth + 1));
                }
            }
        }

        let manifest: String = index.iter().map(|entry| format!("{entry}\n")).collect();
        if let Err(e) = tokio::fs::write(out.join("index.jsonl"), manifest).await {
            tracing::warn!("could not write the crawl index: {e}");
        }

        let mut ranked: Vec<(String, u64)> = shape.into_iter().collect();
        ranked.sort_by_key(|(_, n)| std::cmp::Reverse(*n));

        Ok(JobOutcome {
            summary: format!(
                "cached {fetched} page(s) from {host} into {}, {failed} failed, {} still queued",
                out.display(),
                queue.len()
            ),
            detail: std::iter::once(("fetched".to_string(), fetched.into()))
                .chain(std::iter::once(("failed".to_string(), failed.into())))
                .chain(
                    // The candidate patterns, worst-guess-first: a prefix with
                    // four thousand pages under it is a section, and a section
                    // is a URI pattern waiting to be written.
                    ranked
                        .into_iter()
                        .take(20)
                        .map(|(prefix, n)| (format!("path:{prefix}"), n.into())),
                )
                .collect(),
        })
    }
}

/// The first path segment, which is what a section looks like from outside.
fn prefix(url: &url::Url) -> String {
    match url.path_segments().and_then(|mut s| s.next()) {
        Some(first) if !first.is_empty() => format!("/{first}/"),
        _ => "/".to_string(),
    }
}

/// Every same-document link, resolved.
fn links(html: &str, base: &url::Url) -> Vec<url::Url> {
    let Ok(selector) = scraper::Selector::parse("a[href]") else {
        return Vec::new();
    };
    scraper::Html::parse_document(html)
        .select(&selector)
        .filter_map(|e| e.value().attr("href"))
        .filter_map(|href| base.join(href).ok())
        .filter(|u| u.scheme() == "http" || u.scheme() == "https")
        .map(|mut u| {
            // A fragment addresses a place within a document, not a document —
            // without this every anchor on a page is a separate "page".
            u.set_fragment(None);
            u
        })
        .collect()
}

pub struct DeepCrawlFactory;

impl JobFactory for DeepCrawlFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn params(&self) -> &'static [JobParam] {
        PARAMS
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Job>> {
        Ok(std::sync::Arc::new(DeepCrawl {
            options: cfg.get()?,
        }))
    }
}
