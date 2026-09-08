//! Topic records: the tag vocabulary.

use crate::dto::{table, TopicRow};
use crate::repo::{atomic, db_err, is_unique_violation};
use crate::Store;
use rssa_core::model::{Topic, TopicId};
use rssa_core::{Error, Result};
use surrealdb::types::Datetime;

/// Turn a display name into the slug used for lookups and URLs.
pub fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_dash = true; // trims a leading dash
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// How many objects carry a topic, as a projection.
///
/// It has to be asked for by name — `SELECT *` alone comes back without it and
/// `TopicRow` fails to decode. That is deliberate: it means a statement that
/// forgets it fails loudly, rather than quietly returning topics whose counts
/// are all zero.
const USAGE: &str = "array::len(<-tagged) AS usage";

pub struct Topics<'a> {
    store: &'a Store,
}

impl<'a> Topics<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub async fn list(&self) -> Result<Vec<Topic>> {
        let mut res = self
            .store
            .db()
            .query(format!("SELECT *, {USAGE} FROM topic ORDER BY name"))
            .await
            .map_err(|e| db_err("listing topics", e))?;
        let rows: Vec<TopicRow> = res.take(0).map_err(|e| db_err("listing topics", e))?;
        Ok(rows.into_iter().map(Topic::from).collect())
    }

    pub async fn get(&self, id: &TopicId) -> Result<Option<Topic>> {
        let mut res = self
            .store
            .db()
            .query(format!("SELECT *, {USAGE} FROM type::record($tb, $id)"))
            .bind(("tb", table::TOPIC))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching a topic", e))?;
        let row: Option<TopicRow> = res.take(0).map_err(|e| db_err("fetching a topic", e))?;
        Ok(row.map(Topic::from))
    }

    /// Look a topic up by name or slug — how `rssa topic` addresses one.
    pub async fn by_name(&self, name: &str) -> Result<Option<Topic>> {
        let slug = slugify(name);
        let mut res = self
            .store
            .db()
            .query(format!(
                "SELECT *, {USAGE} FROM topic WHERE slug = $slug OR name = $name LIMIT 1"
            ))
            .bind(("slug", slug))
            .bind(("name", name.to_string()))
            .await
            .map_err(|e| db_err("fetching a topic by name", e))?;
        let row: Option<TopicRow> = res.take(0).map_err(|e| db_err("fetching a topic", e))?;
        Ok(row.map(Topic::from))
    }

    /// Resolve several names at once, for `--topic 'sports politics'`.
    /// Unknown names are reported rather than silently ignored, so a typo does
    /// not quietly return the unfiltered result set.
    pub async fn resolve_all(&self, names: &[String]) -> Result<Vec<Topic>> {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for name in names {
            match self.by_name(name).await? {
                Some(t) => found.push(t),
                None => missing.push(name.clone()),
            }
        }
        if !missing.is_empty() {
            return Err(Error::NotFound(format!(
                "no such topic: {}",
                missing.join(", ")
            )));
        }
        Ok(found)
    }

    pub async fn create(&self, name: &str, description: Option<&str>) -> Result<Topic> {
        let slug = slugify(name);
        if slug.is_empty() {
            return Err(Error::Invalid(format!(
                "`{name}` does not yield a usable topic name"
            )));
        }

        let mut q = self
            .store
            .db()
            .query(format!(
                "CREATE topic SET name = $name, slug = $slug,
                     description = $description, created_at = $now
                 RETURN *, {USAGE}"
            ))
            .bind(("name", name.to_string()))
            .bind(("slug", slug))
            .bind(("description", description.map(str::to_string)))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("creating a topic", e))?;

        let errs = q.take_errors();
        if let Some((_, e)) = errs.into_iter().next() {
            let msg = e.to_string();
            if is_unique_violation(&msg) {
                return Err(Error::Invalid(format!("topic `{name}` already exists")));
            }
            return Err(db_err("creating a topic", msg));
        }

        let row: Option<TopicRow> = q.take(0).map_err(|e| db_err("creating a topic", e))?;
        row.map(Topic::from)
            .ok_or_else(|| Error::store("creating a topic returned no record"))
    }

    /// Rename a topic, keeping its id and therefore every item already tagged
    /// with it — `rssa topic rename 'sports' 'politics'`.
    /// Replace a topic's description. `None` clears it.
    pub async fn set_description(&self, id: &TopicId, description: Option<&str>) -> Result<Topic> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) MERGE {{ description: $description }}
                 RETURN *, {USAGE}"
            ))
            .bind(("tb", table::TOPIC))
            .bind(("id", id.0.clone()))
            .bind(("description", description.map(str::to_string)))
            .await
            .map_err(|e| db_err("describing a topic", e))?;
        let row: Option<TopicRow> = res.take(0).map_err(|e| db_err("describing a topic", e))?;
        row.map(Topic::from)
            .ok_or_else(|| Error::NotFound(format!("topic {id}")))
    }

    pub async fn rename(&self, id: &TopicId, new_name: &str) -> Result<Topic> {
        let slug = slugify(new_name);
        if slug.is_empty() {
            return Err(Error::Invalid(format!(
                "`{new_name}` does not yield a usable topic name"
            )));
        }

        let mut q = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) MERGE {{ name: $name, slug: $slug }}
                 RETURN *, {USAGE}"
            ))
            .bind(("tb", table::TOPIC))
            .bind(("id", id.0.clone()))
            .bind(("name", new_name.to_string()))
            .bind(("slug", slug))
            .await
            .map_err(|e| db_err("renaming a topic", e))?;

        let errs = q.take_errors();
        if let Some((_, e)) = errs.into_iter().next() {
            let msg = e.to_string();
            if is_unique_violation(&msg) {
                return Err(Error::Invalid(format!("topic `{new_name}` already exists")));
            }
            return Err(db_err("renaming a topic", msg));
        }

        let row: Option<TopicRow> = q.take(0).map_err(|e| db_err("renaming a topic", e))?;
        row.map(Topic::from)
            .ok_or_else(|| Error::NotFound(format!("topic {id}")))
    }

    /// Delete a topic and detach it from every object carrying it.
    ///
    /// The edges go in the same transaction. A relation's `in`/`out` are not
    /// enforced against a record that has gone, so deleting only the topic
    /// would leave `tagged` rows pointing at nothing — invisible, permanent,
    /// and counted by nothing that could find them.
    pub async fn delete(&self, id: &TopicId) -> Result<()> {
        self.store
            .db()
            .query(atomic(
                "DELETE tagged WHERE out = type::record($tb, $id);
                 DELETE type::record($tb, $id);",
            ))
            .bind(("tb", table::TOPIC))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("deleting a topic", e))?
            .check()
            .map_err(|e| db_err("deleting a topic", e))?;
        Ok(())
    }
}
