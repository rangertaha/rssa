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

/// A property declared ONCE and used by several types.
///
/// `organization.name` and `place.name` are the same declaration written twice
/// today — same name, same kind, same column — and nothing says so. Two copies
/// of a definition are two things to keep in step, and the one that drifts is
/// always the second: a `name` bound to `title` on one type and to nothing on
/// another reads identically in a diff and behaves completely differently,
/// because only one of them is searchable.
///
/// # What is shared and what is not
///
/// Shared: **`kind` and `column`** — the things that MUST agree. Two types
/// binding one name to different columns is precisely the drift this exists to
/// prevent, so those live here and a use cannot override them.
///
/// Per use: **`required` and `many`** — the things that legitimately differ. An
/// article must have a name; a place may not know its own. That is not drift,
/// it is two types with different obligations about the same idea.
///
/// This is Foundry's *shared property*, and it is also the answer to why
/// `person.full_name` binding to a column called `title` reads badly: with one
/// shared `name` there is no second declaration to disagree with the first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharedPropertyDef {
    pub name: String,
    pub kind: PropertyKind,
    /// The indexed column every user of this property lands in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<Column>,
    /// What it means, for whoever is deciding whether their type wants it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One declared property of a type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropertyDef {
    /// Declaration order. Load-bearing rather than cosmetic: it is the order a
    /// form lists fields in, the order an object renders, and the order
    /// `identity` composes in.
    #[serde(default)]
    pub order: i32,
    pub name: String,
    /// What kind of value this holds.
    ///
    /// Named `datatype` in the database because `prop.type` is already the type
    /// this property BELONGS to, and one table cannot have both. The model
    /// sketch has no such collision because a `PropType` is nested inside its
    /// `ObjType`; a row has to name its owner.
    pub kind: PropertyKind,
    /// A human label for this property. `full_name` renders as "Full name".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What several of these are called, for a `many` property.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plural: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A pattern every value must match, on top of its kind.
    ///
    /// The kind says a value is text; this says it is a postcode. Checked in
    /// `Catalog::object`, which is the sole constructor, so a value that does
    /// not match cannot reach the database by any route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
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
    /// This name refers to a [`SharedPropertyDef`].
    ///
    /// When set, `kind` and `column` are **taken from** the shared definition
    /// when the catalog loads, not stored again here — so they cannot drift
    /// from it by construction rather than by anyone remembering.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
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
    /// What several of these are called: "Articles", "People". A renderer
    /// needs it and cannot derive it — the plural of `person` is not `persons`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plural: Option<String>,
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

/// One promotion the catalog declares: a source property, a target type, and
/// the edge between them.
///
/// Read off [`RelationDef::from_property`] by [`Catalog::promotions`]. It is a
/// view rather than a stored thing, so it cannot drift from the relationship it
/// describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Promotion<'a> {
    /// The edge to create, e.g. `authored_by`.
    pub relation: &'a str,
    /// The object kind this applies to, e.g. `article`.
    pub from: &'a str,
    /// The property on the source object holding the value, e.g. `author`.
    pub from_property: &'a str,
    /// The type to create, e.g. `person`.
    pub to_kind: &'a str,
    /// That type's single identity property, e.g. `full_name`.
    pub to_property: &'a str,
}

/// How a plain string resolves to an object at a relationship's far end.
///
/// # The question this answers
///
/// An item carries `authored_by: "Jane Smith"`. That names a relationship, and
/// a person — but "Jane Smith" is a string, and a person is a row. Something
/// has to say which PROPERTY of the far type a string like that is a value of.
///
/// The type already says it. `person` declares `identity = ["full_name"]`,
/// meaning that is what makes one person a different person from another, so a
/// bare string identifying a person is a `full_name`. Nothing new is declared
/// and nothing is guessed.
///
/// # When a string is not enough
///
/// `place` declares `identity = ["name", "country"]` — deliberately, because
/// there is a Springfield in most countries. One string cannot fill two
/// identity properties, so a relationship to a `place` does not resolve from a
/// bare string and [`Catalog::resolution`] returns `None` for it. That is the
/// honest answer: the alternative is inventing a country.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution<'a> {
    /// The edge to create, e.g. `authored_by`.
    pub relation: &'a str,
    /// The type at the far end, e.g. `person`.
    pub to_kind: &'a str,
    /// That type's single identity property, e.g. `full_name`.
    pub to_property: &'a str,
}

/// How many objects may sit at each end of a relationship.
///
/// The thing an entity-relationship model has that a bare graph does not.
/// Without it the catalog cannot say "an article has exactly one publisher",
/// and nothing stops five `published_by` edges from one article — the only
/// reason it does not happen today is that promotion happens to write one.
///
/// Read as `<in> to <out>`, source first: `published_by` is `ManyToOne`
/// because many articles have one publisher.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    /// At most one edge of this kind in either direction.
    OneToOne,
    /// At most one edge of this kind LEAVING each source.
    ///
    /// An article has one publisher; a publisher has many articles.
    ManyToOne,
    /// At most one edge of this kind ARRIVING at each target.
    OneToMany,
    /// No limit. The default, because it is the only one that refuses nothing
    /// — and a cardinality asserted wrongly rejects true data.
    #[default]
    ManyToMany,
}

impl Cardinality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OneToOne => "one_to_one",
            Self::ManyToOne => "many_to_one",
            Self::OneToMany => "one_to_many",
            Self::ManyToMany => "many_to_many",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "one_to_one" => Self::OneToOne,
            "many_to_one" => Self::ManyToOne,
            "one_to_many" => Self::OneToMany,
            "many_to_many" => Self::ManyToMany,
            _ => return None,
        })
    }

    /// Whether a source may have more than one edge of this kind.
    pub fn many_out(self) -> bool {
        matches!(self, Self::ManyToMany | Self::OneToMany)
    }

    /// Whether a target may have more than one edge of this kind arriving.
    pub fn many_in(self) -> bool {
        matches!(self, Self::ManyToMany | Self::ManyToOne)
    }
}

/// A declared kind of edge, and what it may connect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationDef {
    /// Declaration order among the owning type's relationships.
    #[serde(default)]
    pub order: i32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plural: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The type this relationship hangs off. `article.authored_by`, and the
    /// name is unique only WITHIN that type: `person.same_as` and
    /// `organization.same_as` are two relationships.
    pub from: String,
    /// The single type at the far end.
    ///
    /// One, not a list. A relationship that may point at three kinds cannot
    /// resolve a bare string — `mentions: "Springfield"` has no way to know
    /// whether that is a person, an organization or a place — so `mentions`
    /// with three targets was a relationship nothing could build from an item.
    /// Three relationships, one per target, can.
    pub object: String,
    /// An object of `from` must have one of these.
    ///
    /// Enforced at [`Catalog::object`] through `from_property`: an article
    /// whose `authored_by` is required and whose `author` is missing or blank
    /// is refused at the gate. That is the only place it CAN be enforced —
    /// the edge is written after the object exists — so a required
    /// relationship with no `from_property` is refused by [`Catalog::validate`]
    /// rather than stored as a word nothing acts on.
    #[serde(default)]
    pub required: bool,
    /// How many objects may sit at each end. See [`Cardinality`].
    #[serde(default)]
    pub cardinality: Cardinality,
    /// The property on the SOURCE object that this edge is built from.
    ///
    /// This is what makes deterministic promotion declarative rather than a
    /// list somebody maintains in code. `authored_by` sets it to `author`, and
    /// that one field says the whole thing: an article whose `author` reads
    /// "Paul Adams" becomes a `person` named Paul Adams and an edge to it.
    ///
    /// # Why it lives on the relationship
    ///
    /// The alternative was a table in the pipeline — property, relation, target
    /// type, target property — which is correctness by remembering: adding a
    /// relationship and forgetting the table entry gives an edge nothing ever
    /// creates, and nothing fails. Here, the relationship IS the declaration,
    /// and the catalog is already editable at runtime, so an agent that
    /// declares a relationship gets promotion for it without a release.
    ///
    /// # What it promises, and what `validate` therefore enforces
    ///
    /// The target must be unambiguous — exactly one `to_type` — and that type
    /// must identify itself from exactly one property, since a single string is
    /// all a source property has to give. `place` deliberately fails that test:
    /// its identity is `name` AND `country`, because there is a Springfield in
    /// most of them, and a bare place name is not an identity. That is a real
    /// constraint rather than an implementation limit, and it is why promotion
    /// makes people and organizations and not places.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_property: Option<String>,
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
    /// Property definitions several types use. See [`SharedPropertyDef`].
    #[serde(default)]
    shared: Vec<SharedPropertyDef>,
}

/// What a catalog refuses, and why.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CatalogError {
    #[error("`{0}` is not a declared type. Declared: {1}")]
    NoSuchType(String, String),

    #[error("`{property}` on `{owner}` must match `{pattern}`, and `{value}` does not")]
    PatternMismatch {
        owner: String,
        property: String,
        pattern: String,
        value: String,
    },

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

    #[error(
        "`{type_name}` requires a `{relation}` relationship, which is built from \
         `{property}` — and `{property}` was not extracted"
    )]
    MissingRelationship {
        type_name: String,
        relation: String,
        property: String,
    },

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

    /// The key an object composes from its declared identity.
    ///
    /// `None` for a type with no `identity`, which is what an article has: its
    /// key is a content fingerprint, and the rules for it — guid scoping, URL
    /// normalisation — are more than "concatenate these". Every other type in
    /// the default catalog identifies itself by what it is called.
    ///
    /// This is the first reader `identity` has ever had. It was declared,
    /// validated, stored, exported and imported, and nothing composed anything
    /// from it — the shape `plugin_methods_have_callers.rs` exists to catch,
    /// sitting in the middle of the catalog.
    ///
    /// # What goes into the hash
    ///
    /// The type name first, then each identity property in DECLARED order with
    /// its name beside its value, separated by a unit separator. Three things
    /// that each matter:
    ///
    /// - **The kind.** `key` is UNIQUE across the whole `object` table, so a
    ///   person called Reuters and an organization called Reuters would be one
    ///   row, and the second would silently vanish as a duplicate.
    /// - **Declared order, not sorted.** `identity` is an ordered list and
    ///   `property.position` exists to keep it that way; sorting here would
    ///   make the key depend on spelling rather than on declaration.
    /// - **Delimited parts.** A two-property identity of ("ab", "c") and
    ///   ("a", "bc") must not hash the same — that is two different places
    ///   filed as one object. Both the `\x1f` separator and the property names
    ///   do that work, and either alone is sufficient, which is worth knowing
    ///   before removing one: dropping the separator or the names in a tidy-up
    ///   leaves every test passing, and dropping the second one silently
    ///   merges records. `\x1f` rather than a printable character because a
    ///   printable one turns up inside real values.
    ///
    /// Values are trimmed and lowercased, because "Paul Adams" and "paul
    /// adams " are one byline written twice, and the whole point of promotion
    /// is that the same person from two articles is one object.
    pub fn identity_key(&self, catalog: &Catalog) -> Option<String> {
        let def = catalog.get_type(&self.kind)?;
        if def.identity.is_empty() {
            return None;
        }

        let mut hasher = blake3::Hasher::new();
        hasher.update(self.kind.as_bytes());
        for name in &def.identity {
            hasher.update(b"\x1f");
            hasher.update(name.as_bytes());
            hasher.update(b"=");
            // A missing identity property contributes its name and nothing
            // else, rather than being skipped: skipping would make ("a", "")
            // and ("", "a") the same object.
            if let Some(PropertyValue::Text(value)) = self.properties.get(name) {
                hasher.update(value.trim().to_lowercase().as_bytes());
            }
        }
        Some(hasher.finalize().to_hex().to_string())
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
        Self::with_shared(types, relations, Vec::new())
    }

    /// A catalog whose types may use shared property definitions.
    ///
    /// Resolves them on the way in: every `PropertyDef` marked `shared` takes
    /// its `kind` and `column` from the shared declaration here, once, so no
    /// reader has to remember to and no copy can drift.
    pub fn with_shared(
        mut types: Vec<TypeDef>,
        relations: Vec<RelationDef>,
        shared: Vec<SharedPropertyDef>,
    ) -> Self {
        for t in &mut types {
            for p in &mut t.properties {
                if !p.shared {
                    continue;
                }
                if let Some(def) = shared.iter().find(|s| s.name == p.name) {
                    p.kind = def.kind;
                    p.column = def.column;
                }
                // A `shared` property naming nothing is left as declared and
                // reported by `validate`, rather than silently losing its
                // column here where nobody would see it.
            }
        }
        Self {
            types,
            relations,
            shared,
        }
    }

    pub fn shared(&self) -> &[SharedPropertyDef] {
        &self.shared
    }

    pub fn shared_property(&self, name: &str) -> Option<&SharedPropertyDef> {
        self.shared.iter().find(|s| s.name == name)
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

    /// A relationship by the type it hangs off and its name.
    ///
    /// Both, because a name is only unique within its type: `person.same_as`
    /// and `organization.same_as` are two relationships that happen to share
    /// a word.
    pub fn relation_of(&self, from: &str, name: &str) -> Option<&RelationDef> {
        self.relations
            .iter()
            .find(|r| r.from == from && r.name == name)
    }

    /// Every relationship called `name`, whatever it hangs off.
    pub fn relations_named<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a RelationDef> + 'a {
        self.relations.iter().filter(move |r| r.name == name)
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
        let mut shared_names = std::collections::BTreeSet::new();
        for s in &self.shared {
            if !shared_names.insert(&s.name) {
                return Err(CatalogError::Invalid(format!(
                    "the shared property `{}` is declared twice",
                    s.name
                )));
            }
        }

        let mut seen = std::collections::BTreeSet::new();
        for t in &self.types {
            if !seen.insert(&t.name) {
                return Err(CatalogError::Invalid(format!(
                    "`{}` is declared twice",
                    t.name
                )));
            }

            check_property_defs(&t.name, &t.properties)?;
            let mut bound = std::collections::BTreeSet::new();
            for p in &t.properties {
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

            for p in t.properties.iter().filter(|p| p.shared) {
                if self.shared_property(&p.name).is_none() {
                    return Err(CatalogError::Invalid(format!(
                        "`{}.{}` uses a shared property, and none is called \
                         `{}`. Declared: {}",
                        t.name,
                        p.name,
                        p.name,
                        if self.shared.is_empty() {
                            "none".to_string()
                        } else {
                            self.shared
                                .iter()
                                .map(|s| s.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        }
                    )));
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

        // A name is unique only within its owning type — that is what lets
        // `person.same_as` and `organization.same_as` both exist — so the
        // duplicate check is on the pair.
        let mut seen: std::collections::HashSet<(&str, &str)> = std::collections::HashSet::new();
        for r in &self.relations {
            if !seen.insert((&r.from, &r.name)) {
                return Err(CatalogError::Invalid(format!(
                    "`{}.{}` is declared twice",
                    r.from, r.name
                )));
            }
            for name in [&r.from, &r.object] {
                if self.get_type(name).is_none() {
                    return Err(CatalogError::Invalid(format!(
                        "`{}.{}` names the type `{name}`, which is not declared",
                        r.from, r.name
                    )));
                }
            }
            // A relationship has no column spine to bind to — `link` stores its
            // properties in a flexible object — so a bound one would be dropped
            // in silence.
            if let Some(p) = r.properties.iter().find(|p| p.column.is_some()) {
                return Err(CatalogError::Invalid(format!(
                    "`{}.{}.{}` binds to a column, but only an entity type has columns",
                    r.from, r.name, p.name
                )));
            }
            // The same checks a type's properties get, from the same function.
            // A duplicate here used to pass validation and fail at the store's
            // unique index — after the relationship's old properties had
            // already been deleted.
            let owner = format!("{}.{}", r.from, r.name);
            check_property_defs(&owner, &r.properties)?;

            // `required` is enforced at `Catalog::object`, through the source
            // property the edge is built from — that is the only moment the
            // gate can see it, since the edge itself is written after the
            // object is. A required relationship with no source property is
            // a promise nothing can keep, and is refused rather than stored
            // as a word that means nothing.
            if r.required && r.from_property.is_none() {
                return Err(CatalogError::Invalid(format!(
                    "`{owner}` is required but names no `from_property`, so \
                     nothing could ever enforce it"
                )));
            }

            // A promoting relationship promises something the pipeline will
            // act on for every object it stores, so it is checked here rather
            // than discovered as an edge that never appears.
            if let Some(from_property) = &r.from_property {
                if let Some(t) = self.get_type(&r.from) {
                    if t.property(from_property).is_none() {
                        return Err(CatalogError::Invalid(format!(
                            "`{}.{}` promotes from `{}.{from_property}`, which \
                             `{}` does not declare",
                            r.from, r.name, r.from, r.from
                        )));
                    }
                }

                // The far end must identify itself from ONE property, because
                // a source property is one string and cannot fill more. With
                // a single `object` there is no longer an ambiguity to refuse;
                // this is the check that remains.
                let Some(t) = self.get_type(&r.object) else {
                    continue;
                };
                if t.identity.len() != 1 {
                    return Err(CatalogError::Invalid(format!(
                        "`{}.{}` promotes into `{}`, which identifies itself \
                         from {} properties ({}). A source property is one \
                         string and cannot fill more than one",
                        r.from,
                        r.name,
                        r.object,
                        t.identity.len(),
                        if t.identity.is_empty() {
                            "none".to_string()
                        } else {
                            t.identity.join(", ")
                        }
                    )));
                }
            }
        }

        Ok(())
    }

    /// Every relationship that promotes, with what it promotes from and into.
    ///
    /// Derived from the catalog rather than listed anywhere, so declaring a
    /// promoting relationship is the whole of adding a promotion — there is no
    /// second place to remember. Returned in declaration order, which is the
    /// order the edges are made in and therefore the order two promotions
    /// touching one object resolve in.
    ///
    /// Only well-formed ones. `validate` refuses the rest outright, and this is
    /// also called against catalogs read back from a database that may predate
    /// the check, where skipping a malformed relationship is better than
    /// panicking during a crawl.
    pub fn promotions(&self) -> Vec<Promotion<'_>> {
        self.relations
            .iter()
            .filter_map(|r| {
                let from_property = r.from_property.as_deref()?;
                let resolved = self.resolution(&r.from, &r.name)?;
                Some(Promotion {
                    relation: resolved.relation,
                    from: &r.from,
                    from_property,
                    to_kind: resolved.to_kind,
                    to_property: resolved.to_property,
                })
            })
            .collect()
    }

    /// How a bare string resolves to an object at `relation`'s far end.
    ///
    /// `None` when it cannot: the relationship points at more than one type, so
    /// which one a string names is undecidable; or the far type composes its
    /// identity from more than one property, so a single value cannot fill it.
    /// See [`Resolution`].
    ///
    /// This is the one rule, and both callers use it — the promotion that turns
    /// an article's byline into a person, and the item transform resolving a
    /// key that names a relationship. Two implementations of "which property is
    /// a string a value of" would be two answers.
    pub fn resolution(&self, from: &str, relation: &str) -> Option<Resolution<'_>> {
        let r = self.relation_of(from, relation)?;
        // Exactly one, not the first of several. `place` identifies itself
        // from `name` AND `country`, and taking `name` alone would resolve
        // "Springfield" to whichever one was stored first — inventing a
        // country by accident. This used to `first()`, which did exactly that
        // while the doc above promised it would not.
        let [identity] = self.get_type(&r.object)?.identity.as_slice() else {
            return None;
        };
        Some(Resolution {
            relation: &r.name,
            to_kind: &r.object,
            to_property: identity,
        })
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

        check_properties(kind, &def.properties, &properties)?;

        // A required relationship, through the property its edge is built
        // from. The edge itself is written after the object exists, so this
        // is the only moment the gate can see whether there will be one: an
        // article whose `authored_by` is required and whose `author` is
        // missing or blank is refused here, not stored and never linked.
        for r in self
            .relations
            .iter()
            .filter(|r| r.required && r.from == kind)
        {
            let Some(source) = &r.from_property else {
                continue;
            };
            let present = match properties.get(source) {
                Some(PropertyValue::Text(t)) => !t.trim().is_empty(),
                Some(PropertyValue::List(items)) => !items.is_empty(),
                Some(_) => true,
                None => false,
            };
            if !present {
                return Err(CatalogError::MissingRelationship {
                    type_name: kind.into(),
                    relation: r.name.clone(),
                    property: source.clone(),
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
        let def = self.relation_of(from_kind, kind).ok_or_else(|| {
            let declared = self
                .relations
                .iter()
                .map(|r| format!("{}.{}", r.from, r.name))
                .collect::<Vec<_>>()
                .join(", ");
            CatalogError::NoSuchRelation(format!("{from_kind}.{kind}"), declared)
        })?;

        if def.object != to_kind {
            return Err(CatalogError::EndpointsRefused {
                relation: kind.into(),
                from: from_kind.into(),
                to: to_kind.into(),
                from_types: def.from.clone(),
                to_types: def.object.clone(),
            });
        }

        // The same checks an object's properties get, from the same function
        // — including `required`, which this gate did not enforce while the
        // object gate did: a relationship property declared required was
        // written, exported and imported, and refused by nothing.
        check_properties(&format!("{from_kind}.{kind}"), &def.properties, &properties)?;

        Ok(ValidEdge {
            kind: kind.to_string(),
            from_kind: from_kind.to_string(),
            to_kind: to_kind.to_string(),
            properties,
        })
    }
}

/// Every check a set of VALUES gets against the properties that declare
/// them: no undeclared name, the right kind and pattern per value (per
/// element for a list), and every required property present.
///
/// One function for objects and edges. They were two hand-copied loops, and
/// the second lagged the first: the object gate enforced `required` and the
/// edge gate did not, the scalar path checked the pattern and the list path
/// did not. A check added here is a check both gates get.
fn check_properties(
    owner: &str,
    defs: &[PropertyDef],
    values: &BTreeMap<String, PropertyValue>,
) -> Result<(), CatalogError> {
    for (name, value) in values {
        let Some(p) = defs.iter().find(|p| &p.name == name) else {
            return Err(CatalogError::NoSuchProperty {
                type_name: owner.into(),
                property: name.clone(),
                declared: defs
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        };
        check(owner, p, value)?;
    }
    for p in defs.iter().filter(|p| p.required) {
        if !values.contains_key(&p.name) {
            return Err(CatalogError::MissingRequired {
                type_name: owner.into(),
                property: p.name.clone(),
            });
        }
    }
    Ok(())
}

/// Every check a set of property DECLARATIONS gets, for a type's and for a
/// relationship's alike: no duplicate name, and every pattern compiles.
fn check_property_defs(owner: &str, defs: &[PropertyDef]) -> Result<(), CatalogError> {
    let mut names = std::collections::BTreeSet::new();
    for p in defs {
        if !names.insert(&p.name) {
            return Err(CatalogError::Invalid(format!(
                "`{owner}` declares `{}` twice",
                p.name
            )));
        }
        pattern_compiles(owner, p)?;
    }
    Ok(())
}

/// A property's pattern must compile, or the catalog is refused.
///
/// Checked here, at validation, because the gate treats a pattern that does
/// not compile as no pattern at all — so without this a typo in a declaration
/// was persisted silently and the property was unconstrained for ever, with
/// nobody told.
fn pattern_compiles(owner: &str, p: &PropertyDef) -> Result<(), CatalogError> {
    let Some(pattern) = &p.regex else {
        return Ok(());
    };
    regex::Regex::new(pattern).map(|_| ()).map_err(|e| {
        CatalogError::Invalid(format!(
            "`{owner}.{}` has a pattern that does not compile: {e}",
            p.name
        ))
    })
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
                .ok_or_else(|| wrong(item))?;
            // The pattern applies to each element, or a `many` property is a
            // way past it: a list of one bad value would store what the same
            // value on a scalar property is refused.
            matches_pattern(owner, p, item)
        });
    }

    if p.many {
        return Err(wrong(value));
    }

    scalar_matches(p.kind, value)
        .then_some(())
        .ok_or_else(|| wrong(value))?;
    matches_pattern(owner, p, value)
}

/// A property's `regex`, when it declares one.
///
/// The kind says a value is text; the pattern says it is a postcode. Checked
/// here because `Catalog::object` is the sole constructor, so a value that does
/// not match cannot reach the database by any route — not from a rule, not from
/// a downloader, not from an agent POSTing an object.
///
/// A pattern that does not COMPILE is treated as no pattern rather than as a
/// failure. A type carrying a bad regex would otherwise refuse every object of
/// that type, turning one typo in a declaration into a silent outage for a
/// whole kind. [`Catalog::validate`] refuses such a pattern, and every write
/// of a catalog validates first, so this branch is reached only by a catalog
/// that bypassed it — a defence, not the check.
fn matches_pattern(
    owner: &str,
    p: &PropertyDef,
    value: &PropertyValue,
) -> Result<(), CatalogError> {
    let (Some(pattern), PropertyValue::Text(text)) = (p.regex.as_deref(), value) else {
        return Ok(());
    };
    let Ok(re) = regex::Regex::new(pattern) else {
        return Ok(());
    };
    if re.is_match(text) {
        return Ok(());
    }
    Err(CatalogError::PatternMismatch {
        owner: owner.into(),
        property: p.name.clone(),
        pattern: pattern.to_string(),
        value: text.clone(),
    })
}

/// Does one scalar match a declared kind?
///
/// Split out so a list property and a single one ask the same question, which
/// is the bug the split exists to prevent.
/// Whether a value is what its kind says it is.
///
/// # Shape AND content
///
/// For most kinds the Rust variant settles it: an `int` property holds
/// [`PropertyValue::Int`] or it does not. Two kinds are carried as text and are
/// not merely text, and checking only the variant let both through:
///
/// - **`url`** must parse as an ABSOLUTE url. A relative path stored in a url
///   property looks like a URL and 404s for whoever finally fetches it, long
///   after the crawl that could have said what it was relative to has finished.
/// - **`datetime`** must parse as RFC 3339, which is what the datetime
///   normalizer emits. Two dates that do not share a format do not compare
///   equal, so a date in any other shape silently breaks ordering and merging
///   rather than failing.
///
/// This is the gate agreeing with the normalizers rather than trusting them. A
/// value that went through `normalizers::normalize` already satisfies it; one
/// that reached a property another way — a rule with no normalizer, a
/// downloader writing directly, an agent POSTing an object — is refused here,
/// which is the last point anything can be.
fn scalar_matches(kind: PropertyKind, value: &PropertyValue) -> bool {
    match kind {
        PropertyKind::String | PropertyKind::Text => matches!(value, PropertyValue::Text(_)),
        PropertyKind::Url => match value {
            PropertyValue::Text(s) => url::Url::parse(s).is_ok(),
            _ => false,
        },
        PropertyKind::Datetime => match value {
            PropertyValue::Text(s) => chrono::DateTime::parse_from_rfc3339(s).is_ok(),
            _ => false,
        },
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
/// The type a crawl of a news site produces, and what a downloader's fixed
/// vocabulary maps onto.
///
/// Named rather than written out at each use: it is the one place a "kind" is
/// assumed rather than read from a record, so it should be findable.
pub const ARTICLE: &str = "article";

pub fn default_catalog() -> Catalog {
    fn prop(name: &str, kind: PropertyKind, column: Option<Column>) -> PropertyDef {
        PropertyDef {
            // Set by `ordered` once the list is known, so the seed does not
            // carry a hand-numbered sequence that drifts the first time
            // somebody inserts a property in the middle.
            order: 0,
            name: name.into(),
            kind,
            label: None,
            plural: None,
            description: None,
            regex: None,
            required: false,
            many: false,
            column,
            shared: false,
        }
    }

    /// Number a type's properties by the order they are written in.
    fn ordered(mut properties: Vec<PropertyDef>) -> Vec<PropertyDef> {
        for (i, p) in properties.iter_mut().enumerate() {
            p.order = i as i32;
        }
        properties
    }
    fn required(name: &str, kind: PropertyKind, column: Option<Column>) -> PropertyDef {
        PropertyDef {
            required: true,
            ..prop(name, kind, column)
        }
    }
    /// A use of a shared declaration. `kind` and `column` are placeholders —
    /// `Catalog::with_shared` replaces them with the shared definition's, so
    /// the two cannot disagree.
    fn uses(name: &str) -> PropertyDef {
        PropertyDef {
            shared: true,
            ..prop(name, PropertyKind::String, None)
        }
    }
    fn uses_required(name: &str) -> PropertyDef {
        PropertyDef {
            required: true,
            ..uses(name)
        }
    }
    use Column as C;
    use PropertyKind as K;

    let types = vec![
        TypeDef {
            name: "article".into(),
            label: Some("Article".into()),
            plural: Some("Articles".into()),
            description: Some("A news story — what a crawl of a news site produces.".into()),
            // An article's key is a content fingerprint rather than a
            // composition of properties: the rules for it (guid scoping, URL
            // normalisation) are more than "concatenate these".
            identity: vec![],
            properties: ordered(vec![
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
                // What the page says published it — `og:site_name`, or the
                // JSON-LD `publisher.name`. Promoted into an `organization`
                // and a `published_by` edge, which is the whole reason it is
                // worth extracting: as a bare string it repeats the domain,
                // and as an object it is the thing a publisher's whole output
                // hangs off.
                prop("publisher", K::String, None),
                // The publisher's own identifier for the entry. Unbound — it is
                // never searched, only compared — but declared, because the
                // fingerprint scopes on it and a property nothing declares is a
                // property `Catalog::object` refuses.
                prop("guid", K::String, None),
                PropertyDef {
                    many: true,
                    ..prop("categories", K::String, Some(C::Categories))
                },
            ]),
        },
        TypeDef {
            name: "person".into(),
            label: Some("Person".into()),
            plural: Some("People".into()),
            description: Some("A named individual — most often an article's author.".into()),
            identity: vec!["full_name".into()],
            properties: ordered(vec![
                required("full_name", K::String, Some(C::Title)),
                // The biography is the point of this type, not decoration: a
                // name embeds to noise, and a bio is what makes two people from
                // two sites comparable.
                prop("bio", K::Text, Some(C::Summary)),
                prop("role", K::String, None),
                uses("homepage"),
            ]),
        },
        TypeDef {
            name: "organization".into(),
            label: Some("Organization".into()),
            plural: Some("Organizations".into()),
            description: Some("A company, agency, publisher or other named body.".into()),
            identity: vec!["name".into()],
            properties: ordered(vec![
                uses_required("name"),
                prop("kind", K::String, None),
                uses("homepage"),
            ]),
        },
        TypeDef {
            name: "place".into(),
            label: Some("Place".into()),
            plural: Some("Places".into()),
            description: Some("A location an article is about or datelined from.".into()),
            // Name alone is not an identity for a place: there is a Springfield
            // in most countries.
            identity: vec!["name".into(), "country".into()],
            properties: ordered(vec![
                uses_required("name"),
                prop("country", K::String, None),
            ]),
        },
    ];

    fn rel(from: &str, name: &str, label: &str, object: &str) -> RelationDef {
        RelationDef {
            order: 0,
            name: name.into(),
            label: Some(label.into()),
            plural: None,
            description: None,
            from: from.into(),
            object: object.into(),
            required: false,
            cardinality: Cardinality::ManyToMany,
            from_property: None,
            properties: ordered(vec![]),
        }
    }
    let confidence = || ordered(vec![prop("confidence", K::Float, None)]);
    let same_as_props = || {
        ordered(vec![
            prop("confidence", K::Float, None),
            prop("asserted_by", K::String, None),
            prop("method", K::String, None),
        ])
    };

    let mut relations = vec![
        // One `mentions` per target kind, not one with three. A relationship
        // that may point at three kinds cannot resolve a bare string, so the
        // old `mentions` was one nothing could build from an item key.
        RelationDef {
            properties: confidence(),
            ..rel("article", "mentions_person", "mentions", "person")
        },
        RelationDef {
            properties: confidence(),
            ..rel(
                "article",
                "mentions_organization",
                "mentions",
                "organization",
            )
        },
        RelationDef {
            properties: confidence(),
            ..rel("article", "mentions_place", "mentions", "place")
        },
        RelationDef {
            from_property: Some("author".into()),
            ..rel("article", "authored_by", "authored by", "person")
        },
        RelationDef {
            cardinality: Cardinality::ManyToOne,
            from_property: Some("publisher".into()),
            ..rel("article", "published_by", "published by", "organization")
        },
        RelationDef {
            cardinality: Cardinality::ManyToOne,
            properties: ordered(vec![prop("title", K::String, None)]),
            ..rel("person", "works_for", "works for", "organization")
        },
        // `same_as` per kind. A person is never the same as an organization,
        // so the cross-kind pairs the old single relationship permitted were
        // edges nothing should ever have built.
        RelationDef {
            properties: same_as_props(),
            ..rel("person", "same_as", "same as", "person")
        },
        RelationDef {
            properties: same_as_props(),
            ..rel("organization", "same_as", "same as", "organization")
        },
        RelationDef {
            properties: same_as_props(),
            ..rel("place", "same_as", "same as", "place")
        },
    ];
    // Numbered within each owning type, in the order written.
    let mut seen: std::collections::HashMap<String, i32> = std::collections::HashMap::new();
    for r in &mut relations {
        let n = seen.entry(r.from.clone()).or_insert(0);
        r.order = *n;
        *n += 1;
    }

    // Declared once, used by several types. `organization.name` and
    // `place.name` were the same three lines written twice, and nothing said
    // so — which is exactly how one of them ends up bound to a column and the
    // other not, reading identically in a diff and behaving completely
    // differently because only one is searchable.
    let shared = vec![
        SharedPropertyDef {
            name: "name".into(),
            kind: K::String,
            column: Some(C::Title),
            description: Some("What this is called.".into()),
        },
        SharedPropertyDef {
            name: "homepage".into(),
            kind: K::Url,
            column: Some(C::Url),
            description: Some("Its own page on the web.".into()),
        },
    ];

    Catalog::with_shared(types, relations, shared)
}

#[cfg(test)]
mod identity_keys {
    use super::*;

    fn kind(name: &str, identity: &[&str], properties: &[&str]) -> TypeDef {
        TypeDef {
            name: name.into(),
            label: None,
            plural: None,
            description: None,
            identity: identity.iter().map(|s| s.to_string()).collect(),
            properties: properties
                .iter()
                .enumerate()
                .map(|(i, p)| PropertyDef {
                    shared: false,
                    order: i as i32,
                    name: p.to_string(),
                    kind: PropertyKind::String,
                    label: None,
                    plural: None,
                    description: None,
                    regex: None,
                    required: false,
                    many: false,
                    column: None,
                })
                .collect(),
        }
    }

    fn key(catalog: &Catalog, of: &str, values: &[(&str, &str)]) -> Option<String> {
        catalog
            .object(
                of,
                values
                    .iter()
                    .map(|(k, v)| (k.to_string(), PropertyValue::Text(v.to_string())))
                    .collect(),
            )
            .expect("a valid object")
            .identity_key(catalog)
    }

    #[test]
    fn two_types_identified_by_the_same_property_do_not_collide() {
        // `object.key` is UNIQUE across the WHOLE table, not per kind. Two
        // types identified by `name` are ordinary — an agent may declare
        // `brand` and `product` in one afternoon — and without the kind in the
        // hash the second write is a duplicate: the object silently does not
        // exist, and the edge pointing at it goes to the first one.
        let catalog = Catalog::new(
            vec![
                kind("brand", &["name"], &["name"]),
                kind("product", &["name"], &["name"]),
            ],
            vec![],
        );
        let brand = key(&catalog, "brand", &[("name", "Aurora")]);
        let product = key(&catalog, "product", &[("name", "Aurora")]);
        assert!(brand.is_some() && product.is_some());
        assert_ne!(brand, product);
    }

    #[test]
    fn the_boundary_between_two_identity_properties_is_marked() {
        // Without a separator, ("ab", "c") and ("a", "bc") are one key — two
        // different places filed as the same object.
        let catalog = Catalog::new(
            vec![kind("place", &["name", "country"], &["name", "country"])],
            vec![],
        );
        assert_ne!(
            key(&catalog, "place", &[("name", "ab"), ("country", "c")]),
            key(&catalog, "place", &[("name", "a"), ("country", "bc")])
        );
    }

    #[test]
    fn a_missing_identity_property_is_not_the_same_as_an_empty_one_elsewhere() {
        let catalog = Catalog::new(
            vec![kind("place", &["name", "country"], &["name", "country"])],
            vec![],
        );
        assert_ne!(
            key(&catalog, "place", &[("name", "Springfield")]),
            key(&catalog, "place", &[("country", "Springfield")])
        );
    }

    #[test]
    fn the_key_ignores_case_and_surrounding_space() {
        // The property promotion depends on: one byline written two ways is one
        // person. A feed and a page routinely differ by exactly this much.
        let catalog = Catalog::new(vec![kind("person", &["full_name"], &["full_name"])], vec![]);
        assert_eq!(
            key(&catalog, "person", &[("full_name", "Paul Adams")]),
            key(&catalog, "person", &[("full_name", "  paul adams ")])
        );
    }

    #[test]
    fn a_property_outside_the_identity_does_not_change_the_key() {
        // Otherwise a writer whose `role` differs between two articles is two
        // people, and the identity declaration means nothing.
        let catalog = Catalog::new(
            vec![kind("person", &["full_name"], &["full_name", "role"])],
            vec![],
        );
        assert_eq!(
            key(&catalog, "person", &[("full_name", "Paul Adams")]),
            key(
                &catalog,
                "person",
                &[
                    ("full_name", "Paul Adams"),
                    ("role", "Diplomatic correspondent")
                ]
            )
        );
    }

    #[test]
    fn a_type_with_no_identity_has_no_key() {
        // An article's key is a content fingerprint — guid scoping, URL
        // normalisation — which is more than "concatenate these", so it must
        // not get a composed one by accident.
        let catalog = default_catalog();
        assert_eq!(
            catalog
                .object(
                    "article",
                    BTreeMap::from([
                        ("title".to_string(), PropertyValue::Text("A story".into())),
                        (
                            "url".to_string(),
                            PropertyValue::Text("https://example.com/a".into())
                        ),
                    ])
                )
                .expect("valid")
                .identity_key(&catalog),
            None
        );
    }
}
