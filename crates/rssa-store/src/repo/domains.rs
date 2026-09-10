//! Domain records — the roots of the `DOMAIN -> URI -> URI` tree.

use crate::dto::{table, DomainRow};

/// Every read of a domain, with its derived `object_count`.
///
/// The count is the number of DISTINCT objects the domain's URIs found — a
/// story every section feed carries is one object, whatever the per-URI counts
/// add up to. A projection, never a column: the per-URI counter was a column
/// with three writers that disagreed, and the per-domain total was the front
/// ends summing it. `DomainRow.object_count` is non-optional, so a read that
/// forgets this fails to decode rather than showing zero.
const SELECT_DOMAIN: &str = "SELECT *, \
     array::len(array::distinct(array::flatten( \
         (SELECT VALUE ->found->object FROM uri WHERE domain = $parent.id)))) AS object_count";

/// The same projection on a `CREATE` or `UPDATE`'s `RETURN` — see `RETURN_URI`
/// for why the two differ.
const RETURN_DOMAIN: &str = "RETURN *, \
     array::len(array::distinct(array::flatten( \
         (SELECT VALUE ->found->object FROM uri WHERE domain = $this.id)))) AS object_count";
use crate::repo::{atomic, db_err};
use crate::Store;
use rssa_core::model::{Domain, DomainId, UriId};
use rssa_core::{Error, Result};
use surrealdb::types::{Datetime, RecordId, SurrealValue};
use url::Url;

/// The key a `domain` record is identified by, derived from a URL.
///
/// This type exists because the key used to be derived by hand at every call
/// site, and the copies disagreed. `rssa feed create http://host:8099/feed.xml`
/// keyed the domain on `host` while `rssa feed scan http://host:8099/` keyed it
/// on `host:8099`, so one origin ended up as two records, per-domain totals
/// split across them, and `GET /api/v1/domains/host:8099` answered 404 for
/// feeds that plainly existed.
///
/// **The port is part of the key.** `example.com:8080` and `example.com` are
/// different origins serving different things, and rssa tracks what it fetches,
/// not what a registrar sold. The host is lowercased because hosts are
/// case-insensitive and a key that is not normalised is not a key.
///
/// [`DomainKey::of`] is the only way to make one, and [`Domains::ensure`] and
/// [`Domains::by_host`] take nothing else. That is deliberate: a new call site
/// cannot reach the domain table with a hand-rolled host string, so it cannot
/// reintroduce the disagreement. Derive the key here, or not at all.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DomainKey(String);

impl DomainKey {
    /// The domain key for a URL: its host, lowercased, plus the port when the
    /// URL carries one explicitly.
    ///
    /// A URL with no host — `mailto:`, `data:` — has no domain to key on, which
    /// is a bad request rather than a storage failure, so it is reported as
    /// [`Error::Invalid`] and reaches the caller as a 400.
    pub fn of(url: &Url) -> Result<DomainKey> {
        let host = url
            .host_str()
            .ok_or_else(|| Error::Invalid(format!("`{url}` has no host")))?
            .to_ascii_lowercase();

        Ok(DomainKey(match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host,
        }))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DomainKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// How to narrow a domain listing.
#[derive(Debug, Default, Clone)]
pub struct DomainFilter {
    /// A tag every returned domain must carry — `no-feed`, `country:gbr`.
    pub tag: Option<String>,
    /// A substring of the host.
    pub query: Option<String>,
    pub enabled: Option<bool>,
    /// Zero means every match.
    pub limit: usize,
    pub offset: usize,
}

pub struct Domains<'a> {
    store: &'a Store,
}

impl<'a> Domains<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub async fn list(&self) -> Result<Vec<Domain>> {
        self.list_filtered(&DomainFilter::default()).await
    }

    /// Domains, narrowed.
    ///
    /// It exists because a shipped installation knows about **sixteen thousand
    /// sites**, most of them with no feed yet, and an unfiltered list of those
    /// is not something anybody can read. Narrowing on the server rather than
    /// in the client is not ceremony: the alternative is fetching every row on
    /// every invocation of `rssa domain list` in order to throw most of them
    /// away.
    ///
    /// Each condition is a separate conjunct rather than a `($p = NONE OR …)`
    /// guard, for the reason set out in `docs/data-model.md`: SurrealDB only
    /// considers an index when the whole WHERE is a conjunction.
    pub async fn list_filtered(&self, filter: &DomainFilter) -> Result<Vec<Domain>> {
        let mut wheres: Vec<&str> = Vec::new();
        if filter.tag.is_some() {
            wheres.push("$tag IN tags");
        }
        if filter.query.is_some() {
            wheres.push("string::contains(host, $q)");
        }
        if let Some(enabled) = filter.enabled {
            wheres.push(if enabled {
                "enabled = true"
            } else {
                "enabled = false"
            });
        }

        let sql = format!(
            "{SELECT_DOMAIN} FROM domain{} ORDER BY host LIMIT $limit START $offset",
            if wheres.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", wheres.join(" AND "))
            }
        );

        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("tag", filter.tag.clone()))
            .bind(("q", filter.query.clone().unwrap_or_default().to_lowercase()))
            .bind((
                "limit",
                // Zero means "no limit" to a caller and "no rows" to the
                // database, which is the wrong way round for a default.
                if filter.limit == 0 {
                    i64::MAX
                } else {
                    filter.limit as i64
                },
            ))
            .bind(("offset", filter.offset as i64))
            .await
            .map_err(|e| db_err("listing domains", e))?;
        let rows: Vec<DomainRow> = res.take(0).map_err(|e| db_err("listing domains", e))?;
        Ok(rows.into_iter().map(Domain::from).collect())
    }

    /// How many domains match, ignoring paging.
    ///
    /// Separate from the page, because "showing 50 of 15,935" is the only thing
    /// that tells a reader their filter did anything.
    pub async fn count(&self, filter: &DomainFilter) -> Result<u64> {
        let mut wheres: Vec<&str> = Vec::new();
        if filter.tag.is_some() {
            wheres.push("$tag IN tags");
        }
        if filter.query.is_some() {
            wheres.push("string::contains(host, $q)");
        }
        if let Some(enabled) = filter.enabled {
            wheres.push(if enabled {
                "enabled = true"
            } else {
                "enabled = false"
            });
        }
        let sql = format!(
            "SELECT count() AS n FROM domain{} GROUP ALL",
            if wheres.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", wheres.join(" AND "))
            }
        );

        #[derive(SurrealValue)]
        struct CountRow {
            n: i64,
        }

        let mut res = self
            .store
            .db()
            .query(sql)
            .bind(("tag", filter.tag.clone()))
            .bind(("q", filter.query.clone().unwrap_or_default().to_lowercase()))
            .await
            .map_err(|e| db_err("counting domains", e))?;
        let row: Option<CountRow> = res.take(0).map_err(|e| db_err("counting domains", e))?;
        Ok(row.map(|r| r.n.max(0) as u64).unwrap_or(0))
    }

    pub async fn get(&self, id: &DomainId) -> Result<Option<Domain>> {
        let mut res = self
            .store
            .db()
            .query(format!("{SELECT_DOMAIN} FROM type::record($tb, $id)"))
            .bind(("tb", table::DOMAIN))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching a domain", e))?;
        let row: Option<DomainRow> = res.take(0).map_err(|e| db_err("fetching a domain", e))?;
        Ok(row.map(Domain::from))
    }

    pub async fn by_host(&self, key: &DomainKey) -> Result<Option<Domain>> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "{SELECT_DOMAIN} FROM domain WHERE host = $host LIMIT 1"
            ))
            .bind(("host", key.0.clone()))
            .await
            .map_err(|e| db_err("fetching a domain by host", e))?;
        let row: Option<DomainRow> = res.take(0).map_err(|e| db_err("fetching a domain", e))?;
        Ok(row.map(Domain::from))
    }

    /// Fetch the domain for a key, creating it if this is the first source
    /// under it. Called on every `rssa feed create`.
    pub async fn ensure(&self, key: &DomainKey) -> Result<Domain> {
        if let Some(existing) = self.by_host(key).await? {
            return Ok(existing);
        }
        let mut res = self
            .store
            .db()
            .query(format!(
                "CREATE domain SET host = $host, title = NONE, enabled = true,
                     tags = [], lang = NONE, created_at = $now {RETURN_DOMAIN}"
            ))
            .bind(("host", key.0.clone()))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("creating a domain", e))?;

        let row: Option<DomainRow> = match res.take(0) {
            Ok(row) => row,
            // Another task created it between our read and our write.
            Err(_) => {
                return self.by_host(key).await?.ok_or_else(|| {
                    rssa_core::Error::store(format!("domain `{key}` vanished after creation"))
                })
            }
        };
        row.map(Domain::from)
            .ok_or_else(|| rssa_core::Error::store("creating a domain returned no record"))
    }

    /// Create a domain with everything it should carry, in ONE statement.
    ///
    /// [`Self::ensure`] plus the three setters an import called afterwards.
    /// That path was a read and then three writes per domain, and a seed is
    /// sixteen thousand domains against a store that fsyncs every commit — four
    /// round trips each is four minutes of a user's first launch spent mostly
    /// waiting for the disk.
    ///
    /// Returns `None` when the domain already exists, so a caller can tell a
    /// create from an update without asking again.
    pub async fn create_full(
        &self,
        key: &DomainKey,
        title: Option<&str>,
        lang: Option<&str>,
        tags: &[String],
        enabled: bool,
    ) -> Result<Option<Domain>> {
        let mut q = self
            .store
            .db()
            .query(format!(
                "CREATE domain SET host = $host, title = $title, enabled = $enabled,
                     tags = $tags, lang = $lang, created_at = $now {RETURN_DOMAIN}"
            ))
            .bind(("host", key.0.clone()))
            .bind(("title", title.map(str::to_string)))
            .bind(("lang", lang.map(str::to_string)))
            .bind(("tags", tags.to_vec()))
            .bind(("enabled", enabled))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("creating a domain", e))?;

        // The unique index on `host` decides it, not a read beforehand: two
        // importers, or an import racing the crawl, would both see it missing.
        let errs = q.take_errors();
        if let Some((_, e)) = errs.into_iter().next() {
            let msg = e.to_string();
            if crate::repo::is_unique_violation(&msg) {
                return Ok(None);
            }
            return Err(db_err("creating a domain", msg));
        }

        let row: Option<DomainRow> = q.take(0).map_err(|e| db_err("creating a domain", e))?;
        Ok(row.map(Domain::from))
    }

    /// Switch a whole origin on or off, returning the record as it now stands.
    ///
    /// The flag lives on the domain rather than only on its feeds because it is
    /// an instruction about the site — the caller's answer to "should rssa be
    /// talking to this publisher at all?" — and the set of feeds beneath it
    /// changes over time. Without this the API accepted the instruction, acted
    /// on the children, and then handed back a record that still said
    /// `enabled: true`, so every later `GET /api/v1/domains` repeated the lie.
    /// Record the language a site publishes in, as a BCP-47 tag.
    ///
    /// `None` clears it back to unknown, which is deliberately distinct from
    /// English — a global news service that cannot tell "we do not know" from
    /// "it is English" will quietly file every unlabelled site as English.
    pub async fn set_language(&self, id: &DomainId, lang: Option<&str>) -> Result<Domain> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) SET lang = $lang {RETURN_DOMAIN}"
            ))
            .bind(("tb", table::DOMAIN))
            .bind(("id", id.0.clone()))
            .bind(("lang", lang.map(|s| s.to_string())))
            .await
            .map_err(|e| db_err("setting a domain's language", e))?;

        let row: Option<DomainRow> = res
            .take(0)
            .map_err(|e| db_err("setting a domain's language", e))?;
        row.map(Domain::from)
            .ok_or_else(|| Error::NotFound(format!("domain {id}")))
    }

    /// Replace a domain's tags.
    ///
    /// Whole-list replacement rather than a union: tags are how a seed says
    /// what a site *is* — `country:gbr`, a section, a curator's label — and
    /// "merge two tag lists" has no answer a user could predict when they meant
    /// to remove one.
    pub async fn set_tags(&self, id: &DomainId, tags: &[String]) -> Result<Domain> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) SET tags = $tags {RETURN_DOMAIN}"
            ))
            .bind(("tb", table::DOMAIN))
            .bind(("id", id.0.clone()))
            .bind(("tags", tags.to_vec()))
            .await
            .map_err(|e| db_err("setting a domain's tags", e))?;

        let row: Option<DomainRow> = res
            .take(0)
            .map_err(|e| db_err("setting a domain's tags", e))?;
        row.map(Domain::from)
            .ok_or_else(|| Error::NotFound(format!("domain {id}")))
    }

    pub async fn set_enabled(&self, id: &DomainId, enabled: bool) -> Result<Domain> {
        let mut res = self
            .store
            .db()
            .query(format!(
                "UPDATE type::record($tb, $id) SET enabled = $enabled {RETURN_DOMAIN}"
            ))
            .bind(("tb", table::DOMAIN))
            .bind(("id", id.0.clone()))
            .bind(("enabled", enabled))
            .await
            .map_err(|e| db_err("updating a domain", e))?;

        let row: Option<DomainRow> = res.take(0).map_err(|e| db_err("updating a domain", e))?;
        row.map(Domain::from)
            .ok_or_else(|| Error::NotFound(format!("domain {}", id.0)))
    }

    /// Delete a domain and everything beneath it, in one transaction.
    ///
    /// The API used to do this as a loop of independent `Uris::delete`
    /// calls followed by the domain delete. Each of those is atomic on its own,
    /// but the sequence is not: a write conflict on the eleventh source — which
    /// is exactly what a delete contending with the ingest pipeline gets —
    /// aborted the handler with a 500 after ten feeds and every item and run
    /// they had ever produced were already permanently gone. The caller read
    /// "an error", which sounds like "nothing happened", and nothing said which
    /// half had survived.
    ///
    /// A URI's children may live under another domain, so they are detached
    /// rather than deleted, exactly as in [`Uris::delete`].
    ///
    /// [`Uris::delete`]: crate::repo::Uris::delete
    /// Returns the URIs it removed, so the caller can tell the scheduler and
    /// the clients about exactly those — a list taken before the transaction
    /// would miss a feed created under the domain in between, which the cascade
    /// deletes and nobody is then told about, leaving the scheduler firing at a
    /// row that no longer exists.
    pub async fn delete_cascade(&self, id: &DomainId) -> Result<Vec<UriId>> {
        let mut res = self
            .store
            .db()
            .query(atomic(
                // `DELETE item` here for as long as the `item` table has not
                // existed — migration 10 removed it, a missing table aborts the
                // transaction, and so deleting a domain did nothing whatsoever.
                // See `Uris::delete`, which had the same line and the same
                // silence around it.
                &format!(
                    // The objects that go are the ones only this site's URIs
                    // found — the same rule as `Uris::delete`, over all of
                    // them at once. A story another site also carries, or a
                    // person another site's bylines also name, stays.
                    //
                    // The edges go one URI at a time. `DELETE found WHERE in
                    // IN $doomed` parses, runs, reports no error and deletes
                    // nothing — measured, and pinned by
                    // `an_edge_delete_by_membership_of_in_deletes_nothing` —
                    // and had it been written that way every object the site
                    // found would have looked still-held and survived.
                    "LET $doomed = (SELECT VALUE id FROM uri
                                    WHERE domain = type::record($tb, $id));
                     LET $mine = array::distinct(array::flatten(
                         (SELECT VALUE ->found->object FROM $doomed)));
                     FOR $u IN $doomed {{ DELETE found WHERE in = $u; }};
                     {sweep}
                     {dependents}
                     {detach}
                     UPDATE mapping SET domain = NONE WHERE domain = type::record($tb, $id);
                     UPDATE uri SET parent = NONE WHERE parent IN $doomed;
                     DELETE uri WHERE domain = type::record($tb, $id);
                     DELETE type::record($tb, $id);
                     RETURN $doomed;",
                    sweep = crate::repo::sweep_unheld("$mine"),
                    dependents = crate::repo::uri_dependents("IN $doomed"),
                    detach = crate::repo::uri_detach("IN $doomed"),
                ),
            ))
            .bind(("tb", table::DOMAIN))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("deleting a domain and its feeds", e))?
            .check()
            .map_err(|e| db_err("deleting a domain and its feeds", e))?;

        // The `RETURN` is the last statement of the body, and `atomic` appends
        // `COMMIT;` after it — both `BEGIN` and `COMMIT` occupy a slot in the
        // response — so the ids are two from the end. `delete_cascade_returns_
        // what_it_deleted` in the store tests pins this; if the body gains a
        // statement after the `RETURN`, that test is what will say so.
        let ids_at = res.num_statements().saturating_sub(2);
        let doomed: Vec<RecordId> = res
            .take(ids_at)
            .map_err(|e| db_err("deleting a domain and its feeds", e))?;
        Ok(doomed
            .into_iter()
            .map(|id| UriId::new(crate::dto::key_of(&id)))
            .collect())
    }

    pub async fn delete(&self, id: &DomainId) -> Result<()> {
        self.store
            .db()
            .query("DELETE type::record($tb, $id)")
            .bind(("tb", table::DOMAIN))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("deleting a domain", e))?
            .check()
            .map_err(|e| db_err("deleting a domain", e))?;
        Ok(())
    }
}
