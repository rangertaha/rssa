-- Two things an entity-relationship model has that a bare typed graph does not.
--
-- == Shared properties
--
-- `organization.name` and `place.name` were the same three lines written twice
-- — same name, same kind, same column — and nothing said so. Two copies of one
-- definition are two things to keep in step, and the one that drifts is always
-- the second: a `name` bound to `title` on one type and to nothing on another
-- reads identically in a diff and behaves completely differently, because only
-- one of them is searchable.
--
-- A shared property is declared once and USED by several types. `kind` and
-- `column` live on the shared declaration and a use cannot override them —
-- those are exactly what must agree. `required` and `many` stay on the use,
-- because those legitimately differ: an article must have a name, a place may
-- not know its own.
--
-- This is Foundry's *shared property*, and it is also why
-- `person.full_name → Column::Title` reads badly: with one shared `name` there
-- is no second declaration to disagree with the first.
--
-- == Cardinality
--
-- `relation_type` said which types an edge may connect and nothing about how
-- many. So "an article has exactly one publisher" was unsayable, and five
-- `published_by` edges from one article were accepted — the only reason it
-- never happened is that promotion writes one.
--
-- Enforced in `Links::relate`, which refuses rather than replaces: a second,
-- different publisher means the sources disagree, and quietly overwriting the
-- first hides that.
--
-- `many_to_many` is the default because it is the only value that refuses
-- nothing, and a cardinality asserted wrongly rejects true data.

DEFINE TABLE IF NOT EXISTS shared_property SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS name        ON shared_property TYPE string ASSERT $value != "";
DEFINE FIELD IF NOT EXISTS kind        ON shared_property TYPE string;
DEFINE FIELD IF NOT EXISTS column      ON shared_property TYPE option<string>;
DEFINE FIELD IF NOT EXISTS description ON shared_property TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at  ON shared_property TYPE datetime DEFAULT time::now();
DEFINE INDEX IF NOT EXISTS shared_property_name ON shared_property FIELDS name UNIQUE;

-- A property row that USES a shared declaration rather than making its own.
DEFINE FIELD IF NOT EXISTS shared ON property TYPE bool DEFAULT false;

DEFINE FIELD IF NOT EXISTS cardinality ON relation_type TYPE string DEFAULT "many_to_many";
