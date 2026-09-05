//! The JSON API downloader: a generic HTTP endpoint returning JSON.
//!
//! The `API News` node of the Downloaders lane. A field mapping in the config
//! says where the items are and which key holds each field, so a NewsAPI-style
//! endpoint needs no code — only TOML.
//!
//! ```toml
//! [downloaders.jsonapi]
//! enabled = true
//! items_path = "articles"
//!
//! [downloaders.jsonapi.fields]
//! title     = "headline.main"
//! url       = "web_url"
//! published = "pub_date"
//! ```

use async_trait::async_trait;
use rssa_core::model::RawItem;
use rssa_core::plugin::*;
use rssa_core::{Error, Result};
use serde::Deserialize;

pub const NAME: &str = "jsonapi";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Downloader,
    version: env!("CARGO_PKG_VERSION"),
    description: "Reads items from a JSON HTTP endpoint using a configurable field mapping",
};

/// `[downloaders.jsonapi]` options.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JsonApiOptions {
    /// Dotted path to the array of items. Empty means the body is the array.
    pub items_path: String,
    pub fields: FieldMap,
    /// Extra request headers, sent on every fetch. This is where an API key
    /// goes — `Authorization`, `X-Api-Key`, whatever the endpoint wants.
    pub headers: std::collections::BTreeMap<String, String>,
    pub max_items: usize,
}

impl Default for JsonApiOptions {
    fn default() -> Self {
        Self {
            items_path: String::new(),
            fields: FieldMap::default(),
            headers: Default::default(),
            max_items: 500,
        }
    }
}

/// Which key in each JSON object holds which item field. Dotted paths descend
/// into nested objects.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FieldMap {
    pub id: String,
    pub title: String,
    pub url: String,
    pub summary: String,
    pub content: String,
    pub author: String,
    pub published: String,
    pub categories: String,
}

impl Default for FieldMap {
    fn default() -> Self {
        Self {
            id: "id".into(),
            title: "title".into(),
            url: "url".into(),
            summary: "description".into(),
            content: "content".into(),
            author: "author".into(),
            published: "publishedAt".into(),
            categories: "categories".into(),
        }
    }
}

pub struct JsonApiDownloader {
    options: JsonApiOptions,
}

impl JsonApiDownloader {
    pub fn new(options: JsonApiOptions) -> Self {
        Self { options }
    }

    /// Map a parsed JSON body to raw items. Separated from the fetch so it can
    /// be tested against fixture payloads.
    pub fn map_body(&self, body: &serde_json::Value) -> Result<Vec<RawItem>> {
        let array = if self.options.items_path.is_empty() {
            body
        } else {
            dig(body, &self.options.items_path).ok_or_else(|| {
                Error::plugin(
                    NAME,
                    anyhow::anyhow!("no `{}` in the response body", self.options.items_path),
                )
            })?
        };

        let array = array.as_array().ok_or_else(|| {
            Error::plugin(
                NAME,
                anyhow::anyhow!(
                    "`{}` is not an array",
                    if self.options.items_path.is_empty() {
                        "the response body"
                    } else {
                        &self.options.items_path
                    }
                ),
            )
        })?;

        let f = &self.options.fields;
        Ok(array
            .iter()
            .take(self.options.max_items)
            .map(|entry| RawItem {
                url: string_at(entry, &f.url),
                guid: string_at(entry, &f.id),
                title: string_at(entry, &f.title),
                summary: string_at(entry, &f.summary),
                content: string_at(entry, &f.content),
                author: string_at(entry, &f.author),
                published: string_at(entry, &f.published).and_then(|s| parse_date(&s)),
                updated: None,
                categories: dig(entry, &f.categories)
                    .and_then(|v| v.as_array().cloned())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
                media: Vec::new(),
                extra: Default::default(),
            })
            .collect())
    }
}

#[async_trait]
impl Downloader for JsonApiDownloader {
    async fn fetch(&self, ctx: &FetchCtx, target: &Target<'_>) -> Result<Fetched> {
        let request = HttpRequest {
            etag: target.source.etag.clone(),
            last_modified: target.source.last_modified.clone(),
            accept: Some("application/json".into()),
            headers: self.options.headers.clone(),
        };

        let response = ctx.http.get(target.url, request).await?;
        if response.is_not_modified() {
            return Ok(Fetched::not_modified());
        }

        // `text()`, not `from_slice`: it is the one place that honours the
        // charset the server declared, and this was the only body read in the
        // crate that went around it. A non-UTF-8 endpoint failed here as
        // "invalid JSON", which is not what is wrong with it.
        let body: serde_json::Value = serde_json::from_str(&response.text()).map_err(|e| {
            Error::plugin(NAME, anyhow::anyhow!("{}: invalid JSON: {e}", target.url))
        })?;

        Ok(Fetched {
            items: self.map_body(&body)?,
            discovered: Vec::new(),
            cache: CacheHints {
                etag: response.etag.clone(),
                last_modified: response.last_modified.clone(),
            },
            not_modified: false,
            title: None,
        })
    }
}

/// Follow a dotted path into a JSON value.
fn dig<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    if path.is_empty() {
        return Some(value);
    }
    let mut current = value;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

fn string_at(value: &serde_json::Value, path: &str) -> Option<String> {
    match dig(value, path)? {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Accept the date formats APIs actually emit.
fn parse_date(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(s) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(naive.and_utc());
        }
        if let Ok(date) = chrono::NaiveDate::parse_from_str(s, fmt) {
            return Some(date.and_hms_opt(0, 0, 0)?.and_utc());
        }
    }
    None
}

pub struct JsonApiFactory;

impl DownloaderFactory for JsonApiFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Downloader>> {
        Ok(std::sync::Arc::new(JsonApiDownloader::new(cfg.get()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_paths_descend_into_nested_objects() {
        let v = serde_json::json!({"a": {"b": {"c": "deep"}}});
        assert_eq!(string_at(&v, "a.b.c"), Some("deep".into()));
        assert_eq!(string_at(&v, "a.b.missing"), None);
    }

    #[test]
    fn a_newsapi_shaped_payload_maps_to_items() {
        let downloader = JsonApiDownloader::new(JsonApiOptions {
            items_path: "articles".into(),
            ..Default::default()
        });
        let body = serde_json::json!({
            "articles": [
                {
                    "id": "1",
                    "title": "First",
                    "url": "https://example.com/1",
                    "description": "A summary",
                    "author": "Ada",
                    "publishedAt": "2026-09-04T10:00:00Z"
                },
                { "title": "Second", "url": "https://example.com/2" }
            ]
        });

        let items = downloader.map_body(&body).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title.as_deref(), Some("First"));
        assert_eq!(items[0].author.as_deref(), Some("Ada"));
        assert!(items[0].published.is_some());
        // Absent fields are absent, not empty strings.
        assert_eq!(items[1].author, None);
        assert_eq!(items[1].published, None);
    }

    #[test]
    fn a_bare_array_body_needs_no_items_path() {
        let downloader = JsonApiDownloader::new(JsonApiOptions::default());
        let body = serde_json::json!([{ "title": "Only", "url": "https://example.com/1" }]);
        let items = downloader.map_body(&body).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("Only"));
    }

    #[test]
    fn a_missing_items_path_is_a_clear_error() {
        let downloader = JsonApiDownloader::new(JsonApiOptions {
            items_path: "results".into(),
            ..Default::default()
        });
        let err = downloader
            .map_body(&serde_json::json!({"articles": []}))
            .unwrap_err();
        assert!(err.to_string().contains("results"), "{err}");
    }

    #[test]
    fn the_field_mapping_is_configurable() {
        let downloader = JsonApiDownloader::new(JsonApiOptions {
            items_path: "docs".into(),
            fields: FieldMap {
                title: "headline.main".into(),
                url: "web_url".into(),
                published: "pub_date".into(),
                ..Default::default()
            },
            ..Default::default()
        });
        let body = serde_json::json!({
            "docs": [{
                "headline": {"main": "Mapped title"},
                "web_url": "https://example.com/x",
                "pub_date": "2026-09-04T10:00:00Z"
            }]
        });
        let items = downloader.map_body(&body).unwrap();
        assert_eq!(items[0].title.as_deref(), Some("Mapped title"));
        assert_eq!(items[0].url.as_deref(), Some("https://example.com/x"));
    }

    #[test]
    fn common_api_date_formats_parse() {
        assert!(parse_date("2026-09-04T10:00:00Z").is_some());
        assert!(parse_date("2026-09-04T10:00:00+02:00").is_some());
        assert!(parse_date("Fri, 04 Sep 2026 10:00:00 GMT").is_some());
        assert!(parse_date("2026-09-04 10:00:00").is_some());
        assert!(parse_date("2026-09-04").is_some());
        assert!(parse_date("last tuesday").is_none());
    }
}
