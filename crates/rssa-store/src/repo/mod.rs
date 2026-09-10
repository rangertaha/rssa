//! Repositories — the only place SurrealQL is written.

mod catalog;
mod classifiers;
mod domains;
mod events;
mod job_runs;
mod links;
mod mappings;
mod objects;
mod observations;
mod promote;
mod rules;
mod runs;
mod subscriptions;
mod topics;
mod uris;

pub use catalog::CatalogRepo;
pub use classifiers::Classifiers;
pub use domains::{DomainFilter, DomainKey, Domains};
pub use events::Events;
pub use job_runs::{JobRun, JobRuns, JobStatus};
pub use links::{Link, Links};
pub use mappings::{Classified, Mappings, Scope};
pub use objects::{ObjectFilter, Objects, SearchHit, Stored, Upserted};
pub use observations::{hour_of_week, Delta, Folded, Observation, Observations, HOURS_PER_WEEK};
pub use promote::{Promoted, Promotions};
pub use rules::Rules;
pub use runs::Runs;
pub use subscriptions::Subscriptions;
pub use topics::Topics;
pub use uris::{UriUpdate, Uris};

use rssa_core::Error;

/// Every edge table with `object` at either end.
///
/// # What this is, and what it is NOT
///
/// It is **not** load-bearing for orphan edges. SurrealDB 3.2 does cascade a
/// `RELATION` when an endpoint record is deleted — measured, not assumed:
/// `relation_edges_are_cascaded_by_the_database` creates an edge, deletes the
/// record, and finds the edge gone. Several comments in this crate assert the
/// opposite; they were wrong, and the tests written to hold them up passed
/// against a version of the code with the edge deletes removed, which is how a
/// wrong belief survives having a test.
///
/// The `DELETE`s stay as defence in depth — the behaviour is not something the
/// schema states, and a database upgrade that changed it would otherwise
/// corrupt the graph silently — and the pinning test is what turns that from a
/// hope into a thing the suite would notice.
///
/// What the LIST is for is different and is a real problem: four cascades each
/// named the edge tables by hand, and they had already drifted apart.
/// `prune_before` deleted `link` and `tagged`; `Objects::delete` deleted only
/// `link` while its doc comment said "every edge touching it"; nothing anywhere
/// deleted `located_in`. Whichever of those is right, four of them cannot be.
/// `cascades_cover_every_edge_table` reads the migration and fails the build if
/// a `TYPE RELATION` table with an `object` endpoint is missing here, so they
/// cannot drift again.
pub(crate) const OBJECT_EDGES: &[&str] = &["link", "tagged", "located_in", "found"];

/// Every table carrying a `record<uri>` that a URI's deletion must take with it.
///
/// **This one IS load-bearing.** A record link is not an edge and is not
/// cascaded by anything — same measurement, opposite result: delete a URI and
/// its `subscription` row is still there. Two tables were missing from the
/// cascade and the consequence was not inert. `Subscriptions::expiring_before`
/// keeps returning the row, so the WebSub sweep re-subscribes to the publisher's
/// hub for ever, for a feed the user deleted — and every delivery it provokes
/// issues a fetch for a URI record that no longer exists. The stale
/// `observation` rows likewise keep feeding the scheduler's fold.
///
/// `object` is deliberately absent: it is deleted explicitly, and its edges go
/// with it.
pub(crate) const URI_DEPENDENTS: &[&str] = &["rule", "run", "observation", "subscription", "event"];

/// `DELETE` for every edge table touching the one object `record` names.
///
/// Both ends are always checked: an edge table is asymmetric (`tagged` is
/// `IN object OUT topic`), so the end that cannot match simply matches
/// nothing, and testing both is what lets one list serve every table without
/// each caller knowing which way round it is.
pub(crate) fn edges_touching_one(record: &str) -> String {
    let mut out: String = OBJECT_EDGES
        .iter()
        .map(|table| {
            format!(
                "DELETE {table} WHERE in = {record} OR out = {record};
"
            )
        })
        .collect();
    out.push_str(&mapping_rows_of(record));
    out
}

/// What an object's deletion does to the `mapping` rows that refer to it.
///
/// Not an edge, so the edge list cannot carry it; emitted from the same two
/// helpers so a cascade cannot forget it. A row whose TARGET goes loses the
/// thing its label was about, and goes with it; a row that merely saw the
/// value on the object keeps its lesson and forgets the object.
fn mapping_rows_of(record: &str) -> String {
    format!(
        "DELETE mapping WHERE target = {record};
         UPDATE mapping SET sources -= {record} WHERE sources CONTAINS {record};
"
    )
}

/// `DELETE` for every edge table touching any object in the array `var`
/// holds — one `DELETE` per object, in a `FOR` loop.
///
/// Not `WHERE in IN $var`. That spelling parses, runs, reports no error and
/// deletes nothing — measured, and pinned by
/// `an_edge_delete_by_membership_of_in_deletes_nothing`. Every cascade used to
/// emit it, and the edges went only because the database cascades a
/// `RELATION` when its endpoint is deleted: the "defence in depth" was the
/// no-op and the behaviour it was defending against depending on was the
/// thing doing the work. A helper that renders the working form means the
/// inert spelling has no producer left.
pub(crate) fn edges_touching_each(var: &str) -> String {
    let mut deletes: String = OBJECT_EDGES
        .iter()
        .map(|table| format!("DELETE {table} WHERE in = $each OR out = $each; "))
        .collect();
    deletes.push_str(&mapping_rows_of("$each"));
    format!(
        "FOR $each IN {var} {{ {deletes}}};
"
    )
}

/// Every table carrying an OPTIONAL `record<uri>` that a URI's deletion
/// clears rather than deletes.
///
/// A `mapping` row is a reviewed lesson — "on this site, this byline meant
/// that person" — and deleting the site should not un-teach it: the vote and
/// exact-match features work across sites. So the reference is cleared and
/// the row stays. The guard beside `URI_DEPENDENTS` checks this list against
/// the schema the same way.
pub(crate) const URI_DETACHED: &[&str] = &["mapping"];

/// `UPDATE … SET uri = NONE` for every table in [`URI_DETACHED`].
pub(crate) fn uri_detach(predicate: &str) -> String {
    URI_DETACHED
        .iter()
        .map(|table| {
            format!(
                "UPDATE {table} SET uri = NONE WHERE uri {predicate};
"
            )
        })
        .collect()
}

/// `DELETE` for every table that hangs off the URIs `predicate` selects.
pub(crate) fn uri_dependents(predicate: &str) -> String {
    URI_DEPENDENTS
        .iter()
        .map(|table| {
            format!(
                "DELETE {table} WHERE uri {predicate};
"
            )
        })
        .collect()
}

/// Delete, from the objects in `candidates`, those that nothing holds.
///
/// An object is held by a `found` edge (a URI's crawl reached it) or by a
/// `link` from another object (an article's `authored_by` to the person it
/// named). Both are checked, in two passes: deleting an article in the first
/// releases the person it linked to, and the second pass takes them. Two is
/// as deep as anything rssa writes links — promotion goes one hop — and a
/// deeper chain an agent asserted leaves its far end unreferenced rather than
/// wrongly deleted, which is the safe side.
///
/// Both cascades route through here rather than each keeping a copy of the
/// rule: `Uris::delete` and `Domains::delete_cascade` had already drifted
/// once, and the second was written with a `DELETE … WHERE in IN $ids` that
/// silently deletes nothing. `$candidates` must be a `LET` variable holding
/// an array of object ids; the statements it expands to are meant for
/// `atomic`.
///
/// Known limit: two unfound objects that link to each other hold each other
/// up, and are never released. Nothing rssa writes today produces such a
/// cycle — `same_as` is declared and no job asserts it yet — and the cost is
/// a leak rather than a wrong deletion. When a resolution job lands, this is
/// where the reachability has to become transitive.
pub(crate) fn sweep_unheld(candidates: &str) -> String {
    // The candidates and what they link to. A person the deleted feed's
    // article named may have been found by a feed deleted earlier and kept
    // then only because this article linked to them — so the article going
    // is what releases them, and they must be looked at now.
    //
    // `SELECT … FROM link WHERE in IN …` rather than a `->link->` traversal:
    // the traversal spelling is what `the_catalog_gate_is_the_only_door`
    // fences off to the links repository, and a text scan cannot tell a read
    // from a write. (A `SELECT` with `in IN $array` does return the right
    // rows; it is `DELETE` with that predicate that silently does nothing.)
    let mut out = format!(
        "LET $reach = array::distinct(array::concat(
             {candidates},
             (SELECT VALUE out FROM link WHERE in IN {candidates})));
"
    );
    for pass in 0..2 {
        out.push_str(&format!(
            "LET $unheld{pass} = (SELECT VALUE id FROM $reach
                 WHERE array::len(<-found<-uri) = 0 AND array::len(<-link) = 0);
             {edges}
             DELETE object WHERE id IN $unheld{pass};
",
            edges = edges_touching_each(&format!("$unheld{pass}")),
        ));
    }
    out
}

/// Wrap dependent statements so they commit together or not at all.
///
/// SurrealDB runs each statement of a multi-statement query in **its own
/// transaction** unless an explicit `BEGIN`/`COMMIT` says otherwise, and a
/// statement that errors does not stop the ones after it — the crate relies on
/// exactly that independence elsewhere, via `take_errors()`. For a cascade that
/// is the wrong default and it was silently in force:
///
/// `Uris::delete` sent four statements — delete the items, delete the runs,
/// detach the children, delete the URI. If the first hit a write conflict
/// with the ingest pipeline (which is precisely when a delete is contended),
/// the other three still committed. The source was gone and its items were
/// still there, each pointing at a record that no longer existed: invisible to
/// every query that filters by feed, counted against nothing, and removable
/// only by retention. `Topics::delete` had the same shape with the worse
/// ordering — a failed detach still deleted the topic, leaving items carrying
/// the id of a topic that does not exist, which the data model says cannot
/// happen.
///
/// Any `query()` with more than one statement in this crate goes through here.
/// `a_multi_statement_query_is_atomic` in the store's tests walks the URI
/// and fails if one does not, because "remember to wrap it" is exactly the kind
/// of instruction that gets forgotten by the third cascade.
pub(crate) fn atomic(statements: &str) -> String {
    debug_assert!(
        statements.matches(';').count() > 1,
        "atomic() is for dependent statements; a single statement is already \
         atomic and wrapping it only adds round trips"
    );
    format!("BEGIN;\n{statements}\nCOMMIT;")
}

/// Map a SurrealDB error into the framework's error type.
/// Every error a failed transaction reported, in statement order.
///
/// A transaction that fails produces one entry per statement, not one error:
///
/// ```text
/// 1  The query was not executed due to a failed transaction
/// 2  The query was not executed due to a failed transaction
/// 3  An error occurred: no such topic          <- the THROW
/// 4  The query was not executed due to a cancelled transaction
/// 5  Cannot COMMIT: the transaction was aborted due to a prior error
/// ```
///
/// `Response::check()` surfaces whichever it finds first, which is usually one
/// of the wrappers — so "no such topic", a 400, reached the caller as "failed
/// transaction", which reads like the database being broken.
///
/// **This returns all of them and lets the caller ask its own question**, and
/// that is the point rather than a convenience. Two earlier versions picked a
/// single message and both were wrong intermittently: choosing by lowest
/// statement index picks a wrapper, because the statements *before* the failure
/// are reported too; choosing by excluding the wrapper's wording depends on
/// wording that varies with which statement lost the race. The error map is a
/// `HashMap`, so any "pick one" rule that is not total is a coin flip — and a
/// coin flip is how a duplicate edge came to be reported as newly created about
/// half the time.
pub(crate) fn failures(errors: std::collections::HashMap<usize, surrealdb::Error>) -> Vec<String> {
    let mut out: Vec<(usize, String)> = errors
        .into_iter()
        .map(|(at, e)| (at, e.to_string()))
        .collect();
    out.sort_by_key(|(at, _)| *at);
    out.into_iter().map(|(_, m)| m).collect()
}

/// The message a `THROW` carries, out of [`failures`].
///
/// `An error occurred: ` is the prefix SurrealDB puts on a thrown value, and it
/// is the only marker in the list that is not wording chosen for a wrapper.
pub(crate) fn thrown(messages: &[String]) -> Option<&str> {
    /// What SurrealDB prefixes a `THROW`'s message with.
    const THROWN: &str = "An error occurred: ";
    messages.iter().find_map(|m| m.strip_prefix(THROWN))
}

/// The best sentence to hand an operator out of [`failures`].
///
/// A `THROW` if there was one — those are written for a person to read —
/// otherwise everything, joined. Joining rather than picking is deliberate: the
/// wrappers are noise, but a rule for telling them apart is exactly what kept
/// being wrong, and a slightly noisy error beats a randomly chosen one.
pub(crate) fn failure_message(messages: &[String]) -> String {
    match thrown(messages) {
        Some(message) => message.to_string(),
        None => messages.join("; "),
    }
}

pub(crate) fn db_err(context: &str, e: impl std::fmt::Display) -> Error {
    Error::store(format!("{context}: {e}"))
}

/// True when the error is a unique-index violation.
///
/// The item exporter relies on this: inserting an item whose fingerprint is
/// already stored is the *expected* outcome on every poll of an unchanged feed,
/// and must be counted as a duplicate rather than reported as a failure.
pub(crate) fn is_unique_violation(message: &str) -> bool {
    message.contains("already contains")
}

/// True when the store lost a race and says so.
///
/// SurrealDB's message ends "This transaction can be retried", which is exactly
/// what it means: two writers touched one row and one of them has to go again.
fn is_write_conflict(message: &str) -> bool {
    message.contains("Transaction conflict") || message.contains("write conflict")
}

/// Run a write that races the engine, retrying a lost race.
///
/// **For writes a person asked for that touch a row a lane also writes.** The
/// engine is always writing: the scheduler persists `next_run` on every tick,
/// the bookkeeper writes health after every fetch, the ingest lane inserts
/// items. A `PATCH /feeds/{id}` landing at the same moment lost the race and
/// the caller got a 500 saying "There was a problem with the key-value store" —
/// for a request that was correct and would have succeeded a millisecond
/// earlier. The end-to-end suite caught this as a flaky test, which is the same
/// thing a user sees as an occasional inexplicable failure.
///
/// Not for the lanes themselves: they have their own retry semantics — a run
/// that loses a race is reported and comes round again on the schedule.
pub(crate) async fn retrying<T, F, Fut>(what: &str, mut op: F) -> rssa_core::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = rssa_core::Result<T>>,
{
    /// Enough for the contention that actually happens — the competing writer
    /// is a single tick or a single fetch, not a sustained load.
    const ATTEMPTS: u32 = 4;

    let mut attempt = 0;
    loop {
        match op().await {
            Err(e) if attempt < ATTEMPTS && is_write_conflict(&e.to_string()) => {
                attempt += 1;
                tracing::debug!(what, attempt, "retrying after a write conflict: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(10 * attempt as u64)).await;
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod cascade_lists {
    //! The lists above must match the schema, or a cascade misses a table.
    //!
    //! This is the class test for `OBJECT_EDGES` and `URI_DEPENDENTS`. Neither
    //! can be derived at runtime — the schema is SQL text applied to the
    //! database, and nothing in Rust knows what tables it defines — so the
    //! lists are written by hand and this reads the migration to check them.
    //!
    //! Both directions matter. A table in the schema and missing from a list is
    //! the defect that shipped: a deleted feed kept re-subscribing to its
    //! WebSub hub for ever, because `subscription` was not in `URI_DEPENDENTS`.
    //! A table in a list and missing from the schema is the OTHER defect this
    //! codebase has shipped — `DELETE item` naming a table a migration had
    //! removed, which aborts the whole transaction, so deleting a feed silently
    //! did nothing at all.

    use super::{OBJECT_EDGES, URI_DEPENDENTS, URI_DETACHED};

    const SCHEMA: &str = include_str!("../../../../migrations/0001_init.surql");

    /// Every `DEFINE TABLE x TYPE RELATION IN … OUT …` with `object` at an end.
    fn edge_tables_in_schema() -> Vec<String> {
        SCHEMA
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("DEFINE TABLE ")?;
                let (name, rest) = rest.split_once(' ')?;
                let rest = rest.strip_prefix("TYPE RELATION ")?;
                // `IN domain | uri OUT object` — either side may be a union.
                rest.contains("object").then(|| name.to_string())
            })
            .collect()
    }

    /// Every table with a `uri` field of type `record<uri>`.
    fn uri_referencing_tables() -> Vec<String> {
        SCHEMA
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("DEFINE FIELD uri ON ")?;
                let (name, rest) = rest.split_once(' ')?;
                rest.starts_with("TYPE record<uri>")
                    .then(|| name.to_string())
            })
            .collect()
    }

    /// Tables whose `uri` is `none | record<uri>`: a reference the row can
    /// live without.
    fn uri_optional_tables() -> Vec<String> {
        SCHEMA
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("DEFINE FIELD uri ON ")?;
                let (name, rest) = rest.split_once(' ')?;
                rest.starts_with("TYPE none | record<uri>")
                    .then(|| name.to_string())
            })
            .collect()
    }

    #[test]
    fn a_uri_delete_clears_every_optional_reference_to_it() {
        let found = uri_optional_tables();
        assert!(
            !found.is_empty(),
            "the schema scan found no `none | record<uri>` field, so it would \
             pass vacuously"
        );
        for table in &found {
            assert!(
                URI_DETACHED.contains(&table.as_str()),
                "`{table}.uri` is an optional link to a URI and `{table}` is in \
                 neither URI_DETACHED nor URI_DEPENDENTS, so deleting a URI leaves \
                 rows pointing at a record that is gone"
            );
        }
        for listed in URI_DETACHED {
            assert!(
                found.contains(&listed.to_string()),
                "URI_DETACHED names `{listed}`, which has no optional `record<uri>` \
                 field in the schema"
            );
        }
    }

    #[test]
    fn cascades_cover_every_edge_table() {
        let found = edge_tables_in_schema();
        assert!(
            found.len() >= 2,
            "the schema scan found {found:?}, so it is no longer matching \
             `DEFINE TABLE … TYPE RELATION` and would pass vacuously"
        );

        for table in &found {
            assert!(
                OBJECT_EDGES.contains(&table.as_str()),
                "`{table}` is an edge table with an `object` endpoint and is not in \
                 OBJECT_EDGES, so every cascade leaves its edges behind, pointing at \
                 records that no longer exist"
            );
        }
        for listed in OBJECT_EDGES {
            assert!(
                found.contains(&listed.to_string()),
                "OBJECT_EDGES names `{listed}`, which the schema does not define. A \
                 `DELETE` naming a missing table aborts the whole transaction, so \
                 every cascade would silently delete nothing at all"
            );
        }
    }

    #[test]
    fn a_uri_delete_covers_everything_that_points_at_it() {
        let found = uri_referencing_tables();
        assert!(
            found.len() >= 4,
            "the schema scan found {found:?}, so it is no longer matching \
             `DEFINE FIELD uri ON … TYPE record<uri>` and would pass vacuously"
        );

        for table in &found {
            // `object` is deleted explicitly, after its own edges are cleared.
            if table == "object" {
                continue;
            }
            assert!(
                URI_DEPENDENTS.contains(&table.as_str()),
                "`{table}.uri` is a link to a URI and `{table}` is not in \
                 URI_DEPENDENTS, so deleting a URI leaves those rows pointing at a \
                 record that is gone. For `subscription` that is not even inert: the \
                 WebSub sweep keeps re-subscribing to the hub for ever"
            );
        }
        for listed in URI_DEPENDENTS {
            assert!(
                found.contains(&listed.to_string()),
                "URI_DEPENDENTS names `{listed}`, which has no `record<uri>` field in \
                 the schema — and a `DELETE` naming a table that does not exist aborts \
                 the transaction it is in"
            );
        }
    }

    #[test]
    fn the_generated_statements_check_both_ends() {
        let one = edges_touching_one("type::record($tb, $id)");
        let each = edges_touching_each("$doomed");
        for table in OBJECT_EDGES {
            assert!(
                one.contains(&format!(
                    "DELETE {table} WHERE in = type::record($tb, $id) OR out = type::record($tb, $id);"
                )),
                "`{table}` must be cleared from both ends: the tables are asymmetric \
                 (`tagged` is IN object OUT topic, `located_in` is OUT object), and \
                 checking one end only works for `link`"
            );
            assert!(
                each.contains(&format!("DELETE {table} WHERE in = $each OR out = $each;")),
                "the many form must delete per object, inside a FOR: `in IN $array` \
                 deletes nothing"
            );
        }
        assert!(each.starts_with("FOR $each IN $doomed {"));
        assert!(
            !each.contains(" IN $doomed OR"),
            "the inert membership spelling must have no producer"
        );
    }

    use super::{edges_touching_each, edges_touching_one};
}

#[cfg(test)]
mod cascade_behaviour {
    //! What the DATABASE does when a record is deleted, measured rather than
    //! assumed.
    //!
    //! Several comments in this crate asserted that SurrealDB does not cascade
    //! a `RELATION`, and cascades were written — and reasoned about — on that
    //! basis. It is not true of 3.2, and the two tests here are the difference
    //! between knowing that and believing it: the first pins the behaviour the
    //! edge deletes are redundant against, the second pins the behaviour the
    //! `URI_DEPENDENTS` list exists BECAUSE of.
    //!
    //! Both are worth having precisely because they disagree. "The database
    //! cleans up after you" is true for one kind of reference and false for the
    //! other, and no comment survives that distinction reliably.

    use crate::Store;

    /// Rows of `tagged`, straight from the database.
    async fn edges(store: &Store) -> usize {
        store
            .db()
            .query("SELECT id FROM tagged")
            .await
            .expect("querying edges")
            .take::<Vec<serde_json::Value>>(0)
            .expect("decoding edges")
            .len()
    }

    /// `DELETE <edge> WHERE in IN $ids` deletes nothing. `in = $id` does.
    ///
    /// Measured, because it is the kind of thing that survives review: the
    /// statement parses, runs, and reports no error. `Domains::delete` was
    /// first written with the membership form, and every object the site
    /// had found kept its edges, looked still-held, and survived the delete.
    /// If this ever starts failing on the first assertion, the database has
    /// fixed it and the `FOR` loops in the cascades can go.
    #[tokio::test]
    async fn an_edge_delete_by_membership_of_in_deletes_nothing() {
        use rssa_core::entity::PropertyValue;
        use rssa_core::model::FetchableUrl;
        use std::collections::BTreeMap;

        let store = Store::memory().await.expect("an in-memory store");
        let url = url::Url::parse("https://x.example/a").expect("a url");
        let uri = store
            .uris()
            .create(
                &FetchableUrl::of(&url).expect("fetchable"),
                vec!["feed".into()],
                vec!["@hourly".into()],
                None,
                Default::default(),
            )
            .await
            .expect("creating a uri");
        // Through the one door, as every object is; `insert` sights it from
        // the URI, which is the `found` edge under measurement.
        let typed = store
            .types()
            .object(
                "article",
                BTreeMap::from([
                    ("title".to_string(), PropertyValue::Text("t".into())),
                    (
                        "url".to_string(),
                        PropertyValue::Text("https://x.example/a".into()),
                    ),
                ]),
            )
            .expect("a valid article");
        store
            .objects()
            .insert(
                &typed,
                &super::Stored {
                    uri: &uri.id,
                    key: "k",
                    provenance: &[],
                    property_source: &BTreeMap::new(),
                    extra: &BTreeMap::new(),
                },
            )
            .await
            .expect("storing")
            .expect("a new key stores");

        let mut res = store
            .db()
            .query(
                "LET $ids = (SELECT VALUE id FROM uri);
                 DELETE found WHERE in IN $ids;
                 SELECT count() FROM found GROUP ALL;
                 FOR $u IN $ids { DELETE found WHERE in = $u; };
                 SELECT count() FROM found GROUP ALL;",
            )
            .await
            .expect("running");
        let errors = crate::repo::failures(res.take_errors());
        assert!(errors.is_empty(), "{errors:?}");
        let after_membership: Vec<serde_json::Value> = res.take(2).expect("count");
        let after_loop: Vec<serde_json::Value> = res.take(4).expect("count");
        let count = |v: &[serde_json::Value]| v.first().and_then(|o| o["count"].as_i64());
        assert_eq!(
            count(&after_membership),
            Some(1),
            "the membership form deleted the edge — the database has changed, and \
             the cascades' FOR loops can be simplified"
        );
        assert_eq!(count(&after_loop), Some(0), "one URI at a time deletes it");
    }

    #[tokio::test]
    async fn relation_edges_are_cascaded_by_the_database() {
        use rssa_core::entity::PropertyValue;
        use rssa_core::model::FetchableUrl;
        use std::collections::BTreeMap;

        let store = Store::memory().await.expect("an in-memory store");
        let url = url::Url::parse("https://example.com/feed.xml").expect("a url");
        let uri = store
            .uris()
            .create(
                &FetchableUrl::of(&url).expect("fetchable"),
                vec!["feed".into()],
                vec!["@hourly".into()],
                None,
                Default::default(),
            )
            .await
            .expect("creating a uri");

        // Through the catalog, like every other write of an `object` — a raw
        // CREATE here would be the one door `the_catalog_gate_is_the_only_door`
        // exists to keep shut, and a test is not an exception to that.
        let typed = store
            .types()
            .object(
                "article",
                BTreeMap::from([
                    (
                        "title".to_string(),
                        PropertyValue::Text("A story".to_string()),
                    ),
                    (
                        "url".to_string(),
                        PropertyValue::Text("https://example.com/a".to_string()),
                    ),
                ]),
            )
            .expect("a valid article");
        let object = store
            .objects()
            .insert(
                &typed,
                &super::Stored {
                    uri: &uri.id,
                    key: "a",
                    provenance: &[],
                    property_source: &BTreeMap::new(),
                    extra: &BTreeMap::new(),
                },
            )
            .await
            .expect("storing")
            .expect("a new key stores");

        let topic = store
            .topics()
            .create("business", None)
            .await
            .expect("creating a topic");
        store
            .objects()
            .add_topic(&object, &topic.id, false, 1.0)
            .await
            .expect("tagging");
        assert_eq!(edges(&store).await, 1, "the edge exists to begin with");

        store
            .objects()
            .delete(&object)
            .await
            .expect("deleting the object");

        assert_eq!(
            edges(&store).await,
            0,
            "SurrealDB cascaded the edge with its endpoint. The `DELETE`              statements `edges_touching` generates are defence in depth against              this changing — if this test ever fails, they stop being redundant              and every cascade in the crate starts mattering again"
        );
    }

    #[tokio::test]
    async fn a_record_link_is_not_cascaded() {
        let store = Store::memory().await.expect("an in-memory store");
        store
            .db()
            .query(
                "CREATE uri:x SET url='https://example.com/feed.xml', domain=domain:x,
                     downloaders=['feed'], schedules=[];
                 CREATE subscription:s SET uri=uri:x, hub='https://hub.example',
                     topic='https://example.com/feed.xml', state='active', secret='s';",
            )
            .await
            .expect("setting up")
            .check()
            .expect("setting up");

        store
            .db()
            .query("DELETE uri:x")
            .await
            .expect("deleting the uri");

        let orphans: Vec<serde_json::Value> = store
            .db()
            .query("SELECT id FROM subscription")
            .await
            .expect("querying subscriptions")
            .take(0)
            .expect("decoding");

        assert_eq!(
            orphans.len(),
            1,
            "a `record<uri>` field is NOT a graph edge and nothing cleans it up              — which is why `URI_DEPENDENTS` has to name every table that              carries one. If this ever returns 0 the list can go, but until              then a cascade that forgets a table leaves it behind for ever"
        );
    }
}
