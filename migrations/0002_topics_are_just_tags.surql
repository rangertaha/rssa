-- Topics lost their rule engine: a topic is a label a person applies, and
-- nothing derives one any more.
--
-- The column is removed rather than left in place because a SCHEMAFULL table
-- with a field no code reads is the "declared and never consumed" shape this
-- project has spent a lot of effort making unrepresentable. Existing rules are
-- discarded, which is the point of the change; the topics themselves, and every
-- item already tagged with one, are untouched.
REMOVE FIELD IF EXISTS rules ON topic;

-- A topic is a name and a description now. Existing topics keep their name and
-- everything tagged with them; the description starts empty.
DEFINE FIELD IF NOT EXISTS description ON topic TYPE option<string>;
