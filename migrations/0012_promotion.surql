-- Deterministic promotion, declared on the relationship.
--
-- `from_property` says which property of the SOURCE object this edge is built
-- from: `authored_by` reads `article.author`, so an article whose author reads
-- "Paul Adams" becomes a `person` named Paul Adams and an edge to it.
--
-- It lives on the relationship rather than in a table the pipeline keeps,
-- because a table is correctness by remembering — add a relationship, forget
-- the entry, and you have an edge nothing ever creates with nothing to say so.
-- The catalog is editable at runtime, so an agent declaring a relationship gets
-- promotion for it without a release.
--
-- `option<string>`, because most relationships do not promote and must not:
-- `mentions` comes out of the article's text, which is a model call and
-- therefore a job, not something the pipeline may ever wait on.

DEFINE FIELD IF NOT EXISTS from_property ON relation_type TYPE option<string>;
