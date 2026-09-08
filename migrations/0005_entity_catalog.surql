-- The entity catalog: what kinds of thing rssa extracts, what properties each
-- has, and which of them may be connected to which.
--
-- These are definitions, not instances. `entity_type` says what an `article`
-- IS; `object` (a later migration) holds the actual articles. Definitions live
-- in the database rather than a config file so that an AI agent can declare a
-- type over the API with the same idiom it uses to write the rules that fill
-- it.

-- ------------------------------------------------------------- entity_type

DEFINE TABLE IF NOT EXISTS entity_type SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS name        ON entity_type TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS label       ON entity_type TYPE option<string>;
DEFINE FIELD IF NOT EXISTS description ON entity_type TYPE option<string>;
-- Which properties compose the object's key, in this order. Empty means
-- whoever creates the object supplies the key itself, which is what an article
-- does: its fingerprint rules are more than "concatenate these".
DEFINE FIELD IF NOT EXISTS identity    ON entity_type TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS created_at  ON entity_type TYPE datetime DEFAULT time::now();

DEFINE INDEX IF NOT EXISTS entity_type_name ON entity_type FIELDS name UNIQUE;

-- ----------------------------------------------------------- relation_type
-- Declared BEFORE `property`, because a property's `owner` may point at one.
--
-- `from_types`/`to_types`, not `from`/`to`: the same reasoning that makes the
-- object table's kind column `kind` rather than `type`. Do not choose field
-- names that collide with query grammar you have to write every day.

DEFINE TABLE IF NOT EXISTS relation_type SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS name       ON relation_type TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS label      ON relation_type TYPE option<string>;
DEFINE FIELD IF NOT EXISTS from_types ON relation_type TYPE array<record<entity_type>> DEFAULT [];
DEFINE FIELD IF NOT EXISTS to_types   ON relation_type TYPE array<record<entity_type>> DEFAULT [];
DEFINE FIELD IF NOT EXISTS created_at ON relation_type TYPE datetime DEFAULT time::now();

DEFINE INDEX IF NOT EXISTS relation_type_name ON relation_type FIELDS name UNIQUE;

-- ---------------------------------------------------------------- property
-- ONE property table, owned by either an entity type or a relationship type.
-- Relationships have properties too, and a relationship property is the same
-- thing as an entity property: a name, a kind, whether it is required. Two
-- near-identical tables would be two validators that drift.

DEFINE TABLE IF NOT EXISTS property SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS owner    ON property TYPE record<entity_type | relation_type>;
DEFINE FIELD IF NOT EXISTS name     ON property TYPE string ASSERT $value != "";
-- One of: string, text, int, float, bool, datetime, url. Mirrored by
-- `PropertyKind` in crates/rssa-core/src/entity.rs, which is the validator.
DEFINE FIELD IF NOT EXISTS kind     ON property TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS required ON property TYPE bool DEFAULT false;
DEFINE FIELD IF NOT EXISTS many     ON property TYPE bool DEFAULT false;
-- Binds this property to one of `object`'s indexed columns, so it is queryable
-- and searchable. NONE means it lives in the row's flexible `properties` bag
-- and is not indexed.
--
-- The set of bindable columns is fixed by the migration that defines `object`.
-- A type CHOOSES among them and can never create one — which is what lets an
-- agent add a type with no DDL while queries stay indexed. A binding naming a
-- column that has no DEFINE FIELD would be dropped in silence by SCHEMAFULL,
-- so `Column` in rssa-core is a closed enum and a guard test asserts the two
-- agree.
DEFINE FIELD IF NOT EXISTS column   ON property TYPE option<string>;
-- Properties are ORDERED. Not a display detail: this is the order the Rules
-- pane lists them in, the order an object renders in, and the order `identity`
-- composes in. A set would have made all three arbitrary.
DEFINE FIELD IF NOT EXISTS position ON property TYPE int DEFAULT 0;

DEFINE INDEX IF NOT EXISTS property_unique ON property FIELDS owner, name UNIQUE;
DEFINE INDEX IF NOT EXISTS property_order  ON property FIELDS owner, position;
