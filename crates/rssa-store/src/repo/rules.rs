//! Extraction rules, as records.
//!
//! ```text
//! DOMAIN            URI                    RULES
//! example.com  ──>  /feed.xml         ──>  <rule>…
//!              ──>  /sports/
//!              ──>  /politics/        ──>  <rule>… <rule>…
//! ```
//!
//! A domain has many URIs and a URI has many rules. Only the first of those was
//! a relation the database knew about: a rule was a JSON object inside
//! `uri.extract_rules`, an `array<object> FLEXIBLE`, which is unvalidated by
//! construction and unaddressable — "change the priority of this rule" was
//! read-modify-write of the whole array, and two agents doing it at once lost
//! one of the edits with no conflict and no error.
//!
//! # The tree
//!
//! A rule with children narrows the document, and its children run against what
//! it matched. That nesting is real and has to survive the round trip, so the
//! tree is flattened onto `rule.parent` and rebuilt on read. `position` orders
//! siblings, and it is load-bearing rather than cosmetic: equal priorities are
//! tried in declaration order, which is what makes "a rule set that sets no
//! priorities behaves as a plain ordered list" still true after a save.
//!
//! # Replace, not merge
//!
//! [`Rules::set`] deletes a URI's rules and writes the new ones. A rule has no
//! natural key — two `css` rules on `.byline` at different priorities are two
//! different rules and neither is an update of the other — so there is nothing
//! to merge on, and inventing one (by index, say) reorders somebody's chain the
//! first time they delete the second of three.

use crate::dto::{key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::{ExtractRule, RuleKind, UriId};
use rssa_core::Result;
use std::collections::HashMap;
use surrealdb::types::{RecordId, SurrealValue};

#[derive(Debug, Clone, SurrealValue)]
struct RuleRow {
    id: RecordId,
    uri: RecordId,
    parent: Option<RecordId>,
    position: i64,
    field: Option<String>,
    kind: String,
    value: String,
    priority: i64,
    validation: Option<String>,
    normalizer: Option<String>,
    target_kind: Option<String>,
    target_relation: Option<String>,
}

pub struct Rules<'a> {
    pub(crate) store: &'a Store,
}

impl Rules<'_> {
    /// Every rule of one URI, as the tree it was written as.
    pub async fn for_uri(&self, id: &UriId) -> Result<Vec<ExtractRule>> {
        Ok(self
            .for_uris(std::slice::from_ref(id))
            .await?
            .remove(id)
            .unwrap_or_default())
    }

    /// The rules of many URIs at once.
    ///
    /// One query for the whole set rather than one per URI. `Uris::list()` is
    /// how the scheduler loads every source at startup, so a per-row lookup
    /// there is eighteen thousand queries to answer a question that is one.
    pub async fn for_uris(&self, ids: &[UriId]) -> Result<HashMap<UriId, Vec<ExtractRule>>> {
        let mut out: HashMap<UriId, Vec<ExtractRule>> = HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }

        let records: Vec<RecordId> = ids
            .iter()
            .map(|i| RecordId::new(table::URI, i.0.as_str()))
            .collect();

        let mut res = self
            .store
            .db()
            .query("SELECT * FROM rule WHERE uri IN $uris ORDER BY uri, position")
            .bind(("uris", records))
            .await
            .map_err(|e| db_err("reading extraction rules", e))?;
        let rows: Vec<RuleRow> = res
            .take(0)
            .map_err(|e| db_err("reading extraction rules", e))?;

        // Grouped by URI, then assembled per URI. Children are attached by
        // walking the rows once and hanging each on its parent, which is why
        // the query orders by `position`: a child's place among its siblings is
        // its row order, and rebuilding out of order would silently reorder a
        // chain whose priorities are equal.
        let mut by_uri: HashMap<String, Vec<RuleRow>> = HashMap::new();
        for row in rows {
            by_uri.entry(key_of(&row.uri)).or_default().push(row);
        }
        for (uri, rows) in by_uri {
            out.insert(UriId::new(uri), assemble(&rows));
        }
        Ok(out)
    }

    /// Replace a URI's rules.
    ///
    /// Delete-then-write, in one transaction: a rule has no natural key, so
    /// there is nothing to merge on, and a partial replacement would leave a
    /// chain that is neither the old one nor the new one.
    pub async fn set(&self, id: &UriId, rules: &[ExtractRule]) -> Result<()> {
        let mut statements = vec!["DELETE rule WHERE uri = type::record($tb, $uri);".to_string()];
        let mut specs: Vec<serde_json::Value> = Vec::new();
        flatten(rules, None, &mut statements, &mut specs);

        let mut res = self
            .store
            .db()
            // Only wrapped when there is something to wrap. Clearing a URI's
            // rules is one `DELETE`, and `atomic` refuses a single statement —
            // rightly, since one statement is already atomic and wrapping it
            // only buys round trips.
            .query(if statements.len() > 1 {
                crate::repo::atomic(&statements.join("\n"))
            } else {
                statements.join("\n")
            })
            .bind(("tb", table::URI))
            .bind(("uri", id.0.clone()))
            .bind((
                "rules",
                crate::dto::json_to_value(&serde_json::Value::Array(specs)),
            ))
            .await
            .map_err(|e| db_err("setting extraction rules", e))?;

        // Not `check()`, which reports whichever of a failed transaction's
        // several errors it happens to find first — and for a transaction of
        // twenty statements that is reliably the useless wrapper "the query was
        // not executed due to a failed transaction", naming neither the
        // statement nor the rule. This is the same reasoning `Links::relate`
        // gives for asking the same question the same way.
        let failures = crate::repo::failures(res.take_errors());
        if !failures.is_empty() {
            return Err(db_err(
                "setting extraction rules",
                crate::repo::failure_message(&failures),
            ));
        }
        Ok(())
    }

    /// Move rules out of the legacy `uri.extract_rules` array and into rows.
    ///
    /// Runs at every open, and after the first successful pass it matches
    /// nothing and costs one scan of a small table. It is deliberately NOT part
    /// of migration 13: the migration and its version record commit together,
    /// so a crash halfway through a backfill inside it would leave the version
    /// recorded and the move half-done, with nothing to say so.
    ///
    /// Here instead it is idempotent and resumable. A URI is skipped if it
    /// already has rule rows, so a crash resumes rather than duplicating, and
    /// the array is cleared only once its rows exist — never the other way
    /// round, which is the ordering that loses somebody's rules.
    pub(crate) async fn backfill(&self) -> Result<u64> {
        #[derive(Debug, SurrealValue)]
        struct Legacy {
            id: RecordId,
            extract_rules: surrealdb::types::Value,
        }

        let mut res = self
            .store
            .db()
            .query("SELECT id, extract_rules FROM uri WHERE array::len(extract_rules) > 0")
            .await
            .map_err(|e| db_err("looking for rules to move", e))?;
        let rows: Vec<Legacy> = res
            .take(0)
            .map_err(|e| db_err("looking for rules to move", e))?;

        let mut moved = 0u64;
        for row in rows {
            let id = UriId::new(key_of(&row.id));
            if !self.for_uri(&id).await?.is_empty() {
                // Already has rows. Clear the array and move on: leaving both
                // populated is the two-sources-of-truth state this whole change
                // exists to remove.
                self.clear_legacy(&id).await?;
                continue;
            }

            let rules: Vec<ExtractRule> =
                crate::dto::decode_array(row.extract_rules, "uri.extract_rules");
            if rules.is_empty() {
                self.clear_legacy(&id).await?;
                continue;
            }

            self.set(&id, &rules).await?;
            self.clear_legacy(&id).await?;
            moved += 1;
        }

        if moved > 0 {
            tracing::info!(sources = moved, "moved extraction rules into records");
        }
        Ok(moved)
    }

    async fn clear_legacy(&self, id: &UriId) -> Result<()> {
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) SET extract_rules = []")
            .bind(("tb", table::URI))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("clearing the legacy rules array", e))?
            .check()
            .map_err(|e| db_err("clearing the legacy rules array", e))?;
        Ok(())
    }

    /// Drop every rule of a URI, for when the URI itself goes.
    ///
    /// `rule.uri` is `record<uri>` and SurrealDB does not cascade, so without
    /// this a deleted source leaves its rules behind: rows pointing at a record
    /// that no longer exists, invisible to every query that starts from a URI
    /// and removable by nothing.
    pub fn delete_statement() -> &'static str {
        "DELETE rule WHERE uri = type::record($tb, $id);"
    }
}

/// Turn a tree of rules into `CREATE` statements, parents before children.
///
/// One statement per rule, and ONE bound parameter for the lot: the values ride
/// in a JSON array and each statement reads its own element. The alternative —
/// a bind per field per rule — is six hundred parameters for a hundred-rule
/// site, named by string formatting, which is a lot of surface for a typo that
/// the database reports as a missing variable rather than as the wrong rule.
///
/// The statements are generated rather than looped in SurrealQL because a child
/// needs its parent's id, and `LET` into a variable the next statement uses is
/// the readable way to carry one.
fn flatten(
    rules: &[ExtractRule],
    parent: Option<usize>,
    statements: &mut Vec<String>,
    specs: &mut Vec<serde_json::Value>,
) {
    for (position, rule) in rules.iter().enumerate() {
        let me = specs.len();
        // Absent keys, not nulls. `field` and `validation` are `option<string>`
        // and JSON `null` arrives as SurrealDB `NULL`, which is a value and not
        // the absence of one — "Expected `none | string` but found `NULL`", and
        // the whole transaction aborts. A key that is simply not there reads
        // back as `NONE`, which is what `option` means.
        let mut spec = serde_json::Map::new();
        spec.insert("position".into(), (position as i64).into());
        spec.insert("kind".into(), rule.kind.as_str().into());
        spec.insert("value".into(), rule.value.clone().into());
        spec.insert("priority".into(), (rule.priority as i64).into());
        if let Some(field) = &rule.field {
            spec.insert("field".into(), field.clone().into());
        }
        if let Some(normalizer) = &rule.normalizer {
            spec.insert("normalizer".into(), normalizer.clone().into());
        }
        if let Some(validation) = &rule.validation {
            spec.insert("validation".into(), validation.clone().into());
        }
        if let Some(target) = &rule.target {
            spec.insert("target_kind".into(), target.kind.clone().into());
            spec.insert("target_relation".into(), target.relation.clone().into());
        }
        specs.push(serde_json::Value::Object(spec));

        let parent_expr = match parent {
            Some(p) => format!("$r{p}"),
            None => "NONE".to_string(),
        };
        statements.push(format!(
            "LET $r{me} = (CREATE rule SET uri = type::record($tb, $uri), \
             parent = {parent_expr}, position = $rules[{me}].position, \
             field = $rules[{me}].field, kind = $rules[{me}].kind, \
             value = $rules[{me}].value, priority = $rules[{me}].priority, \
             validation = $rules[{me}].validation,
             target_kind = $rules[{me}].target_kind, \
             target_relation = $rules[{me}].target_relation, \
             normalizer = $rules[{me}].normalizer RETURN VALUE id)[0];"
        ));

        flatten(&rule.rules, Some(me), statements, specs);
    }
}

/// Rebuild the tree from flat rows.
fn assemble(rows: &[RuleRow]) -> Vec<ExtractRule> {
    fn children(rows: &[RuleRow], parent: Option<&str>) -> Vec<ExtractRule> {
        rows.iter()
            .filter(|r| r.parent.as_ref().map(key_of).as_deref() == parent)
            .map(|r| ExtractRule {
                field: r.field.clone(),
                // An unparseable kind cannot happen through `set`, which writes
                // `RuleKind::as_str`. It can happen through a hand-edited row,
                // and a rule that silently becomes a `css` selector for a
                // regex someone wrote is worse than one that matches nothing.
                kind: RuleKind::parse(&r.kind).unwrap_or(RuleKind::Css),
                value: r.value.clone(),
                priority: r.priority as i32,
                validation: r.validation.clone(),
                normalizer: r.normalizer.clone(),
                target: match (&r.target_kind, &r.target_relation) {
                    (Some(kind), Some(relation)) => Some(rssa_core::model::RuleTarget {
                        kind: kind.clone(),
                        relation: relation.clone(),
                    }),
                    _ => None,
                },
                rules: children(rows, Some(&key_of(&r.id))),
            })
            .collect()
    }
    children(rows, None)
}
