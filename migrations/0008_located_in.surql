-- Where a site or a page is, geographically.
--
-- A news website belongs somewhere: Le Monde is Parisian, the Manchester
-- Evening News is not merely English. That is a fact about the publisher rather
-- than about any article it prints, and it is what makes "news from this city"
-- a query rather than a full-text guess.
--
-- The endpoint is an `object` of kind `place`, not a string. A country name in
-- a column would be a string that cannot be related to anything: this way a
-- place found by extracting an article is the SAME record a site is based in,
-- so "every publisher in this country" and "every article about it" meet at one
-- node.
--
-- `IN domain | uri` because both are worth locating and for different reasons.
-- A domain is where the publisher is. A URI can be narrower — a local paper's
-- `/manchester` section covers a city its national front page does not — and
-- that narrowing is exactly the kind of thing a crawl discovers.

DEFINE TABLE IF NOT EXISTS located_in TYPE RELATION IN domain | uri OUT object SCHEMAFULL;

-- What the relationship means. `based_in` is where the publisher sits;
-- `covers` is the ground it reports on. A local paper is both, for the same
-- city. A wire service is based in one capital and covers a continent, and
-- collapsing the two would lose that difference entirely.
DEFINE FIELD IF NOT EXISTS role ON located_in TYPE string DEFAULT "based_in"
    ASSERT $value IN ["based_in", "covers"];

-- How sure we are. A place taken from a site's own "about" markup is certain;
-- one inferred from a TLD or a dateline is not, and a reader filtering by
-- country deserves to know which they are looking at.
DEFINE FIELD IF NOT EXISTS confidence ON located_in TYPE float DEFAULT 1.0;

-- Who said so: `system` for something rssa worked out, an agent id otherwise.
-- Same shape as `same_as` will use, for the same reason — a claim about the
-- world should record its source so a wrong one can be found.
DEFINE FIELD IF NOT EXISTS asserted_by ON located_in TYPE string DEFAULT "system";
DEFINE FIELD IF NOT EXISTS created_at  ON located_in TYPE datetime DEFAULT time::now();

-- The same claim twice is one claim. Re-crawling a site's about page is the
-- expected case, not an error.
DEFINE INDEX IF NOT EXISTS located_in_edge ON located_in FIELDS in, out, role UNIQUE;
DEFINE INDEX IF NOT EXISTS located_in_role ON located_in FIELDS role;

-- NOTE: that the OUT record is specifically a `place` is enforced in Rust, by
-- the same `Catalog::edge` constructor that checks every other typed edge. The
-- database can say "an object" because objects are one table; it cannot say
-- "an object whose kind is place", because kinds are rows rather than tables.
