-- A domain records the language it publishes in.
--
-- rssa is a global news service, and until now the only language it knew about
-- was whatever the `language` stage detected per article. That is the right
-- answer for an article and the wrong one for a site: a reader wants to filter
-- by language before anything has been fetched, and the detector does better
-- when it has a prior.
--
-- BCP-47: `en`, `fr`, `pt-BR`. NONE means unknown, which is not the same as
-- English — the distinction the old schema could not make.
DEFINE FIELD IF NOT EXISTS lang ON domain TYPE option<string>;

-- Listing every French site is a filter a reader will actually use.
DEFINE INDEX IF NOT EXISTS domain_lang ON domain FIELDS lang;

-- ------------------------------------------------------------------ search
-- Fold accents before indexing, so `Michele` finds `Michèle` and `Koln` finds
-- `Köln`.
--
-- This is the one multi-language improvement that is unambiguously right. The
-- one that is NOT here is per-language stemming, and the reason is a real
-- constraint rather than an oversight: a FULLTEXT index binds ONE analyzer to
-- one field, so a single index cannot stem French rows as French and German
-- rows as German. SurrealDB has snowball for Dutch, English, French, German,
-- Italian, Russian and Spanish; using them means an index per language, and
-- deciding which one a query should consult. That is a design decision, not a
-- migration, and it is written up rather than guessed at.
--
-- OVERWRITE rather than IF NOT EXISTS: the analyzer already exists from 0001,
-- so the latter would silently do nothing — the same class of quiet no-op that
-- cost `source.weight`.
DEFINE ANALYZER OVERWRITE rssa_en
    TOKENIZERS class
    FILTERS lowercase, ascii, snowball(english);
