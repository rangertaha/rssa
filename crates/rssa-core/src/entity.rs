//! The entity catalog: what rssa extracts, and what may connect to what.
//!
//! # What this is
//!
//! A [`Catalog`] is an immutable snapshot of every declared entity type and
//! relationship type. It answers three questions, and nothing else in the
//! codebase is allowed to answer them:
//!
//! - Is `kind` a type that exists?
//! - Is `property` one this type declares, and is this value the right shape?
//! - May an edge of this kind run from that type to this one?
//!
//! # Why it is loaded, not compiled
//!
//! Types live in the database (`entity_type`, `property`, `relation_type`), so
//! an AI agent can declare one over the API with the same idiom it uses to
//! write the extraction rules that fill it. The catalog is read once at startup
//! and again whenever a type is written, so the extraction path never queries
//! the type tables per item.
//!
//! # Why nothing constructs an object directly
//!
//! [`TypedObject`] and [`ValidEdge`] have exactly one constructor each —
//! [`Catalog::object`] and [`Catalog::edge`] — and the store's insert functions
//! take nothing else. That makes "an object carrying a property its type never
//! declared" and "an edge between types the relationship forbids" *unable to be
//! written down*, rather than rules somebody has to remember at each call site.
//! It is the same move as `FetchableUrl` in [`crate::model`], and for the same
//! reason: that guarantee had previously been a convention, and the convention
//! was broken four times.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The shape of a property's value.
///
/// A closed set on purpose. Every variant has to be something the extractor can
/// coerce a matched string into and the store can round-trip, so "any JSON"
/// is not on the menu — that is what an object's untyped `extra` is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyKind {
    /// A short single-line value: a name, a byline, a language tag.
    String,
    /// Prose, possibly long, possibly containing markup.
    Text,
    Int,
    Float,
    Bool,
    Datetime,
    Url,
}

impl PropertyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Text => "text",
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::Datetime => "datetime",
            Self::Url => "url",
        }
    }

    /// Parse the string form stored in `property.kind`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "string" => Self::String,
            "text" => Self::Text,
            "int" => Self::Int,
            "float" => Self::Float,
            "bool" => Self::Bool,
            "datetime" => Self::Datetime,
            "url" => Self::Url,
            _ => return None,
        })
    }
}

/// One of the object table's indexed storage columns.
///
/// A property may bind to one of these, and is then queryable and searchable;
/// an unbound property lives in the row's flexible `properties` object and is
/// not indexed. `person.full_name` binding to [`Column::Title`] is what lets a
/// new type be searchable through the *existing* full-text index with no new
/// `DEFINE`.
///
/// This enum is closed, and that is the point. The set of columns is fixed by
/// the migration that defines `object`; a type chooses among them and can never
/// create one, so adding a type is never a schema change. A binding naming a
/// column with no `DEFINE FIELD` would be dropped in silence by a SCHEMAFULL
/// table — the defect that already cost `source.weight` — so this list and the
/// migration are checked against each other by a guard test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Column {
    Title,
    Summary,
    Content,
    Author,
    Url,
    Lang,
    PublishedAt,
    Categories,
}

impl Column {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Summary => "summary",
            Self::Content => "content",
            Self::Author => "author",
            Self::Url => "url",
            Self::Lang => "lang",
            Self::PublishedAt => "published_at",
            Self::Categories => "categories",
        }
    }

    /// Parse the string form stored in `property.column`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "title" => Self::Title,
            "summary" => Self::Summary,
            "content" => Self::Content,
            "author" => Self::Author,
            "url" => Self::Url,
            "lang" => Self::Lang,
            "published_at" => Self::PublishedAt,
            "categories" => Self::Categories,
            _ => return None,
        })
    }

    /// Every column, for the guard test that checks this list against the
    /// migration. Kept next to the variants so a new one cannot be added
    /// without it appearing here.
    pub const ALL: &'static [Column] = &[
        Self::Title,
        Self::Summary,
        Self::Content,
        Self::Author,
        Self::Url,
        Self::Lang,
        Self::PublishedAt,
        Self::Categories,
    ];
}

/// One declared property of a type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropertyDef {
    pub name: String,
    pub kind: PropertyKind,
    /// An object of this type without this property is incomplete, and the
    /// catalog can say so without anyone reporting it.
    #[serde(default)]
    pub required: bool,
    /// The property holds a list rather than one value.
    #[serde(default)]
    pub many: bool,
    /// Which indexed column this lands in, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<Column>,
}

/// A declared kind of thing rssa extracts.
///
/// Properties are held in declaration order, not sorted by name: the order is
/// what the rules pane lists, what an object renders as, and what `identity`
/// composes in. A `BTreeMap` here would have made all three arbitrary and the
/// mistake would have looked like it worked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypeDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Property names composing this type's key, in order. Empty means the
    /// creator supplies a key itself.
    #[serde(default)]
    pub identity: Vec<String>,
    pub properties: Vec<PropertyDef>,
}

impl TypeDef {
    pub fn property(&self, name: &str) -> Option<&PropertyDef> {
        self.properties.iter().find(|p| p.name == name)
    }

    /// The names this type declares, for an error message that tells the author
    /// what they could have written instead.
    pub fn property_names(&self) -> Vec<&str> {
        self.properties.iter().map(|p| p.name.as_str()).collect()
    }
}

/// A declared kind of edge, and what it may connect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Type names this edge may start at. Empty means none — a relationship
    /// with no endpoints connects nothing, which `validate` refuses.
    pub from_types: Vec<String>,
    pub to_types: Vec<String>,
    /// Relationships carry properties too, declared exactly as a type's are.
    #[serde(default)]
    pub properties: Vec<PropertyDef>,
}

impl RelationDef {
    pub fn property(&self, name: &str) -> Option<&PropertyDef> {
        self.properties.iter().find(|p| p.name == name)
    }
}

/// An immutable snapshot of every declared type and relationship.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    types: Vec<TypeDef>,
    relations: Vec<RelationDef>,
}

/// What a catalog refuses, and why.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CatalogError {
    #[error("`{0}` is not a declared type. Declared: {1}")]
    NoSuchType(String, String),

    #[error("`{property}` is not a property of `{type_name}`. Declared: {declared}")]
    NoSuchProperty {
        type_name: String,
        property: String,
        declared: String,
    },

    #[error("`{0}` is not a declared relationship. Declared: {1}")]
    NoSuchRelation(String, String),

    #[error(
        "`{relation}` cannot run from `{from}` to `{to}`. \
         It is declared from [{from_types}] to [{to_types}]"
    )]
    EndpointsRefused {
        relation: String,
        from: String,
        to: String,
        from_types: String,
        to_types: String,
    },

    #[error("`{type_name}` requires `{property}`, which was not extracted")]
    MissingRequired { type_name: String, property: String },

    #[error("`{owner}.{property}` is a {kind}, and `{value}` is not one")]
    WrongKind {
        owner: String,
        property: String,
        kind: &'static str,
        value: String,
    },

    #[error("the catalog is not usable: {0}")]
    Invalid(String),
}

/// A value that has been checked against the property that holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PropertyValue {
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<PropertyValue>),
}

/// An object whose properties have been checked against its type.
///
/// The only way to make one is [`Catalog::object`], and the store's insert takes
/// nothing else — so an object carrying an undeclared property cannot reach the
/// database, rather than being a check somebody has to remember.
#[derive(Debug, Clone, PartialEq)]
pub struct TypedObject {
    kind: String,
    properties: BTreeMap<String, PropertyValue>,
}

impl TypedObject {
    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn properties(&self) -> &BTreeMap<String, PropertyValue> {
        &self.properties
    }
}

/// An edge whose endpoints have been checked against the relationship.
///
/// Sole constructor [`Catalog::edge`]; see [`TypedObject`] for why.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidEdge {
    kind: String,
    from_kind: String,
    to_kind: String,
    properties: BTreeMap<String, PropertyValue>,
}

impl ValidEdge {
    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn from_kind(&self) -> &str {
        &self.from_kind
    }

    pub fn to_kind(&self) -> &str {
        &self.to_kind
    }

    pub fn properties(&self) -> &BTreeMap<String, PropertyValue> {
        &self.properties
    }
}

impl Catalog {
    pub fn new(types: Vec<TypeDef>, relations: Vec<RelationDef>) -> Self {
        Self { types, relations }
    }

    pub fn types(&self) -> &[TypeDef] {
        &self.types
    }

    pub fn relations(&self) -> &[RelationDef] {
        &self.relations
    }

    pub fn get_type(&self, name: &str) -> Option<&TypeDef> {
        self.types.iter().find(|t| t.name == name)
    }

    pub fn relation(&self, name: &str) -> Option<&RelationDef> {
        self.relations.iter().find(|r| r.name == name)
    }

    fn type_names(&self) -> String {
        self.types
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Check that the catalog as a whole hangs together.
    ///
    /// Run on load and on every type write, so a relationship pointing at a
    /// type that does not exist is a `400` at authoring time rather than a
    /// catalog that half works.
    pub fn validate(&self) -> Result<(), CatalogError> {
        let mut seen = std::collections::BTreeSet::new();
        for t in &self.types {
            if !seen.insert(&t.name) {
                return Err(CatalogError::Invalid(format!(
                    "`{}` is declared twice",
                    t.name
                )));
            }

            let mut names = std::collections::BTreeSet::new();
            let mut bound = std::collections::BTreeSet::new();
            for p in &t.properties {
                if !names.insert(&p.name) {
                    return Err(CatalogError::Invalid(format!(
                        "`{}` declares `{}` twice",
                        t.name, p.name
                    )));
                }
                // Two properties in one column would overwrite each other on
                // write, and the loser would read back as the winner's value.
                if let Some(c) = p.column {
                    if !bound.insert(c) {
                        return Err(CatalogError::Invalid(format!(
                            "`{}` binds two properties to the `{}` column",
                            t.name,
                            c.as_str()
                        )));
                    }
                }
            }

            for key in &t.identity {
                if t.property(key).is_none() {
                    return Err(CatalogError::Invalid(format!(
                        "`{}` composes its identity from `{key}`, which it does not declare",
                        t.name
                    )));
                }
            }
        }

        for r in &self.relations {
            if r.from_types.is_empty() || r.to_types.is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "`{}` has no endpoints on one side, so it connects nothing",
                    r.name
                )));
            }
            for name in r.from_types.iter().chain(&r.to_types) {
                if self.get_type(name).is_none() {
                    return Err(CatalogError::Invalid(format!(
                        "`{}` names the type `{name}`, which is not declared",
                        r.name
                    )));
                }
            }
            // A relationship has no column spine to bind to — `link` stores its
            // properties in a flexible object — so a bound one would be dropped
            // in silence.
            if let Some(p) = r.properties.iter().find(|p| p.column.is_some()) {
                return Err(CatalogError::Invalid(format!(
                    "`{}.{}` binds to a column, but only an entity type has columns",
                    r.name, p.name
                )));
            }
        }

        Ok(())
    }

    /// Build an object of `kind`, checking every property against the type.
    pub fn object(
        &self,
        kind: &str,
        properties: BTreeMap<String, PropertyValue>,
    ) -> Result<TypedObject, CatalogError> {
        let def = self
            .get_type(kind)
            .ok_or_else(|| CatalogError::NoSuchType(kind.into(), self.type_names()))?;

        for (name, value) in &properties {
            let Some(p) = def.property(name) else {
                return Err(CatalogError::NoSuchProperty {
                    type_name: kind.into(),
                    property: name.clone(),
                    declared: def.property_names().join(", "),
                });
            };
            check(kind, p, value)?;
        }

        for p in def.properties.iter().filter(|p| p.required) {
            if !properties.contains_key(&p.name) {
                return Err(CatalogError::MissingRequired {
                    type_name: kind.into(),
                    property: p.name.clone(),
                });
            }
        }

        Ok(TypedObject {
            kind: kind.to_string(),
            properties,
        })
    }

    /// Build an edge, checking that the relationship permits these endpoints.
    pub fn edge(
        &self,
        kind: &str,
        from_kind: &str,
        to_kind: &str,
        properties: BTreeMap<String, PropertyValue>,
    ) -> Result<ValidEdge, CatalogError> {
        let def = self.relation(kind).ok_or_else(|| {
            let declared = self
                .relations
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            CatalogError::NoSuchRelation(kind.into(), declared)
        })?;

        let permitted = def.from_types.iter().any(|t| t == from_kind)
            && def.to_types.iter().any(|t| t == to_kind);
        if !permitted {
            return Err(CatalogError::EndpointsRefused {
                relation: kind.into(),
                from: from_kind.into(),
                to: to_kind.into(),
                from_types: def.from_types.join(", "),
                to_types: def.to_types.join(", "),
            });
        }

        for (name, value) in &properties {
            let Some(p) = def.property(name) else {
                return Err(CatalogError::NoSuchProperty {
                    type_name: kind.into(),
                    property: name.clone(),
                    declared: def
                        .properties
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            };
            check(kind, p, value)?;
        }

        Ok(ValidEdge {
            kind: kind.to_string(),
            from_kind: from_kind.to_string(),
            to_kind: to_kind.to_string(),
            properties,
        })
    }
}

/// Is this value the shape the property declares?
fn check(owner: &str, p: &PropertyDef, value: &PropertyValue) -> Result<(), CatalogError> {
    let wrong = |value: &PropertyValue| CatalogError::WrongKind {
        owner: owner.into(),
        property: p.name.clone(),
        kind: p.kind.as_str(),
        value: format!("{value:?}"),
    };

    if let PropertyValue::List(items) = value {
        if !p.many {
            return Err(wrong(value));
        }
        // Each element is checked as a SCALAR. Recursing with the same
        // `PropertyDef` was wrong: the inner call saw `many` again and refused
        // exactly the elements it was there to validate, so no list property
        // could ever be built.
        return items.iter().try_for_each(|item| {
            if matches!(item, PropertyValue::List(_)) {
                // A list of lists is not a shape any extractor produces.
                return Err(wrong(item));
            }
            scalar_matches(p.kind, item)
                .then_some(())
                .ok_or_else(|| wrong(item))
        });
    }

    if p.many {
        return Err(wrong(value));
    }

    scalar_matches(p.kind, value)
        .then_some(())
        .ok_or_else(|| wrong(value))
}

/// Does one scalar match a declared kind?
///
/// Split out so a list property and a single one ask the same question, which
/// is the bug the split exists to prevent.
fn scalar_matches(kind: PropertyKind, value: &PropertyValue) -> bool {
    match kind {
        PropertyKind::String | PropertyKind::Text | PropertyKind::Url | PropertyKind::Datetime => {
            matches!(value, PropertyValue::Text(_))
        }
        PropertyKind::Int => matches!(value, PropertyValue::Int(_)),
        PropertyKind::Float => matches!(value, PropertyValue::Float(_) | PropertyValue::Int(_)),
        PropertyKind::Bool => matches!(value, PropertyValue::Bool(_)),
    }
}

/// The catalog rssa ships with, seeded on first run.
///
/// Defined here in Rust rather than as `CREATE` statements in a migration, on
/// purpose. A seed written in SQL is checked by nothing: a misspelled column
/// binding or a relationship naming a type that does not exist would ship, and
/// the first sign of it would be a property that never fills. Built here, it
/// goes through [`Catalog::validate`] like any other catalog, and a guard test
/// asserts every `column` it names is a real [`Column`].
///
/// Four types, because they are what a news crawler actually finds. `article`
/// is what rules build from a page; the other three are what a later stage will
/// pull out of an article's text.
pub fn default_catalog() -> Catalog {
    fn prop(name: &str, kind: PropertyKind, column: Option<Column>) -> PropertyDef {
        PropertyDef {
            name: name.into(),
            kind,
            required: false,
            many: false,
            column,
        }
    }
    fn required(name: &str, kind: PropertyKind, column: Option<Column>) -> PropertyDef {
        PropertyDef {
            required: true,
            ..prop(name, kind, column)
        }
    }
    use Column as C;
    use PropertyKind as K;

    let types = vec![
        TypeDef {
            name: "article".into(),
            label: Some("Article".into()),
            description: Some("A news story — what a crawl of a news site produces.".into()),
            // An article's key is a content fingerprint rather than a
            // composition of properties: the rules for it (guid scoping, URL
            // normalisation) are more than "concatenate these".
            identity: vec![],
            properties: vec![
                required("title", K::Text, Some(C::Title)),
                required("url", K::Url, Some(C::Url)),
                prop("summary", K::Text, Some(C::Summary)),
                prop("content", K::Text, Some(C::Content)),
                prop("author", K::String, Some(C::Author)),
                prop("lang", K::String, Some(C::Lang)),
                prop("published_at", K::Datetime, Some(C::PublishedAt)),
                // When the publisher last changed the story. Unbound: nothing
                // sorts or filters on it, so it does not need a column, but it
                // is declared because it is emitted far more widely than that
                // suggests — `dateModified` on 38% of a sample of the shipped
                // feeds and `article:modified_time` on 29%, ahead of
                // `twitter:title` and well ahead of `article:published_time`.
                // A developing story that is rewritten through the day says so
                // here and nowhere else.
                prop("modified_at", K::Datetime, None),
                // The article's lead image. The single most reliably emitted
                // thing on the web after the title — `og:image` on 67% of that
                // same sample — because it is what a shared link renders as.
                prop("image", K::Url, None),
                // The site's mark, as the page declares it. A property of the
                // publisher rather than the story, and stored per object
                // because that is where a rule can reach today — rules attach
                // to a URI, and there is no domain-level extraction yet.
                // Collected anyway, because the icon is what a reader
                // identifies a source by and nothing else in the pipeline
                // picks it up.
                prop("icon", K::Url, None),
                // The publisher's own identifier for the entry. Unbound — it is
                // never searched, only compared — but declared, because the
                // fingerprint scopes on it and a property nothing declares is a
                // property `Catalog::object` refuses.
                prop("guid", K::String, None),
                PropertyDef {
                    many: true,
                    ..prop("categories", K::String, Some(C::Categories))
                },
            ],
        },
        TypeDef {
            name: "person".into(),
            label: Some("Person".into()),
            description: Some("A named individual — most often an article's author.".into()),
            identity: vec!["full_name".into()],
            properties: vec![
                required("full_name", K::String, Some(C::Title)),
                // The biography is the point of this type, not decoration: a
                // name embeds to noise, and a bio is what makes two people from
                // two sites comparable.
                prop("bio", K::Text, Some(C::Summary)),
                prop("role", K::String, None),
                prop("homepage", K::Url, Some(C::Url)),
            ],
        },
        TypeDef {
            name: "organization".into(),
            label: Some("Organization".into()),
            description: Some("A company, agency, publisher or other named body.".into()),
            identity: vec!["name".into()],
            properties: vec![
                required("name", K::String, Some(C::Title)),
                prop("kind", K::String, None),
                prop("homepage", K::Url, Some(C::Url)),
            ],
        },
        TypeDef {
            name: "place".into(),
            label: Some("Place".into()),
            description: Some("A location an article is about or datelined from.".into()),
            // Name alone is not an identity for a place: there is a Springfield
            // in most countries.
            identity: vec!["name".into(), "country".into()],
            properties: vec![
                required("name", K::String, Some(C::Title)),
                prop("country", K::String, None),
            ],
        },
    ];

    let relations = vec![
        RelationDef {
            name: "mentions".into(),
            label: Some("mentions".into()),
            from_types: vec!["article".into()],
            to_types: vec!["person".into(), "organization".into(), "place".into()],
            properties: vec![prop("confidence", K::Float, None)],
        },
        RelationDef {
            name: "authored_by".into(),
            label: Some("authored by".into()),
            from_types: vec!["article".into()],
            to_types: vec!["person".into()],
            properties: vec![],
        },
        RelationDef {
            name: "published_by".into(),
            label: Some("published by".into()),
            from_types: vec!["article".into()],
            to_types: vec!["organization".into()],
            properties: vec![],
        },
        RelationDef {
            name: "works_for".into(),
            label: Some("works for".into()),
            from_types: vec!["person".into()],
            to_types: vec!["organization".into()],
            properties: vec![prop("title", K::String, None)],
        },
        // Sameness is an edge, never a merge. Two extractions of one author stay
        // two objects; this claims they are one, says how confident that claim
        // is and who made it, and can be deleted without unpicking anything.
        RelationDef {
            name: "same_as".into(),
            label: Some("same as".into()),
            from_types: vec!["person".into(), "organization".into(), "place".into()],
            to_types: vec!["person".into(), "organization".into(), "place".into()],
            properties: vec![
                prop("confidence", K::Float, None),
                prop("asserted_by", K::String, None),
                prop("method", K::String, None),
            ],
        },
    ];

    Catalog::new(types, relations)
}
