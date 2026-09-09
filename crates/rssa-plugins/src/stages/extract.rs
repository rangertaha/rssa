//! The `extract` stage: fetch the article and recover the body a feed truncated.
//!
//! Most feeds ship a teaser. This stage visits the article itself and pulls the
//! readable text out of it, so search has something to match and the TUI's
//! reader pane has something to show.
//!
//! It is the only stage that makes network requests, which shapes its design:
//!
//! * It runs **after** `dedupe`, so it never fetches an article already stored.
//!   On a feed polled hourly that is the difference between a handful of
//!   requests a day and one per item per poll.
//! * It fetches items **concurrently** but under a bounded limit, so a batch of
//!   two hundred does not open two hundred connections.
//! * It **skips** items that already have a real body, and never treats a
//!   failed fetch as a failed batch — a missing body is a worse item, not a
//!   broken run.
//!
//! It is off by default for that reason: it turns one fetch per feed into one
//! fetch per new item, which is a decision to make deliberately.

use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use rssa_core::entity::Column;
use rssa_core::model::Object;
use rssa_core::plugin::*;
use rssa_core::Result;
use scraper::{Html, Selector};
use serde::Deserialize;

pub const NAME: &str = "extract";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Fetches each article and recovers the body its feed truncated",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtractOptions {
    /// Only fetch when the stored body is shorter than this. A feed that
    /// already ships full text should not be re-fetched.
    pub min_content_chars: usize,
    /// Articles fetched at once.
    pub concurrency: usize,
    /// Selectors tried in order; the first that matches wins. The defaults
    /// cover the common semantic containers.
    pub selectors: Vec<String>,
    /// Elements removed before the text is taken.
    pub strip_selectors: Vec<String>,
    /// Cap on the extracted text.
    pub max_chars: usize,
    /// Give up on one batch after this many consecutive failures, rather than
    /// walking a whole feed's worth of dead links.
    pub max_consecutive_failures: usize,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            min_content_chars: 600,
            concurrency: 4,
            selectors: [
                "article",
                "main",
                "[role=main]",
                ".post-content",
                ".entry-content",
                ".article-body",
                "#content",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            strip_selectors: [
                "script",
                "style",
                "nav",
                "header",
                "footer",
                "aside",
                "form",
                "noscript",
                ".comments",
                ".related",
                ".advertisement",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            max_chars: 200_000,
            max_consecutive_failures: 10,
        }
    }
}

/// How much of a fetched page to keep for later rules.
///
/// The metadata every default rule reads — Open Graph, `link[rel=canonical]`,
/// the JSON-LD block — lives in `<head>`, and 64k reaches well past the end of
/// one on any page. Keeping the whole document instead would hold a batch's
/// worth of full articles in memory for the sake of a few tags, which on a
/// 200-item feed is the difference between megabytes and gigabytes.
const MARKUP_CHARS: usize = 64 * 1024;

pub struct Extract {
    options: ExtractOptions,
}

impl Extract {
    pub fn new(options: ExtractOptions) -> Self {
        Self { options }
    }

    /// Whether this object is worth a request.
    ///
    /// `address` and `body` are the properties playing the [`Column::Url`] and
    /// [`Column::Content`] roles for this object's type — `url` and `content`
    /// on an article, whatever a type declared at runtime binds to them. Named
    /// literally, this stage only ever repaired articles.
    fn needs_body(&self, object: &Object, address: &str, body: Option<&str>) -> bool {
        if object.text(address).unwrap_or_default().trim().is_empty() {
            return false;
        }
        let Some(body) = body else {
            // Nowhere to put a body. Fetching one would be a request whose
            // result is discarded.
            return false;
        };
        let have = object.text(body).map(|c| c.chars().count()).unwrap_or(0);
        have < self.options.min_content_chars
    }

    /// Pull the readable text out of a page. Separated from the fetch so it can
    /// be tested against fixtures.
    pub fn extract(&self, html: &str) -> Option<String> {
        let document = Html::parse_document(html);

        let strip: Vec<Selector> = self
            .options
            .strip_selectors
            .iter()
            .filter_map(|s| Selector::parse(s).ok())
            .collect();

        for candidate in &self.options.selectors {
            let Ok(selector) = Selector::parse(candidate) else {
                continue;
            };
            let Some(element) = document.select(&selector).next() else {
                continue;
            };

            // Collect the ids of the nodes to omit, then walk the subtree
            // skipping them. scraper's trees are immutable, so removal is done
            // by exclusion rather than by mutation.
            let mut excluded = std::collections::HashSet::new();
            for sel in &strip {
                for node in document.select(sel) {
                    excluded.insert(node.id());
                }
            }

            let text = text_of(element, &excluded);
            let cleaned = crate::downloaders::html::collapse_whitespace(&text);

            // A container that yields almost nothing is the wrong container;
            // try the next selector rather than storing a nav bar.
            if cleaned.chars().count() >= self.options.min_content_chars.min(200) {
                return Some(truncate(&cleaned, self.options.max_chars));
            }
        }

        None
    }
}

/// Text of a subtree, skipping excluded nodes and everything under them.
fn text_of(
    element: scraper::ElementRef<'_>,
    excluded: &std::collections::HashSet<ego_tree::NodeId>,
) -> String {
    let mut out = String::new();

    // Depth-first, pruning whole excluded subtrees rather than filtering text
    // afterwards — scraper's trees are immutable, so removal is by exclusion.
    let mut queue: Vec<ego_tree::NodeRef<'_, scraper::Node>> = vec![*element];

    while let Some(node) = queue.pop() {
        if excluded.contains(&node.id()) {
            continue;
        }
        if let scraper::Node::Text(text) = node.value() {
            out.push_str(text);
            out.push(' ');
        }
        // Reversed so the output keeps document order.
        for child in node.children().collect::<Vec<_>>().into_iter().rev() {
            queue.push(child);
        }
    }

    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

#[async_trait]
impl Stage for Extract {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        let catalog = ctx.catalog.clone();
        // Resolved per object, because a batch may carry more than one type.
        let roles = |object: &Object| {
            (
                catalog
                    .role(&object.kind, Column::Url)
                    .map(str::to_string)
                    .unwrap_or_default(),
                catalog
                    .role(&object.kind, Column::Content)
                    .map(str::to_string),
            )
        };

        let wanted: Vec<usize> = batch
            .objects
            .iter()
            .enumerate()
            .filter(|(_, object)| {
                let (address, body) = roles(object);
                self.needs_body(object, &address, body.as_deref())
            })
            .map(|(i, _)| i)
            .collect();

        if wanted.is_empty() {
            return Ok(batch);
        }

        let concurrency = self.options.concurrency.max(1);
        let mut consecutive_failures = 0usize;
        let mut pending = wanted.into_iter();
        let mut inflight = FuturesUnordered::new();

        loop {
            while inflight.len() < concurrency {
                if consecutive_failures >= self.options.max_consecutive_failures {
                    tracing::debug!(
                        "extract: {consecutive_failures} consecutive failures; \
                         stopping for this batch"
                    );
                    pending = Vec::new().into_iter();
                }
                let Some(index) = pending.next() else { break };

                let (address, _) = roles(&batch.objects[index]);
                let url = batch.objects[index]
                    .text(&address)
                    .unwrap_or_default()
                    .to_string();
                let http = ctx.http.clone();
                inflight.push(async move {
                    let parsed = url::Url::parse(&url).ok();
                    let result = match parsed {
                        Some(u) => http.get(&u, HttpRequest::default()).await.ok(),
                        None => None,
                    };
                    (index, result)
                });
            }

            if inflight.is_empty() {
                break;
            }

            if ctx.cancel.is_cancelled() {
                break;
            }

            let Some((index, response)) = inflight.next().await else {
                break;
            };

            // The page's own markup, kept on the BATCH for the rules that run
            // after this stage. It is what makes `extract` before `fields`
            // do what the documentation always said it did: this stage keeps
            // only the readable TEXT, which has no `<meta>`, no
            // `link[rel=canonical]` and no JSON-LD left in it, so rules placed
            // after it were being handed prose and matching nothing — silently,
            // on every article.
            //
            // Capped, and never stored. See `Batch::markup`.
            let markup: Option<String> = response.as_ref().map(|r| r.text().to_string());
            match response.and_then(|r| self.extract(&r.text())) {
                Some(body) => {
                    consecutive_failures = 0;
                    // Only if it is actually better than what the feed gave us.
                    //
                    // The acceptance floor for a container is
                    // `min_content_chars.min(200)`, so a page behind a consent
                    // or paywall interstitial whose `<main>` reads "Subscribe
                    // to continue reading…" clears it — and the body was then
                    // replaced unconditionally. A feed shipping 590 characters
                    // of real article (just under the 600 that triggers a
                    // fetch) lost them for a 210-character notice, permanently:
                    // `dedupe` recognises the item on every later poll, so
                    // `extract` never runs on it again.
                    let (address, target) = roles(&batch.objects[index]);
                    let Some(target) = target else { continue };
                    let have = batch.objects[index]
                        .text(&target)
                        .map(|c| c.chars().count())
                        .unwrap_or(0);
                    if body.chars().count() > have {
                        batch.objects[index].set_text(&target, body);
                    } else {
                        tracing::debug!(
                            url = batch.objects[index].text(&address).unwrap_or_default(),
                            "keeping the feed's body; the article page yielded less"
                        );
                    }
                }
                // A body we could not get is a poorer item, not a failed run.
                None => consecutive_failures += 1,
            }

            // Recorded whether or not the readable text was usable: a page
            // whose article container this stage could not find still carries
            // the metadata a rule wants, in its head.
            if let Some(markup) = markup {
                // By URL, through the one function both sides use. This was
                // `object.key`, which only `fingerprint` writes — so with
                // `extract` before it, every key was empty and this silently
                // dropped the markup it had just paid a request for.
                let key = Batch::markup_key(&batch.objects[index], &catalog).to_string();
                if !key.is_empty() {
                    batch.markup.insert(key, truncate(&markup, MARKUP_CHARS));
                }
            }
        }

        Ok(batch)
    }
}

pub struct ExtractFactory;

impl StageFactory for ExtractFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Stage>> {
        Ok(std::sync::Arc::new(Extract::new(cfg.get()?)))
    }
}
