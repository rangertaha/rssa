//! The classifier's models: loading, training, and re-embedding.
//!
//! One `classifier` row per decision (`map`, `create`) holds the fitted
//! weights, the threshold and the held-out accuracy. The store keeps them as a
//! snapshot (`Store::models`) the way it keeps the catalog, so classifying a
//! value costs no read.
//!
//! # Training is a promotion, not a replacement
//!
//! [`Classifiers::train`] refits each model on every reviewed `mapping` row,
//! scores the fit with cross-validation, and installs it only if it is **not
//! worse** than the live one on that held-out number. Ten reviews that happen
//! to contradict the last hundred do not knock a good model out; they lower
//! the new fit's score and it is reported, not promoted. This is the same
//! discipline any model registry applies before serving a new version.

use crate::dto::{key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::classify::{self, Decision, Model, Models};
use rssa_core::model::{ClassifierStatus, Object, TrainOutcome, TrainReport};
use rssa_core::Result;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

#[derive(Debug, Clone, SurrealValue)]
pub struct ClassifierRow {
    pub id: RecordId,
    pub decision: String,
    pub weights: Vec<f64>,
    pub threshold: f64,
    pub samples: i64,
    pub accuracy: f64,
    pub trained_at: Option<Datetime>,
}

impl ClassifierRow {
    fn model(self) -> Option<Model> {
        Some(Model {
            decision: Decision::parse(&self.decision)?,
            weights: self.weights.iter().map(|w| *w as f32).collect(),
            threshold: self.threshold as f32,
            samples: self.samples.max(0) as u64,
            accuracy: self.accuracy as f32,
            trained_at: crate::dto::from_opt_dt(self.trained_at),
        })
    }
}

/// What a reindex did.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reindexed {
    pub objects: u64,
    pub mappings: u64,
}

pub struct Classifiers<'a> {
    pub(crate) store: &'a Store,
}

impl Classifiers<'_> {
    /// The stored models, untrained where nothing has been stored.
    pub async fn load(&self) -> Result<Models> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM classifier")
            .await
            .map_err(|e| db_err("loading the classifier", e))?;
        let rows: Vec<ClassifierRow> = res
            .take(0)
            .map_err(|e| db_err("loading the classifier", e))?;
        let mut models = Models::default();
        for row in rows {
            if let Some(model) = row.model() {
                models.set(model);
            }
        }
        Ok(models)
    }

    async fn save(&self, model: &Model) -> Result<()> {
        self.store
            .db()
            .query(
                "UPSERT type::record($tb, $decision) SET
                     decision = $decision, weights = $weights, threshold = $threshold,
                     samples = $samples, accuracy = $accuracy, trained_at = $trained_at",
            )
            .bind(("tb", table::CLASSIFIER))
            .bind(("decision", model.decision.as_str().to_string()))
            .bind((
                "weights",
                model.weights.iter().map(|w| *w as f64).collect::<Vec<_>>(),
            ))
            .bind(("threshold", model.threshold as f64))
            .bind(("samples", model.samples as i64))
            .bind(("accuracy", model.accuracy as f64))
            .bind(("trained_at", model.trained_at.map(Datetime::from)))
            .await
            .map_err(|e| db_err("saving the classifier", e))?
            .check()
            .map_err(|e| db_err("saving the classifier", e))?;
        Ok(())
    }

    /// Refit both models on the reviewed rows and promote what improved.
    pub async fn train(&self) -> Result<TrainReport> {
        let rows = self.store.mappings().reviewed().await?;
        let live = self.store.models();
        let mut outcomes = Vec::new();

        // Map: was the nearest candidate what the value meant? Scored on the
        // features stored when the row was written, labelled by whether the
        // reviewer's target is that candidate.
        let map: Vec<(Vec<f32>, bool)> = rows
            .iter()
            .filter(|r| !r.features.is_empty())
            .filter_map(|r| {
                let top = candidate_ids(r).into_iter().next()?;
                let label = r.valid == Some(true) && r.target.as_ref().map(key_of) == Some(top);
                Some((r.features.iter().map(|f| *f as f32).collect(), label))
            })
            .collect();
        outcomes.push(self.fit_and_promote(Decision::Map, &map, &live).await?);

        // Create: did the value become a new object of the predicted kind
        // and relation?
        let create: Vec<(Vec<f32>, bool)> = rows
            .iter()
            .filter(|r| !r.create_features.is_empty() && r.predicted_kind.is_some())
            .map(|r| {
                let label = r.valid == Some(true)
                    && r.decision == "created"
                    && r.kind == r.predicted_kind
                    && r.relation == r.predicted_relation;
                (r.create_features.iter().map(|f| *f as f32).collect(), label)
            })
            .collect();
        outcomes.push(
            self.fit_and_promote(Decision::Create, &create, &live)
                .await?,
        );

        self.store.reload_models().await?;
        Ok(TrainReport { outcomes })
    }

    async fn fit_and_promote(
        &self,
        decision: Decision,
        examples: &[(Vec<f32>, bool)],
        live: &Models,
    ) -> Result<TrainOutcome> {
        let Some(training) = classify::train(decision, examples) else {
            return Ok(TrainOutcome {
                decision,
                samples: examples.len(),
                accuracy: None,
                promoted: false,
                reason: Some(if examples.len() < 2 {
                    "fewer than two reviewed rows".into()
                } else {
                    "every reviewed row has the same verdict, so there is nothing to \
                     separate"
                        .into()
                }),
            });
        };
        let current = live.get(decision);
        if current.is_trained() && training.accuracy < current.accuracy {
            return Ok(TrainOutcome {
                decision,
                samples: training.samples,
                accuracy: Some(training.accuracy),
                promoted: false,
                reason: Some(format!(
                    "held-out accuracy {:.2} is below the live model's {:.2}",
                    training.accuracy, current.accuracy
                )),
            });
        }
        self.save(&training.model).await?;
        Ok(TrainOutcome {
            decision,
            samples: training.samples,
            accuracy: Some(training.accuracy),
            promoted: true,
            reason: None,
        })
    }

    pub async fn status(&self) -> Result<ClassifierStatus> {
        let (unreviewed, valid, invalid) = self.store.mappings().counts().await?;
        Ok(ClassifierStatus {
            space: self.store.embedder().space().to_string(),
            models: self.store.models().all(),
            unreviewed,
            valid,
            invalid,
            unembedded: self.store.objects().count_unembedded().await?,
        })
    }

    /// Embed every object and mapping whose vector is not in the current
    /// space. What to run after switching embedders.
    pub async fn reindex(&self) -> Result<Reindexed> {
        const BATCH: usize = 200;
        let catalog = self.store.types();
        let mut done = Reindexed::default();

        loop {
            let objects = self.store.objects().unembedded(BATCH).await?;
            if objects.is_empty() {
                break;
            }
            // An object with no text gets no vector but does get the space,
            // so it is not asked for again — and its empty text is never
            // sent to the embedder, which an HTTP endpoint would refuse, and
            // the same batch would then be selected on every retry.
            let mut texts: Vec<String> = Vec::new();
            let mut with_text: Vec<&Object> = Vec::new();
            for object in &objects {
                let text = classify::text_of(&catalog, &object.kind, &object.properties);
                if text.trim().is_empty() {
                    if let Some(id) = &object.id {
                        self.store.objects().set_vector(id, None).await?;
                        done.objects += 1;
                    }
                } else {
                    texts.push(text);
                    with_text.push(object);
                }
            }
            let vectors = if texts.is_empty() {
                Vec::new()
            } else {
                self.store.embedder().embed(&texts).await?
            };
            for (object, vector) in with_text.iter().zip(vectors) {
                let Some(id) = &object.id else { continue };
                let vector =
                    Some(rssa_core::vector::fit(vector)).filter(|v| v.iter().any(|x| *x != 0.0));
                self.store
                    .objects()
                    .set_vector(id, vector.as_deref())
                    .await?;
                done.objects += 1;
            }
        }

        loop {
            let rows = self.store.mappings().unembedded(BATCH).await?;
            if rows.is_empty() {
                break;
            }
            let texts: Vec<String> = rows.iter().map(|r| r.input.clone()).collect();
            let vectors = self.store.embedder().embed(&texts).await?;
            for (row, vector) in rows.iter().zip(vectors) {
                self.store
                    .mappings()
                    .set_vector(&row.id, &rssa_core::vector::fit(vector))
                    .await?;
                done.mappings += 1;
            }
        }

        Ok(done)
    }
}

fn candidate_ids(row: &super::mappings::MappingRow) -> Vec<String> {
    crate::dto::value_to_json(row.candidates.clone())
        .and_then(|j| serde_json::from_value::<Vec<rssa_core::model::Candidate>>(j).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.object.0)
        .collect()
}
