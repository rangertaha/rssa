//! Domain records — the roots of the `DOMAIN -> URI -> URI` tree.

use crate::dto::{table, DomainRow};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::{Domain, DomainId};
use rssa_core::Result;
use surrealdb::types::Datetime;

pub struct Domains<'a> {
    store: &'a Store,
}

impl<'a> Domains<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub async fn list(&self) -> Result<Vec<Domain>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM domain ORDER BY host")
            .await
            .map_err(|e| db_err("listing domains", e))?;
        let rows: Vec<DomainRow> = res.take(0).map_err(|e| db_err("listing domains", e))?;
        Ok(rows.into_iter().map(Domain::from).collect())
    }

    pub async fn get(&self, id: &DomainId) -> Result<Option<Domain>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $id)")
            .bind(("tb", table::DOMAIN))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching a domain", e))?;
        let row: Option<DomainRow> = res.take(0).map_err(|e| db_err("fetching a domain", e))?;
        Ok(row.map(Domain::from))
    }

    pub async fn by_host(&self, host: &str) -> Result<Option<Domain>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM domain WHERE host = $host LIMIT 1")
            .bind(("host", host.to_string()))
            .await
            .map_err(|e| db_err("fetching a domain by host", e))?;
        let row: Option<DomainRow> = res.take(0).map_err(|e| db_err("fetching a domain", e))?;
        Ok(row.map(Domain::from))
    }

    /// Fetch the domain for a host, creating it if this is the first source
    /// under it. Called on every `rssa feed create`.
    pub async fn ensure(&self, host: &str) -> Result<Domain> {
        if let Some(existing) = self.by_host(host).await? {
            return Ok(existing);
        }
        let mut res = self
            .store
            .db()
            .query(
                "CREATE domain SET host = $host, title = NONE, enabled = true,
                 tags = [], created_at = $now",
            )
            .bind(("host", host.to_string()))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("creating a domain", e))?;

        let row: Option<DomainRow> = match res.take(0) {
            Ok(row) => row,
            // Another task created it between our read and our write.
            Err(_) => {
                return self.by_host(host).await?.ok_or_else(|| {
                    rssa_core::Error::store(format!("domain `{host}` vanished after creation"))
                })
            }
        };
        row.map(Domain::from)
            .ok_or_else(|| rssa_core::Error::store("creating a domain returned no record"))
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
