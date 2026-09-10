//! `validate`: doubt an event that does not look like what its source
//! publishes.
//!
//! # The problem it addresses
//!
//! A crawl of a news site collects the odd thing that is not a story: the
//! terms page, the cookie notice, a section index. Every one has a URL and a
//! title. What it lacks is what nearly every real story from the same source
//! has — a byline, a date, a summary — and that is the only signal there is.
//!
//! # What it does
//!
//! It builds a profile of the source from the events already stored for
//! it: which fields and `extra` entries nearly every one carries. An event
//! missing more of those than a source's stories plausibly do is marked
//! `valid = false`. Nothing is dropped: a wrong doubt costs a flag a person
//! can flip, a wrong drop costs the story.
//!
//! Not in the default chain. A source needs a sample before its profile
//! means anything, and until then every event is `Ok`.

use async_trait::async_trait;
use rssa_core::model::Event;
use rssa_core::plugin::*;
use rssa_core::Result;
use rssa_store::repo::EventFilter;
use rssa_store::Store;
use serde::Deserialize;
use std::collections::BTreeMap;

pub const NAME: &str = "validate";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Marks events that lack what their source's stories nearly always have",
};

/// How often each field appears among one source's stored events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Profile {
    /// How many events it was built from.
    pub sampled: usize,
    /// Field name to the number of sampled events carrying it.
    pub present: BTreeMap<String, usize>,
}

/// The fields an event carries: the fixed ones that are set, and every
/// `extra` entry.
fn fields_of(event: &Event) -> Vec<String> {
    let mut out = Vec::new();
    if !event.title.trim().is_empty() {
        out.push("title".into());
    }
    if event
        .summary
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        out.push("summary".into());
    }
    if event.published.is_some() {
        out.push("published".into());
    }
    out.extend(event.extra.keys().cloned());
    out
}

impl Profile {
    /// Build a profile from a source's stored events.
    pub fn of(events: &[Event]) -> Self {
        let mut present: BTreeMap<String, usize> = BTreeMap::new();
        for event in events {
            for name in fields_of(event) {
                *present.entry(name).or_default() += 1;
            }
        }
        Self {
            sampled: events.len(),
            present,
        }
    }

    /// The fields nearly every event from this source carries.
    ///
    /// "Nearly" rather than "every" on purpose: one story with no byline is
    /// ordinary, and a field present on 99% of pages is still what this
    /// source publishes.
    pub fn expected(&self, fraction: f64) -> Vec<&str> {
        if self.sampled == 0 {
            return Vec::new();
        }
        self.present
            .iter()
            .filter(|(_, count)| (**count as f64) / (self.sampled as f64) >= fraction)
            .map(|(name, _)| name.as_str())
            .collect()
    }
}

/// What the stage decided about one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// It looks like what this source publishes, or there is not enough to say.
    Ok,
    /// It is missing things nearly every sibling has.
    Suspect {
        /// Which ones, so the decision can be explained rather than trusted.
        missing: Vec<String>,
    },
}

/// When to doubt an event.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    /// Events a source must have produced before its profile means anything.
    ///
    /// A profile built from four events says nothing, and doubting real news
    /// because a source is new is a worse failure than passing a terms page.
    pub min_sample: usize,
    /// How much of the sample must carry a field for it to be expected.
    pub expected_fraction: f64,
    /// How many expected fields an event may lack before it is suspect.
    ///
    /// More than one, because a single missing byline is ordinary. A page
    /// missing the date AND the byline AND the summary is not a story that
    /// happens to be sparse.
    pub allowed_missing: usize,
    /// How many stored events to profile a source from.
    pub sample: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            min_sample: 20,
            expected_fraction: 0.9,
            allowed_missing: 1,
            sample: 200,
        }
    }
}

/// Judge one event against the profile of what its source publishes.
pub fn judge(profile: &Profile, candidate: &Event, options: &Options) -> Verdict {
    if profile.sampled < options.min_sample {
        return Verdict::Ok;
    }
    let have = fields_of(candidate);
    let missing: Vec<String> = profile
        .expected(options.expected_fraction)
        .into_iter()
        .filter(|name| !have.iter().any(|h| h == name))
        .map(str::to_string)
        .collect();
    if missing.len() > options.allowed_missing {
        Verdict::Suspect { missing }
    } else {
        Verdict::Ok
    }
}

pub struct Validate {
    store: Store,
    options: Options,
}

#[async_trait]
impl Stage for Validate {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        if batch.events.is_empty() {
            return Ok(batch);
        }
        // One read per batch: every event in it is from the same URI.
        let sample = self
            .store
            .events()
            .list(&EventFilter {
                uri: Some(batch.uri.clone()),
                limit: self.options.sample,
                ..Default::default()
            })
            .await?;
        let profile = Profile::of(&sample);
        for event in &mut batch.events {
            if let Verdict::Suspect { missing } = judge(&profile, event, &self.options) {
                tracing::debug!(url = %event.url, ?missing, "doubted: missing what its siblings have");
                event.valid = false;
            }
        }
        Ok(batch)
    }
}

pub struct ValidateFactory {
    store: Store,
}

impl ValidateFactory {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl StageFactory for ValidateFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Stage>> {
        Ok(std::sync::Arc::new(Validate {
            store: self.store.clone(),
            options: cfg.get()?,
        }))
    }
}
