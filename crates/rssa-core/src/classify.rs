//! Mapping what an item says to the objects it means, by learning rather
//! than by rule.
//!
//! # The problem
//!
//! An item carries values — a byline, a publisher's name, a place — and some
//! of them name objects already stored, or objects that should exist. Which
//! ones, and which objects, is *entity resolution*, and this module deliberately
//! knows nothing about articles, people or any other kind: nothing here names
//! a property, a type or a relationship. That knowledge lives in the
//! reviewer's answers, and this module learns it from them.
//!
//! # The shape, which is the standard one
//!
//! Every record-linkage tool of note — Splink, Zingg, `dedupe`, OpenRefine's
//! reconciliation — has the same four stages, and so does this:
//!
//! 1. **Candidates.** Cheap retrieval that never decides: the value's vector
//!    (see [`crate::vector`]) finds the nearest stored objects, and the
//!    nearest *reviewed* mappings — the labelled examples.
//! 2. **Features.** Each candidate pair becomes a handful of numbers —
//!    [`MapFeatures`] — none of which names a kind.
//! 3. **A learned decision.** A [`Model`] (logistic regression over those
//!    numbers) gives a probability, and a threshold learned with it turns that
//!    into map, create, or *propose*. An untrained model proposes everything.
//! 4. **Review as training data.** A person or an agent marks a proposal
//!    valid or not, naming the target; [`train`] refits the model on every
//!    reviewed row, scores it held-out, and it replaces the live one only if
//!    it is not worse.
//!
//! The mechanics of stage 1 and of applying a decision need the database and
//! live in `rssa-store`; this module is the pure part, and it is tested
//! without one.

use crate::entity::{Catalog, PropertyKind, PropertyValue};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The numbers a "does this value mean that object" decision is made from.
///
/// Every one is in `[0, 1]`, and none says what kind of thing either side is.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct MapFeatures {
    /// Cosine similarity between the value's vector and the candidate's.
    pub similarity: f32,
    /// 1 if a reviewed-valid mapping with the SAME normalised input already
    /// points at this candidate — the value was seen before, elsewhere, and
    /// a reviewer said this is what it means.
    pub exact: f32,
    /// 1 if such an agreeing example came from the same site.
    pub same_domain: f32,
    /// 1 if such an agreeing example came from the same URI.
    pub same_uri: f32,
    /// Jaccard overlap between this value's topics and the agreeing examples'.
    pub topic_overlap: f32,
    /// The similarity-weighted share of nearby labelled examples that point
    /// at this candidate, minus those that were marked invalid for it.
    pub vote: f32,
    /// 1 if an extraction rule on the URI declared values of this property to
    /// be of the candidate's kind.
    pub rule_kind: f32,
}

impl MapFeatures {
    pub const LEN: usize = 7;

    pub fn to_vec(self) -> Vec<f32> {
        vec![
            self.similarity,
            self.exact,
            self.same_domain,
            self.same_uri,
            self.topic_overlap,
            self.vote,
            self.rule_kind,
        ]
    }
}

/// The numbers a "should this value become a new object of the predicted
/// kind" decision is made from. The kind and relation themselves come from
/// the labelled neighbours' majority; these say how much to trust it.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct CreateFeatures {
    /// The similarity-weighted share of nearby labelled examples whose
    /// reviewer chose this kind and relation.
    pub vote: f32,
    /// 1 if an example with the same normalised input was created as this
    /// kind before.
    pub exact: f32,
    pub same_domain: f32,
    pub same_uri: f32,
    pub topic_overlap: f32,
    /// 1 if a rule on the URI declared this kind for the property.
    pub rule_kind: f32,
}

impl CreateFeatures {
    pub const LEN: usize = 6;

    pub fn to_vec(self) -> Vec<f32> {
        vec![
            self.vote,
            self.exact,
            self.same_domain,
            self.same_uri,
            self.topic_overlap,
            self.rule_kind,
        ]
    }
}

/// The two decisions a model is trained for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    /// "This value means that stored object."
    Map,
    /// "This value is a new object of the predicted kind."
    Create,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Map => "map",
            Self::Create => "create",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "map" => Some(Self::Map),
            "create" => Some(Self::Create),
            _ => None,
        }
    }

    pub fn features(self) -> usize {
        match self {
            Self::Map => MapFeatures::LEN,
            Self::Create => CreateFeatures::LEN,
        }
    }
}

/// Logistic regression over a feature vector, with the threshold it was
/// evaluated at.
///
/// Serialised as-is into the `classifier` table, one row per [`Decision`],
/// and held by the store as a snapshot the way the catalog is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub decision: Decision,
    /// One weight per feature, then the bias.
    pub weights: Vec<f32>,
    /// The probability above which the decision is taken automatically.
    pub threshold: f32,
    /// How many reviewed rows it was fitted on.
    pub samples: u64,
    /// Held-out accuracy at `threshold`, from k-fold cross-validation.
    pub accuracy: f32,
    #[serde(default)]
    pub trained_at: Option<DateTime<Utc>>,
}

impl Model {
    /// A model that has learned nothing and therefore decides nothing: its
    /// threshold sits above any probability it can produce, so every value it
    /// sees becomes a proposal for a reviewer.
    pub fn untrained(decision: Decision) -> Self {
        Self {
            decision,
            weights: vec![0.0; decision.features() + 1],
            threshold: 1.1,
            samples: 0,
            accuracy: 0.0,
            trained_at: None,
        }
    }

    pub fn is_trained(&self) -> bool {
        self.trained_at.is_some()
    }

    /// The probability the decision is right for these features.
    pub fn probability(&self, features: &[f32]) -> f32 {
        let n = features.len().min(self.weights.len().saturating_sub(1));
        let z: f32 = features[..n]
            .iter()
            .zip(&self.weights)
            .map(|(x, w)| x * w)
            .sum::<f32>()
            + self.weights.last().copied().unwrap_or(0.0);
        sigmoid(z)
    }

    /// Whether the decision may be taken without a reviewer.
    ///
    /// `min_samples` is the floor below which no model is trusted, however
    /// good it looked on its own examples: three reviews can be fitted
    /// perfectly and mean nothing.
    pub fn accepts(&self, features: &[f32], min_samples: u64) -> bool {
        self.is_trained()
            && self.samples >= min_samples
            && self.probability(features) >= self.threshold
    }
}

/// The live models, one per decision — the snapshot the store hands out.
#[derive(Debug, Clone, PartialEq)]
pub struct Models {
    pub map: Model,
    pub create: Model,
}

impl Default for Models {
    fn default() -> Self {
        Self {
            map: Model::untrained(Decision::Map),
            create: Model::untrained(Decision::Create),
        }
    }
}

impl Models {
    pub fn get(&self, decision: Decision) -> &Model {
        match decision {
            Decision::Map => &self.map,
            Decision::Create => &self.create,
        }
    }

    pub fn set(&mut self, model: Model) {
        match model.decision {
            Decision::Map => self.map = model,
            Decision::Create => self.create = model,
        }
    }

    pub fn all(&self) -> Vec<Model> {
        vec![self.map.clone(), self.create.clone()]
    }
}

fn sigmoid(z: f32) -> f32 {
    1.0 / (1.0 + (-z).exp())
}

/// What [`train`] produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Training {
    pub model: Model,
    pub samples: usize,
    pub positives: usize,
    /// Held-out accuracy, the number that decides whether this replaces the
    /// live model.
    pub accuracy: f32,
}

/// Fit a model on labelled feature vectors and score it held-out.
///
/// `None` when there is nothing to learn from: fewer than two examples, or
/// only one class — a model fitted on all-valid rows learns to say yes to
/// everything, which is the reviewer's judgement thrown away.
///
/// The fit is plain gradient descent with a little L2 regularisation; the
/// threshold is the one that maximises accuracy on the training rows, ties
/// going to the higher — the cautious — value. The accuracy reported is
/// **k-fold cross-validated** (leave-one-out when there are ten or fewer
/// rows), because the accuracy on the rows a model was fitted to says
/// nothing about the next value it will see.
pub fn train(decision: Decision, examples: &[(Vec<f32>, bool)]) -> Option<Training> {
    let positives = examples.iter().filter(|(_, y)| *y).count();
    if examples.len() < 2 || positives == 0 || positives == examples.len() {
        return None;
    }

    let mut model = fit(decision, examples);
    model.threshold = best_threshold(&model, examples);

    let folds = examples.len().min(10);
    let mut correct = 0usize;
    for fold in 0..folds {
        let held: Vec<usize> = (0..examples.len())
            .filter(|i| fold_of(*i, folds) == fold)
            .collect();
        let rest: Vec<(Vec<f32>, bool)> = examples
            .iter()
            .enumerate()
            .filter(|(i, _)| fold_of(*i, folds) != fold)
            .map(|(_, e)| e.clone())
            .collect();
        let has_both = rest.iter().any(|(_, y)| *y) && rest.iter().any(|(_, y)| !*y);
        let m = if has_both {
            let mut m = fit(decision, &rest);
            m.threshold = best_threshold(&m, &rest);
            m
        } else {
            model.clone()
        };
        for i in held {
            let (x, y) = &examples[i];
            if (m.probability(x) >= m.threshold) == *y {
                correct += 1;
            }
        }
    }
    let accuracy = correct as f32 / examples.len() as f32;

    model.samples = examples.len() as u64;
    model.accuracy = accuracy;
    model.trained_at = Some(Utc::now());
    Some(Training {
        samples: examples.len(),
        positives,
        accuracy,
        model,
    })
}

/// Which fold a row falls in. Hashed rather than `i % folds`, so that rows
/// arriving in a periodic order — every tenth one from the same site, say —
/// do not all land in one fold and leave the others with nothing like them.
fn fold_of(i: usize, folds: usize) -> usize {
    ((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize % folds
}

fn fit(decision: Decision, examples: &[(Vec<f32>, bool)]) -> Model {
    const EPOCHS: usize = 600;
    const RATE: f32 = 0.5;
    const L2: f32 = 1e-4;

    let n = decision.features();
    let mut w = vec![0f32; n + 1];
    let m = examples.len() as f32;
    for _ in 0..EPOCHS {
        let mut grad = vec![0f32; n + 1];
        for (x, y) in examples {
            let feature = |j: usize| x.get(j).copied().unwrap_or(0.0);
            let z = w[n]
                + w[..n]
                    .iter()
                    .enumerate()
                    .map(|(j, wj)| wj * feature(j))
                    .sum::<f32>();
            let err = sigmoid(z) - if *y { 1.0 } else { 0.0 };
            for (j, g) in grad[..n].iter_mut().enumerate() {
                *g += err * feature(j);
            }
            grad[n] += err;
        }
        for (wj, g) in w[..n].iter_mut().zip(&grad[..n]) {
            *wj -= RATE * (g / m + L2 * *wj);
        }
        w[n] -= RATE * grad[n] / m;
    }
    Model {
        decision,
        weights: w,
        threshold: 0.5,
        samples: 0,
        accuracy: 0.0,
        trained_at: None,
    }
}

/// The threshold with the best training accuracy, preferring the higher one
/// when several tie: a doubtful automatic decision costs more than one more
/// proposal in the review queue.
fn best_threshold(model: &Model, examples: &[(Vec<f32>, bool)]) -> f32 {
    let mut best = (0usize, 0.5f32);
    let mut t = 0.5f32;
    while t <= 0.95 {
        let correct = examples
            .iter()
            .filter(|(x, y)| (model.probability(x) >= t) == *y)
            .count();
        if correct >= best.0 {
            best = (correct, t);
        }
        t += 0.05;
    }
    best.1
}

// ------------------------------------------------------------------ the item

/// The text an object's vector is built from: every declared short-string
/// and prose value, in declared order, capped so a long body does not drown
/// the name. Nothing here names a property.
pub fn text_of(
    catalog: &Catalog,
    kind: &str,
    properties: &std::collections::BTreeMap<String, PropertyValue>,
) -> String {
    const CAP: usize = 2_000;
    let mut out = String::new();
    let Some(def) = catalog.get_type(kind) else {
        return out;
    };
    for p in &def.properties {
        if !matches!(p.kind, PropertyKind::String | PropertyKind::Text) {
            continue;
        }
        let Some(value) = properties.get(&p.name) else {
            continue;
        };
        for s in strings_of(value) {
            if out.len() >= CAP {
                break;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            let room = CAP - out.len();
            out.extend(s.chars().take(room));
        }
    }
    out
}

/// The values of an object that might name other objects: every element of
/// every short-string property, with the property it came from.
///
/// Prose is skipped — a body names things too, but that is extraction, not
/// resolution — and so is anything longer than [`MAX_VALUE`], which is a
/// short-string property holding prose. So are the object's OWN name: its
/// identity (the first property) and the one bound to the title column,
/// because a thing's name does not name another thing. Both are facts the
/// catalog states about a type, not facts this code knows about any type.
/// The properties in `except` are the ones something else already resolves.
pub fn mappable_values(
    catalog: &Catalog,
    kind: &str,
    properties: &std::collections::BTreeMap<String, PropertyValue>,
    except: &[&str],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(def) = catalog.get_type(kind) else {
        return out;
    };
    for p in &def.properties {
        if p.kind != PropertyKind::String
            || except.contains(&p.name.as_str())
            || def.identity().is_some_and(|i| i.name == p.name)
            || p.column == Some(crate::entity::Column::Title)
        {
            continue;
        }
        let Some(value) = properties.get(&p.name) else {
            continue;
        };
        for s in strings_of(value) {
            let s = s.trim();
            if s.is_empty() || s.chars().count() > MAX_VALUE {
                continue;
            }
            out.push((p.name.clone(), s.to_string()));
        }
    }
    out
}

/// The longest value treated as a name rather than as prose.
pub const MAX_VALUE: usize = 120;

/// The topics a value was seen with: every element of every LIST of short
/// strings on the object, counted. A list of short strings is what a
/// categorisation looks like whatever it is called, and counting is what lets
/// "politics" three times outweigh "farming" once.
pub fn topics_of(
    catalog: &Catalog,
    kind: &str,
    properties: &std::collections::BTreeMap<String, PropertyValue>,
) -> Vec<(String, u32)> {
    let mut counts: std::collections::BTreeMap<String, u32> = Default::default();
    if let Some(def) = catalog.get_type(kind) {
        for p in &def.properties {
            if p.kind != PropertyKind::String || !p.many {
                continue;
            }
            if let Some(PropertyValue::List(items)) = properties.get(&p.name) {
                for item in items {
                    if let PropertyValue::Text(s) = item {
                        let k = crate::vector::key(s);
                        if !k.is_empty() {
                            *counts.entry(k).or_default() += 1;
                        }
                    }
                }
            }
        }
    }
    counts.into_iter().collect()
}

fn strings_of(value: &PropertyValue) -> Vec<&str> {
    match value {
        PropertyValue::Text(s) => vec![s.as_str()],
        PropertyValue::List(items) => items
            .iter()
            .filter_map(|i| match i {
                PropertyValue::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Jaccard overlap of two topic sets, weighted by count.
pub fn topic_overlap(a: &[(String, u32)], b: &[(String, u32)]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut inter = 0u32;
    let mut union = 0u32;
    for (name, n) in a {
        match b.iter().find(|(m, _)| m == name) {
            Some((_, k)) => {
                inter += n.min(k);
                union += n.max(k);
            }
            None => union += n,
        }
    }
    for (name, k) in b {
        if !a.iter().any(|(m, _)| m == name) {
            union += k;
        }
    }
    if union == 0 {
        0.0
    } else {
        inter as f32 / union as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: usize) -> Vec<(Vec<f32>, bool)> {
        // Valid when the similarity is high and the vote agrees; a few noisy
        // rows so nothing is perfectly separable.
        (0..n)
            .map(|i| {
                let sim = (i % 10) as f32 / 10.0;
                let vote = if i % 3 == 0 { 1.0 } else { 0.0 };
                let label = sim >= 0.7 || (vote > 0.0 && sim >= 0.5);
                (
                    MapFeatures {
                        similarity: sim,
                        vote,
                        ..Default::default()
                    }
                    .to_vec(),
                    label,
                )
            })
            .collect()
    }

    #[test]
    fn an_untrained_model_never_decides() {
        let m = Model::untrained(Decision::Map);
        let sure = MapFeatures {
            similarity: 1.0,
            exact: 1.0,
            vote: 1.0,
            ..Default::default()
        };
        assert!(!m.accepts(&sure.to_vec(), 0));
    }

    #[test]
    fn training_learns_a_separable_rule_and_reports_held_out_accuracy() {
        let t = train(Decision::Map, &rows(60)).expect("two classes");
        assert!(t.accuracy > 0.85, "held-out accuracy was {}", t.accuracy);
        assert_eq!(t.samples, 60);
        assert!(t.model.is_trained());
        let yes = MapFeatures {
            similarity: 0.95,
            vote: 1.0,
            ..Default::default()
        };
        let no = MapFeatures {
            similarity: 0.1,
            ..Default::default()
        };
        assert!(t.model.probability(&yes.to_vec()) > t.model.probability(&no.to_vec()));
        assert!(t.model.accepts(&yes.to_vec(), 20));
        assert!(!t.model.accepts(&no.to_vec(), 20));
    }

    #[test]
    fn one_class_is_nothing_to_learn_from() {
        let all_yes: Vec<_> = (0..5)
            .map(|_| (vec![0.5; MapFeatures::LEN], true))
            .collect();
        assert!(train(Decision::Map, &all_yes).is_none());
        assert!(train(Decision::Map, &[]).is_none());
    }

    #[test]
    fn a_trained_model_below_the_sample_floor_still_only_proposes() {
        let t = train(Decision::Map, &rows(12)).expect("two classes");
        let yes = MapFeatures {
            similarity: 0.95,
            vote: 1.0,
            ..Default::default()
        };
        assert!(!t.model.accepts(&yes.to_vec(), 20));
        assert!(t.model.accepts(&yes.to_vec(), 5));
    }

    #[test]
    fn topic_overlap_is_jaccard_over_counts() {
        let a = vec![("politics".to_string(), 2), ("trade".to_string(), 1)];
        let b = vec![("politics".to_string(), 1), ("farming".to_string(), 1)];
        // inter = 1, union = 2 + 1 + 1 = 4
        assert!((topic_overlap(&a, &b) - 0.25).abs() < 1e-6);
        assert_eq!(topic_overlap(&a, &[]), 0.0);
    }
}
