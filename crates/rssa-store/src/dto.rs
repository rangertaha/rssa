//! Mapping between SurrealDB records and `rssa-core` model types.
//!
//! The core model uses plain `String` ids holding the *bare key*; this module
//! adds and strips the table prefix. Keeping the prefix out of the model means
//! ids print cleanly in the CLI and TUI, and the model never mentions SurrealDB.

use rssa_core::model::*;
use rssa_core::{Error, Result};
use std::collections::BTreeMap;
use surrealdb::types::{
    Datetime, Decimal, Number, Object, RecordId, RecordIdKey, SurrealValue, ToSql, Value,
};

/// Table names, in one place so a typo cannot diverge between queries.
pub mod table {
    pub const DOMAIN: &str = "domain";
    pub const SOURCE: &str = "source";
    pub const ITEM: &str = "item";
    pub const TOPIC: &str = "topic";
    pub const RUN: &str = "run";
}

/// The bare key of a record id, as the model stores it.
pub fn key_of(id: &RecordId) -> String {
    match &id.key {
        RecordIdKey::String(s) => s.clone(),
        RecordIdKey::Number(n) => n.to_string(),
        RecordIdKey::Uuid(u) => u.to_string(),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
pub fn record(table: &str, key: &str) -> RecordId {
    RecordId::new(table, key)
}

pub fn from_dt(dt: Datetime) -> chrono::DateTime<chrono::Utc> {
    dt.into_inner()
}

pub fn from_opt_dt(dt: Option<Datetime>) -> Option<chrono::DateTime<chrono::Utc>> {
    dt.map(from_dt)
}

fn parse_url(s: &str, context: &str) -> Result<url::Url> {
    url::Url::parse(s)
        .map_err(|e| Error::store(format!("{context}: invalid stored URL `{s}`: {e}")))
}

// --------------------------------------------------------------------- domain

#[derive(Debug, Clone, SurrealValue)]
pub struct DomainRow {
    pub id: RecordId,
    pub host: String,
    pub title: Option<String>,
    pub enabled: bool,
    pub tags: Vec<String>,
    pub created_at: Datetime,
}

impl From<DomainRow> for Domain {
    fn from(r: DomainRow) -> Self {
        Domain {
            id: DomainId::new(key_of(&r.id)),
            host: r.host,
            title: r.title,
            enabled: r.enabled,
            tags: r.tags,
            created_at: from_dt(r.created_at),
        }
    }
}

// --------------------------------------------------------------------- source

#[derive(Debug, Clone, SurrealValue)]
pub struct SourceRow {
    pub id: RecordId,
    pub domain: RecordId,
    pub parent: Option<RecordId>,
    pub url: String,
    pub title: Option<String>,
    pub downloaders: Vec<String>,
    pub schedules: Vec<String>,
    pub config: Value,
    pub extract_rules: Value,
    pub enabled: bool,
    pub status: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_run: Option<Datetime>,
    pub next_run: Option<Datetime>,
    pub last_error: Option<String>,
    pub failure_count: i64,
    pub backoff_until: Option<Datetime>,
    pub item_count: i64,
    pub created_at: Datetime,
    pub updated_at: Datetime,
}

impl TryFrom<SourceRow> for Source {
    type Error = Error;

    fn try_from(r: SourceRow) -> Result<Self> {
        let url = parse_url(&r.url, "source")?;
        Ok(Source {
            id: SourceId::new(key_of(&r.id)),
            domain: DomainId::new(key_of(&r.domain)),
            parent: r.parent.as_ref().map(|p| SourceId::new(key_of(p))),
            url,
            title: r.title,
            downloaders: r.downloaders,
            schedules: r.schedules,
            config: value_to_config_map(r.config),
            extract_rules: decode_array(r.extract_rules, "source.extract_rules"),
            enabled: r.enabled,
            stored_status: parse_status(&r.status),
            etag: r.etag,
            last_modified: r.last_modified,
            last_run: from_opt_dt(r.last_run),
            next_run: from_opt_dt(r.next_run),
            last_error: r.last_error,
            failure_count: r.failure_count.max(0) as u32,
            backoff_until: from_opt_dt(r.backoff_until),
            item_count: r.item_count.max(0) as u64,
            created_at: from_dt(r.created_at),
            updated_at: from_dt(r.updated_at),
        })
    }
}

pub fn status_str(s: SourceStatus) -> &'static str {
    match s {
        SourceStatus::New => "new",
        SourceStatus::Ok => "ok",
        SourceStatus::Error => "error",
        SourceStatus::Backoff => "backoff",
        SourceStatus::Disabled => "disabled",
    }
}

fn parse_status(s: &str) -> SourceStatus {
    match s {
        "ok" => SourceStatus::Ok,
        "error" => SourceStatus::Error,
        "backoff" => SourceStatus::Backoff,
        "disabled" => SourceStatus::Disabled,
        _ => SourceStatus::New,
    }
}

// ----------------------------------------------------------------------- item

#[derive(Debug, Clone, SurrealValue)]
pub struct ItemRow {
    pub id: RecordId,
    pub source: RecordId,
    pub domain: RecordId,
    pub url: String,
    pub guid: Option<String>,
    pub fingerprint: String,
    pub title: String,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub author: Option<String>,
    pub lang: Option<String>,
    pub published_at: Option<Datetime>,
    pub fetched_at: Datetime,
    pub categories: Vec<String>,
    pub topics: Vec<RecordId>,
    pub media: Value,
    pub provenance: Vec<String>,
    pub read: bool,
    pub starred: bool,
    pub extra: Value,
}

impl From<ItemRow> for Item {
    fn from(r: ItemRow) -> Self {
        Item {
            id: Some(ItemId::new(key_of(&r.id))),
            source: SourceId::new(key_of(&r.source)),
            domain: DomainId::new(key_of(&r.domain)),
            url: r.url,
            guid: r.guid,
            fingerprint: r.fingerprint,
            title: r.title,
            summary: r.summary,
            content: r.content,
            author: r.author,
            lang: r.lang,
            published_at: from_opt_dt(r.published_at),
            fetched_at: from_dt(r.fetched_at),
            categories: r.categories,
            topics: r.topics.iter().map(|t| TopicId::new(key_of(t))).collect(),
            media: decode_array(r.media, "item.media"),
            provenance: r.provenance,
            read: r.read,
            starred: r.starred,
            extra: decode_extra(r.extra),
        }
    }
}

// ---------------------------------------------------------------------- topic

#[derive(Debug, Clone, SurrealValue)]
pub struct TopicRow {
    pub id: RecordId,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub created_at: Datetime,
}

impl From<TopicRow> for Topic {
    fn from(r: TopicRow) -> Self {
        Topic {
            id: TopicId::new(key_of(&r.id)),
            name: r.name,
            slug: r.slug,
            description: r.description,
            created_at: from_dt(r.created_at),
        }
    }
}

// ------------------------------------------------------------------------ run

#[derive(Debug, Clone, SurrealValue)]
pub struct RunRow {
    pub id: RecordId,
    pub source: RecordId,
    pub trigger: String,
    pub started_at: Datetime,
    pub finished_at: Option<Datetime>,
    pub status: String,
    pub items_found: i64,
    pub items_new: i64,
    pub error: Option<String>,
}

impl From<RunRow> for Run {
    fn from(r: RunRow) -> Self {
        Run {
            id: key_of(&r.id),
            source: SourceId::new(key_of(&r.source)),
            trigger: parse_trigger(&r.trigger),
            started_at: from_dt(r.started_at),
            finished_at: from_opt_dt(r.finished_at),
            status: parse_run_status(&r.status),
            items_found: r.items_found.max(0) as u64,
            items_new: r.items_new.max(0) as u64,
            error: r.error,
        }
    }
}

pub fn trigger_str(t: Trigger) -> &'static str {
    match t {
        Trigger::Schedule => "schedule",
        Trigger::Manual => "manual",
        Trigger::Scan => "scan",
        Trigger::Startup => "startup",
    }
}

fn parse_trigger(s: &str) -> Trigger {
    match s {
        "manual" => Trigger::Manual,
        "scan" => Trigger::Scan,
        "startup" => Trigger::Startup,
        _ => Trigger::Schedule,
    }
}

pub fn run_status_str(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Running => "running",
        RunStatus::Ok => "ok",
        RunStatus::Unchanged => "unchanged",
        RunStatus::Failed => "failed",
        RunStatus::Skipped => "skipped",
    }
}

fn parse_run_status(s: &str) -> RunStatus {
    match s {
        "ok" => RunStatus::Ok,
        "unchanged" => RunStatus::Unchanged,
        "failed" => RunStatus::Failed,
        "skipped" => RunStatus::Skipped,
        _ => RunStatus::Running,
    }
}

// ------------------------------------------------------------- value bridging
//
// SurrealDB's `Value` derives serde as an externally-tagged enum, so a plain
// JSON object does *not* deserialize into it. The loosely-typed columns
// (`media`, `extra`, `rules`, `config`) are therefore converted structurally
// rather than through serde, which also avoids a lossy JSON hop.

/// `serde_json::Value` -> SurrealDB `Value`.
pub fn json_to_value(j: &serde_json::Value) -> Value {
    match j {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Number(Number::Int(i))
            } else if let Some(u) = n.as_u64() {
                // A `u64` past `i64::MAX`. `Media.length` is a `u64` and
                // feed-rs hands `<enclosure length="...">` straight through, so
                // a feed can put one here. Falling through to `Float` would
                // round it and, worse, make the value undecodable on the way
                // back — a float is not a `u64` to serde, which used to cost
                // the item every one of its enclosures. `Decimal` holds it
                // exactly, and `value_to_json` reads whole decimals back as
                // integers.
                Value::Number(Number::Decimal(Decimal::from(u)))
            } else if let Some(f) = n.as_f64() {
                Value::Number(Number::Float(f))
            } else {
                Value::Null
            }
        }
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(a) => {
            let items: Vec<Value> = a.iter().map(json_to_value).collect();
            items.into_value()
        }
        serde_json::Value::Object(o) => {
            let mut obj = Object::new();
            for (k, v) in o {
                obj.insert(k.clone(), json_to_value(v));
            }
            Value::Object(obj)
        }
    }
}

/// SurrealDB `Value` -> `serde_json::Value`.
///
/// Types with no JSON equivalent (datetimes, record ids, durations) become
/// their string form, which is what a plugin reading `extra` would expect.
pub fn value_to_json(v: Value) -> Option<serde_json::Value> {
    Some(match v {
        Value::None | Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(b),
        Value::Number(Number::Int(i)) => serde_json::Value::from(i),
        Value::Number(Number::Float(f)) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        // A whole decimal is a number that outgrew `i64`, not a string: read it
        // back as one so the `u64` that `json_to_value` widened round-trips.
        // Anything with a fraction keeps its exact text, which `f64` would not.
        Value::Number(Number::Decimal(d)) => decimal_to_json(d),
        Value::String(s) => serde_json::Value::String(s),
        Value::Array(a) => {
            serde_json::Value::Array(a.into_iter().filter_map(value_to_json).collect())
        }
        Value::Object(o) => serde_json::Value::Object(
            o.into_inner()
                .into_iter()
                .filter_map(|(k, v)| value_to_json(v).map(|j| (k, j)))
                .collect(),
        ),
        Value::Datetime(d) => serde_json::Value::String(d.into_inner().to_rfc3339()),
        Value::Uuid(u) => serde_json::Value::String(u.to_string()),
        Value::RecordId(r) => serde_json::Value::String(ToSql::to_sql(&r)),
        other => serde_json::Value::String(ToSql::to_sql(&other)),
    })
}

fn decimal_to_json(d: Decimal) -> serde_json::Value {
    // Via the decimal's own text, which is exact — going through `f64` would
    // undo the precision the decimal was chosen for.
    let s = d.to_string();
    if let Ok(i) = s.parse::<i64>() {
        serde_json::Value::from(i)
    } else if let Ok(u) = s.parse::<u64>() {
        serde_json::Value::from(u)
    } else {
        serde_json::Value::String(s)
    }
}

/// Decode a loosely-typed array column one element at a time.
///
/// The whole column used to be `unwrap_or_default()`ed, so a single element
/// this build could not decode returned an empty `Vec` — every enclosure on an
/// item gone because one of them had an odd length, or a topic silently
/// matching nothing because one of its rules was unreadable, with nothing in
/// the log either way. That is the opposite of what `parse_status` does for
/// the same forward-compatibility problem: degrade the one field, keep the
/// rest. Element-wise decoding brings arrays in line, and says out loud what it
/// dropped.
fn decode_array<T: serde::de::DeserializeOwned>(v: Value, column: &str) -> Vec<T> {
    let json = match value_to_json(v) {
        Some(serde_json::Value::Array(elems)) => elems,
        Some(serde_json::Value::Null) | None => return Vec::new(),
        Some(other) => {
            tracing::warn!("stored `{column}` is {other} rather than an array; ignoring it");
            return Vec::new();
        }
    };

    let mut out = Vec::with_capacity(json.len());
    for (i, elem) in json.into_iter().enumerate() {
        match serde_json::from_value(elem) {
            Ok(decoded) => out.push(decoded),
            Err(e) => tracing::warn!("dropping unreadable `{column}[{i}]`: {e}"),
        }
    }
    out
}

/// Decode an item's `extra` bag.
///
/// Its values are already `serde_json::Value`, so no individual entry can fail
/// to decode; only a column that is not an object at all can, and that is worth
/// a line in the log rather than a silent empty map.
fn decode_extra(v: Value) -> BTreeMap<String, serde_json::Value> {
    match value_to_json(v) {
        Some(serde_json::Value::Object(map)) => map.into_iter().collect(),
        Some(serde_json::Value::Null) | None => BTreeMap::new(),
        Some(other) => {
            tracing::warn!("stored `item.extra` is {other} rather than an object; ignoring it");
            BTreeMap::new()
        }
    }
}

/// Per-source plugin config, stored as an object of TOML values.
fn value_to_config_map(v: Value) -> std::collections::BTreeMap<String, toml::Value> {
    let Some(serde_json::Value::Object(map)) = value_to_json(v) else {
        return Default::default();
    };
    map.into_iter()
        .filter_map(|(k, v)| json_to_toml(&v).map(|t| (k, t)))
        .collect()
}

pub fn config_map_to_json(
    map: &std::collections::BTreeMap<String, toml::Value>,
) -> serde_json::Value {
    serde_json::Value::Object(
        map.iter()
            .filter_map(|(k, v)| toml_to_json(v).map(|j| (k.clone(), j)))
            .collect(),
    )
}

pub fn json_to_toml(v: &serde_json::Value) -> Option<toml::Value> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(toml::Value::Boolean(*b)),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(toml::Value::Integer)
            .or_else(|| n.as_f64().map(toml::Value::Float)),
        serde_json::Value::String(s) => Some(toml::Value::String(s.clone())),
        serde_json::Value::Array(a) => Some(toml::Value::Array(
            a.iter().filter_map(json_to_toml).collect(),
        )),
        serde_json::Value::Object(o) => Some(toml::Value::Table(
            o.iter()
                .filter_map(|(k, v)| json_to_toml(v).map(|t| (k.clone(), t)))
                .collect(),
        )),
    }
}

pub fn toml_to_json(v: &toml::Value) -> Option<serde_json::Value> {
    match v {
        toml::Value::String(s) => Some(serde_json::Value::String(s.clone())),
        toml::Value::Integer(i) => Some(serde_json::Value::from(*i)),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f).map(serde_json::Value::Number),
        toml::Value::Boolean(b) => Some(serde_json::Value::Bool(*b)),
        toml::Value::Datetime(d) => Some(serde_json::Value::String(d.to_string())),
        toml::Value::Array(a) => Some(serde_json::Value::Array(
            a.iter().filter_map(toml_to_json).collect(),
        )),
        toml::Value::Table(t) => Some(serde_json::Value::Object(
            t.iter()
                .filter_map(|(k, v)| toml_to_json(v).map(|j| (k.clone(), j)))
                .collect(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keys_round_trip_without_the_table_prefix() {
        let id = record(table::SOURCE, "abc123");
        assert_eq!(key_of(&id), "abc123");
        assert_eq!(id.table.as_str(), "source");
    }

    #[test]
    fn toml_and_json_round_trip_for_plugin_config() {
        let original: toml::Value = toml::from_str(
            r#"
            selector = "article.post"
            depth = 3
            follow = true
            ratio = 0.5
            tags = ["a", "b"]
            [nested]
            key = "value"
            "#,
        )
        .unwrap();

        let json = toml_to_json(&original).unwrap();
        let back = json_to_toml(&json).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn json_null_has_no_toml_equivalent_and_is_dropped() {
        assert_eq!(json_to_toml(&serde_json::Value::Null), None);
    }

    #[test]
    fn status_strings_round_trip() {
        for s in [
            SourceStatus::New,
            SourceStatus::Ok,
            SourceStatus::Error,
            SourceStatus::Backoff,
            SourceStatus::Disabled,
        ] {
            assert_eq!(parse_status(status_str(s)), s);
        }
    }

    #[test]
    fn trigger_and_run_status_strings_round_trip() {
        for t in [
            Trigger::Schedule,
            Trigger::Manual,
            Trigger::Scan,
            Trigger::Startup,
        ] {
            assert_eq!(parse_trigger(trigger_str(t)), t);
        }
        for s in [
            RunStatus::Running,
            RunStatus::Ok,
            RunStatus::Unchanged,
            RunStatus::Failed,
            RunStatus::Skipped,
        ] {
            assert_eq!(parse_run_status(run_status_str(s)), s);
        }
    }

    #[test]
    fn an_unrecognised_stored_status_falls_back_rather_than_failing() {
        // Forward compatibility: a newer rssa may have written a status this
        // build does not know.
        assert_eq!(parse_status("teleported"), SourceStatus::New);
        assert_eq!(parse_run_status("teleported"), RunStatus::Running);
    }
}
