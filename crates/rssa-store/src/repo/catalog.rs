//! The entity catalog, in the database.
//!
//! Types live in tables rather than a config file so an agent can declare one
//! over the API with the same idiom it uses to write the rules that fill it.
//! This is the layer that reads them back into the immutable [`Catalog`] the
//! extraction path validates against.
//!
//! # Seeding
//!
//! rssa ships with a default catalog — `article`, `person`, `organization`,
//! `place` and the relations between them — defined in Rust rather than as
//! `CREATE` statements in a migration. A seed written in SQL is checked by
//! nothing: a misspelled column binding or a relation naming a type that does
//! not exist would ship, and the first sign of it would be a property that never
//! fills. Built in Rust it goes through `Catalog::validate` and the compiler.
//!
//! [`Catalog::seed_default`] writes it **only when the catalog is empty**, so it
//! is a first-run action rather than something that fights an operator who has
//! since edited a type.

use crate::dto::table;
use crate::repo::db_err;
use crate::Store;
use rssa_core::entity::{
    default_catalog, Cardinality, Catalog, Column, PropertyDef, PropertyKind, RelationDef,
    SharedPropertyDef, TypeDef,
};
use rssa_core::Result;
use surrealdb::types::{RecordId, SurrealValue};

#[derive(Debug, Clone, SurrealValue)]
struct TypeRow {
    id: RecordId,
    name: String,
    label: Option<String>,
    description: Option<String>,
    identity: Vec<String>,
}

#[derive(Debug, Clone, SurrealValue)]
struct RelationRow {
    id: RecordId,
    name: String,
    label: Option<String>,
    from_types: Vec<RecordId>,
    to_types: Vec<RecordId>,
    from_property: Option<String>,
    cardinality: String,
}

#[derive(Debug, Clone, SurrealValue)]
struct PropertyRow {
    owner: RecordId,
    name: String,
    kind: String,
    required: bool,
    many: bool,
    column: Option<String>,
    /// The declared merge policy, when the type states one. Absent means it is
    /// derived from `kind` and `many` — see `Policy::for_property`.
    merge: Option<String>,
    position: i64,
    shared: bool,
}

#[derive(Debug, Clone, SurrealValue)]
struct SharedPropertyRow {
    name: String,
    kind: String,
    column: Option<String>,
    description: Option<String>,
}

pub struct CatalogRepo<'a> {
    pub(crate) store: &'a Store,
}

impl CatalogRepo<'_> {
    /// Read the whole catalog.
    ///
    /// Three queries rather than a join: the catalog is tens of rows, it is read
    /// once at startup and again only when a type is written, and three plain
    /// selects are far easier to be sure of than one `FETCH` whose shape has to
    /// be decoded.
    pub async fn load(&self) -> Result<Catalog> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM entity_type ORDER BY name")
            .query("SELECT * FROM relation_type ORDER BY name")
            .query("SELECT * FROM property ORDER BY position")
            .await
            .map_err(|e| db_err("loading the catalog", e))?;

        let type_rows: Vec<TypeRow> = res.take(0).map_err(|e| db_err("loading types", e))?;
        let relation_rows: Vec<RelationRow> =
            res.take(1).map_err(|e| db_err("loading relations", e))?;
        let property_rows: Vec<PropertyRow> =
            res.take(2).map_err(|e| db_err("loading properties", e))?;

        // Properties come back ordered by `position`, and that order is
        // preserved into the Vec deliberately: it is the order the rules pane
        // lists, an object renders, and `identity` composes in.
        let properties_of = |owner: &RecordId| -> Vec<PropertyDef> {
            property_rows
                .iter()
                .filter(|p| &p.owner == owner)
                .filter_map(|p| {
                    Some(PropertyDef {
                        shared: p.shared,
                        name: p.name.clone(),
                        // A kind this build does not know is dropped rather than
                        // failing the load. A newer rssa may have added one, and
                        // refusing to start is a worse answer than running with
                        // the types this build understands.
                        kind: PropertyKind::parse(&p.kind)?,
                        required: p.required,
                        many: p.many,
                        column: p.column.as_deref().and_then(Column::parse),
                        // Unparseable is `None`, i.e. derive it — the same
                        // forgiving rule the fields above take, so a newer
                        // rssa naming a policy this build does not know falls
                        // back to the derivation instead of failing the load.
                        merge: p
                            .merge
                            .as_deref()
                            .and_then(|m| serde_json::from_value(serde_json::json!(m)).ok()),
                    })
                })
                .collect()
        };

        let types: Vec<TypeDef> = type_rows
            .iter()
            .map(|t| TypeDef {
                name: t.name.clone(),
                label: t.label.clone(),
                description: t.description.clone(),
                identity: t.identity.clone(),
                properties: properties_of(&t.id),
            })
            .collect();

        let name_of = |id: &RecordId| -> Option<String> {
            type_rows
                .iter()
                .find(|t| &t.id == id)
                .map(|t| t.name.clone())
        };

        let relations: Vec<RelationDef> = relation_rows
            .iter()
            .map(|r| RelationDef {
                cardinality: Cardinality::parse(&r.cardinality).unwrap_or_default(),
                name: r.name.clone(),
                label: r.label.clone(),
                from_types: r.from_types.iter().filter_map(name_of).collect(),
                to_types: r.to_types.iter().filter_map(name_of).collect(),
                from_property: r.from_property.clone(),
                properties: properties_of(&r.id),
            })
            .collect();

        let mut res = self
            .store
            .db()
            .query("SELECT * FROM shared_property ORDER BY name")
            .await
            .map_err(|e| db_err("reading shared properties", e))?;
        let shared_rows: Vec<SharedPropertyRow> = res
            .take(0)
            .map_err(|e| db_err("reading shared properties", e))?;
        let shared: Vec<SharedPropertyDef> = shared_rows
            .into_iter()
            .map(|s| SharedPropertyDef {
                name: s.name,
                kind: PropertyKind::parse(&s.kind).unwrap_or(PropertyKind::String),
                column: s.column.as_deref().and_then(Column::parse),
                description: s.description,
            })
            .collect();

        // `with_shared`, not `new`: a use takes its kind and column from the
        // shared declaration, and doing that here means no reader can forget.
        Ok(Catalog::with_shared(types, relations, shared))
    }

    /// Write the shipped catalog, but only into an empty one.
    ///
    /// Returns whether anything was written, so a caller can log "seeded" once
    /// rather than on every start.
    pub async fn seed_default(&self) -> Result<bool> {
        // "Is there anything?" rather than "how many?". `count()` with
        // `GROUP ALL` comes back as an object rather than an int in 3.x, and
        // the question here only ever needed one row.
        let mut res = self
            .store
            .db()
            .query("SELECT VALUE name FROM entity_type LIMIT 1")
            .await
            .map_err(|e| db_err("checking for an existing catalog", e))?;
        let existing: Vec<String> = res
            .take(0)
            .map_err(|e| db_err("checking for an existing catalog", e))?;
        if !existing.is_empty() {
            return Ok(false);
        }

        let catalog = default_catalog();
        // Validate before writing. The seed is the one catalog with no author to
        // correct it: it ships, and a broken one would first be noticed as a
        // property that never fills.
        catalog
            .validate()
            .map_err(|e| rssa_core::Error::store(format!("the shipped catalog is invalid: {e}")))?;

        self.write(&catalog).await?;
        Ok(true)
    }

    /// Write a catalog, replacing what is there.
    ///
    /// Ids are derived from names — `entity_type:article` — so writing the same
    /// catalog twice is idempotent and a relation can name its endpoints before
    /// they are read back.
    pub async fn write(&self, catalog: &Catalog) -> Result<()> {
        for t in catalog.types() {
            self.store
                .db()
                .query(
                    "UPSERT type::record($tb, $id) SET
                       name = $name, label = $label, description = $description,
                       identity = $identity",
                )
                .bind(("tb", table::ENTITY_TYPE))
                .bind(("id", t.name.clone()))
                .bind(("name", t.name.clone()))
                .bind(("label", t.label.clone()))
                .bind(("description", t.description.clone()))
                .bind(("identity", t.identity.clone()))
                .await
                .map_err(|e| db_err("writing a type", e))?
                .check()
                .map_err(|e| db_err("writing a type", e))?;

            self.write_properties(table::ENTITY_TYPE, &t.name, &t.properties)
                .await?;
        }

        for s in catalog.shared() {
            self.store
                .db()
                .query(
                    "UPSERT type::record($tb, $id) SET
                       name = $name, kind = $kind,
                       column = $column, description = $description",
                )
                .bind(("tb", table::SHARED_PROPERTY))
                .bind(("id", s.name.clone()))
                .bind(("name", s.name.clone()))
                .bind(("kind", s.kind.as_str().to_string()))
                .bind(("column", s.column.map(|c| c.as_str().to_string())))
                .bind(("description", s.description.clone()))
                .await
                .map_err(|e| db_err("writing a shared property", e))?
                .check()
                .map_err(|e| db_err("writing a shared property", e))?;
        }

        for r in catalog.relations() {
            self.store
                .db()
                .query(
                    "UPSERT type::record($tb, $id) SET
                       name = $name, label = $label,
                       from_types = $from, to_types = $to,
                       from_property = $from_property,
                       cardinality = $cardinality",
                )
                .bind(("tb", table::RELATION_TYPE))
                .bind(("id", r.name.clone()))
                .bind(("name", r.name.clone()))
                .bind(("label", r.label.clone()))
                .bind(("from_property", r.from_property.clone()))
                .bind(("cardinality", r.cardinality.as_str().to_string()))
                .bind((
                    "from",
                    r.from_types
                        .iter()
                        .map(|n| RecordId::new(table::ENTITY_TYPE, n.as_str()))
                        .collect::<Vec<_>>(),
                ))
                .bind((
                    "to",
                    r.to_types
                        .iter()
                        .map(|n| RecordId::new(table::ENTITY_TYPE, n.as_str()))
                        .collect::<Vec<_>>(),
                ))
                .await
                .map_err(|e| db_err("writing a relation", e))?
                .check()
                .map_err(|e| db_err("writing a relation", e))?;

            self.write_properties(table::RELATION_TYPE, &r.name, &r.properties)
                .await?;
        }

        Ok(())
    }

    /// Replace an owner's properties, preserving declaration order in
    /// `position`.
    async fn write_properties(
        &self,
        owner_table: &str,
        owner: &str,
        properties: &[PropertyDef],
    ) -> Result<()> {
        // Delete then insert, rather than upsert: a property removed from a type
        // has to actually go, and a diff would be more code for a set this
        // small.
        //
        // EVERY statement here is `check()`ed, and that is not decoration.
        // `.await` on a `query()` yields `Ok` for a response carrying
        // statement-level errors — the errors are inside it, waiting to be
        // asked for. Without the check, a `CREATE property` refused by an
        // `ASSERT` (an imported type with an empty property name is enough)
        // was discarded, and since the DELETE above had already run, the
        // property was gone: the import reported success, `Catalog::object`
        // then refused every article carrying that property, and nothing
        // anywhere said why. The fourth time this crate has been bitten by an
        // unchecked response; `writes_are_checked.rs` is the last.
        self.store
            .db()
            .query("DELETE property WHERE owner = type::record($tb, $id)")
            .bind(("tb", owner_table.to_string()))
            .bind(("id", owner.to_string()))
            .await
            .map_err(|e| db_err("clearing properties", e))?
            .check()
            .map_err(|e| db_err("clearing properties", e))?;

        for (position, p) in properties.iter().enumerate() {
            self.store
                .db()
                .query(
                    "CREATE property SET
                       owner = type::record($tb, $oid), name = $name, kind = $kind,
                       required = $required, many = $many, column = $column,
                       merge = $merge,
                       position = $position, shared = $shared",
                )
                .bind(("tb", owner_table.to_string()))
                .bind(("oid", owner.to_string()))
                .bind(("name", p.name.clone()))
                .bind(("kind", p.kind.as_str().to_string()))
                .bind(("required", p.required))
                .bind(("many", p.many))
                .bind(("column", p.column.map(|c| c.as_str().to_string())))
                .bind((
                    "merge",
                    p.merge.and_then(|m| match serde_json::to_value(m) {
                        Ok(serde_json::Value::String(s)) => Some(s),
                        _ => None,
                    }),
                ))
                .bind(("position", position as i64))
                .bind(("shared", p.shared))
                .await
                .map_err(|e| db_err("writing a property", e))?
                .check()
                .map_err(|e| db_err("writing a property", e))?;
        }
        Ok(())
    }
}
