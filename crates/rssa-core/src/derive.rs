//! What the store knows about an object without the type saying so.
//!
//! A type declares nothing about storage — a property is a name, a kind and
//! a few words — so anything the store, a listing or a search needs to know
//! about every object alike has to come from a **rule** that holds for any
//! type, declared today or tomorrow. There are five, and this is the only
//! place they are written:
//!
//! | Derived | Rule |
//! |---|---|
//! | `name` | the value of the type's first property — its identity |
//! | `text` | every string and text value, in declared order |
//! | `summary` | the first prose (`text`-kind) property that is not the identity |
//! | `url` | the first url-kind property |
//! | `published_at` | the first datetime-kind property |
//!
//! None of them names a property. `article.title` is the name because it is
//! declared first, not because it is called `title`; a `story.headline`
//! declared first is the name just the same.

use crate::classify::text_of;
use crate::entity::{Catalog, PropertyKind, PropertyValue};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Derived {
    pub name: String,
    pub text: String,
    pub summary: Option<String>,
    pub url: String,
    pub published_at: Option<DateTime<Utc>>,
}

/// Apply the rules to one object's properties.
pub fn derive(
    catalog: &Catalog,
    kind: &str,
    properties: &BTreeMap<String, PropertyValue>,
) -> Derived {
    let mut out = Derived {
        text: text_of(catalog, kind, properties),
        ..Default::default()
    };
    let Some(def) = catalog.get_type(kind) else {
        return out;
    };
    let text = |name: &str| match properties.get(name) {
        Some(PropertyValue::Text(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    };
    let identity = def.identity().map(|p| p.name.clone());
    if let Some(id) = &identity {
        out.name = text(id).unwrap_or_default();
    }
    let mut ordered: Vec<_> = def.properties.iter().collect();
    ordered.sort_by_key(|p| p.order);
    for p in ordered {
        match p.kind {
            PropertyKind::Url if out.url.is_empty() => {
                if let Some(u) = text(&p.name) {
                    out.url = u;
                }
            }
            PropertyKind::Datetime if out.published_at.is_none() => {
                out.published_at = text(&p.name)
                    .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                    .map(|d| d.with_timezone(&Utc));
            }
            PropertyKind::Text if out.summary.is_none() && identity.as_deref() != Some(&p.name) => {
                out.summary = text(&p.name);
            }
            _ => {}
        }
    }
    out
}

/// The same rules over an item's raw fields, as a downloader hands them
/// over: JSON values under the type's property names.
pub fn derive_fields(
    catalog: &Catalog,
    kind: &str,
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Derived {
    let properties: BTreeMap<String, PropertyValue> = fields
        .iter()
        .filter_map(|(k, v)| {
            serde_json::from_value::<PropertyValue>(v.clone())
                .ok()
                .map(|p| (k.clone(), p))
        })
        .collect();
    derive(catalog, kind, &properties)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::default_catalog;

    fn text(s: &str) -> PropertyValue {
        PropertyValue::Text(s.into())
    }

    #[test]
    fn the_rules_read_the_default_article_without_naming_anything() {
        let catalog = default_catalog();
        let props = BTreeMap::from([
            ("title".to_string(), text("Rates rise")),
            ("url".to_string(), text("https://example.com/a")),
            ("summary".to_string(), text("Central bank moves.")),
            ("published_at".to_string(), text("2026-09-10T10:00:00Z")),
        ]);
        let d = derive(&catalog, "article", &props);
        assert_eq!(d.name, "Rates rise");
        assert_eq!(d.url, "https://example.com/a");
        assert_eq!(d.summary.as_deref(), Some("Central bank moves."));
        assert_eq!(
            d.published_at.map(|t| t.to_rfc3339()),
            Some("2026-09-10T10:00:00+00:00".into())
        );
        assert!(d.text.contains("Rates rise") && d.text.contains("Central bank"));
    }

    #[test]
    fn the_identity_is_never_its_own_summary() {
        // A person's first property is prose-free, but a type whose first
        // property is `text`-kind must not report its name as its summary.
        let catalog = default_catalog();
        let props = BTreeMap::from([("title".to_string(), text("Only a title"))]);
        let d = derive(&catalog, "article", &props);
        assert_eq!(d.name, "Only a title");
        assert_eq!(d.summary, None);
    }
}
