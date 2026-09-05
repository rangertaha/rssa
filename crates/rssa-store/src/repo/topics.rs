//! Topic records and their tagging rules.

use crate::dto::{json_to_value, table, TopicRow};
use crate::repo::{atomic, db_err, is_unique_violation};
use crate::Store;
use rssa_core::model::{Topic, TopicId, TopicRule};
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
            .query("SELECT * FROM topic ORDER BY name")
            .await
            .map_err(|e| db_err("listing topics", e))?;
        let rows: Vec<TopicRow> = res.take(0).map_err(|e| db_err("listing topics", e))?;
        Ok(rows.into_iter().map(Topic::from).collect())
    }

    pub async fn get(&self, id: &TopicId) -> Result<Option<Topic>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $id)")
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
            .query("SELECT * FROM topic WHERE slug = $slug OR name = $name LIMIT 1")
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

    pub async fn create(&self, name: &str, rules: Vec<TopicRule>) -> Result<Topic> {
        let slug = slugify(name);
        if slug.is_empty() {
            return Err(Error::Invalid(format!(
                "`{name}` does not yield a usable topic name"
            )));
        }
        let rules_value = json_to_value(&serde_json::to_value(&rules).unwrap_or_default());

        let mut q = self
            .store
            .db()
            .query("CREATE topic SET name = $name, slug = $slug, rules = $rules, created_at = $now")
            .bind(("name", name.to_string()))
            .bind(("slug", slug))
            .bind(("rules", rules_value))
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

    /// Replace a topic's rules.
    pub async fn set_rules(&self, id: &TopicId, rules: Vec<TopicRule>) -> Result<Topic> {
        let rules_value = json_to_value(&serde_json::to_value(&rules).unwrap_or_default());
        let mut res = self
            .store
            .db()
            .query("UPDATE type::record($tb, $id) MERGE { rules: $rules }")
            .bind(("tb", table::TOPIC))
            .bind(("id", id.0.clone()))
            .bind(("rules", rules_value))
            .await
            .map_err(|e| db_err("updating a topic", e))?;
        let row: Option<TopicRow> = res.take(0).map_err(|e| db_err("updating a topic", e))?;
        row.map(Topic::from)
            .ok_or_else(|| Error::NotFound(format!("topic {id}")))
    }

    /// Rename a topic, keeping its id and therefore every item already tagged
    /// with it — `rssa topic rename 'sports' 'politics'`.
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
            .query("UPDATE type::record($tb, $id) MERGE { name: $name, slug: $slug }")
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

    /// Delete a topic and detach it from every item carrying it.
    pub async fn delete(&self, id: &TopicId) -> Result<()> {
        self.store
            .db()
            .query(atomic(
                "UPDATE item SET topics -= type::record($tb, $id)
                 WHERE type::record($tb, $id) IN topics;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_lowercase_and_dash_separated() {
        assert_eq!(slugify("sports"), "sports");
        assert_eq!(slugify("World News"), "world-news");
        assert_eq!(slugify("  Crypto & Finance  "), "crypto-finance");
        assert_eq!(slugify("BTC/USD"), "btc-usd");
        assert_eq!(slugify("---"), "");
    }
}
