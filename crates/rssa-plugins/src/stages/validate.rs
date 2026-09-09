//! The `validate` stage: is this object really one of these?
//!
//! # The failure it is for
//!
//! Extraction rules are written against a site's article pages, and then run
//! against whatever the crawl finds. A site's terms-and-conditions page, its
//! about page, a section index — all of them go through the same rules, and the
//! rules mostly work: there is an `<h1>`, there is an `og:title`, there is body
//! text. So a T&C page becomes an article, is stored as one, and is indistinguishable
//! from news in every listing that follows.
//!
//! Nothing in the catalog catches it. The object is valid: every property it
//! has is declared, every required one is present. It is not a SCHEMA failure —
//! it is a page that is not the kind of thing this source publishes.
//!
//! # How it is judged, and why it can be in the pipeline
//!
//! By comparison with what that SOURCE has already produced. A news feed's
//! articles nearly all carry a date, a byline, a summary; its terms page
//! carries almost none of them. So the source's stored objects are a profile of
//! what its articles look like, and an object missing several things that
//! nearly every sibling has is suspect.
//!
//! That is one bounded query per batch — objects of one kind from one URI, an
//! index-backed read with a limit — so its worst-case latency is statable,
//! which is the test for whether work belongs in a pipeline stage at all. A
//! model call or an embedding sweep is not, and belongs in a job.
//!
//! # It names no property
//!
//! The profile is over whatever properties the TYPE declares, so this works
//! for a type nobody had written a stage for. It does not know that an article
//! has a `published_at` — it knows that 98% of this source's objects have some
//! property that this one lacks.
//!
//! # What it does NOT do
//!
//! Judge a source it has not seen enough of. A profile built from four objects
//! says nothing, and rejecting real news because a source is new is a worse
//! failure than storing a terms page. Below the sample floor every object
//! passes.

use rssa_core::model::Object;
use std::collections::BTreeMap;

/// How often each property appears among one source's stored objects.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Profile {
    /// How many objects it was built from.
    pub sampled: usize,
    /// Property name to the number of sampled objects carrying it.
    pub present: BTreeMap<String, usize>,
}

impl Profile {
    /// Build a profile from a source's stored objects of one kind.
    pub fn of(objects: &[Object]) -> Self {
        let mut present: BTreeMap<String, usize> = BTreeMap::new();
        for object in objects {
            for name in object.properties.keys() {
                *present.entry(name.clone()).or_default() += 1;
            }
        }
        Self {
            sampled: objects.len(),
            present,
        }
    }

    /// The properties nearly every object from this source carries.
    ///
    /// "Nearly" rather than "every" on purpose: one article with no byline is
    /// ordinary, and a rule that only fires on 99% of pages is still a rule
    /// about what this source publishes.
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

/// What the stage decided about one object.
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

/// When to doubt an object.
#[derive(Debug, Clone)]
pub struct Options {
    /// Objects a source must have produced before its profile means anything.
    ///
    /// A profile built from four objects says nothing, and rejecting real news
    /// because a source is new is a worse failure than storing a terms page.
    pub min_sample: usize,
    /// How much of the sample must carry a property for it to be expected.
    pub expected_fraction: f64,
    /// How many expected properties an object may lack before it is suspect.
    ///
    /// More than one, because a single missing byline is ordinary. A page
    /// missing the date AND the byline AND the summary is not an article that
    /// happens to be sparse.
    pub allowed_missing: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            min_sample: 20,
            expected_fraction: 0.9,
            allowed_missing: 1,
        }
    }
}

/// Judge one object against the profile of what its source publishes.
pub fn judge(profile: &Profile, candidate: &Object, options: &Options) -> Verdict {
    if profile.sampled < options.min_sample {
        return Verdict::Ok;
    }

    let missing: Vec<String> = profile
        .expected(options.expected_fraction)
        .into_iter()
        .filter(|name| !candidate.properties.contains_key(*name))
        .map(str::to_string)
        .collect();

    if missing.len() > options.allowed_missing {
        Verdict::Suspect { missing }
    } else {
        Verdict::Ok
    }
}
