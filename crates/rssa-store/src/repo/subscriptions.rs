//! WebSub subscriptions.

use crate::dto::{from_dt, from_opt_dt, key_of, table};
use crate::repo::db_err;
use crate::Store;
use rssa_core::model::{Subscription, SubscriptionId, SubscriptionState, UriId};
use rssa_core::{Error, Result};
use surrealdb::types::{Datetime, RecordId, SurrealValue};

#[derive(Debug, Clone, SurrealValue)]
pub struct SubscriptionRow {
    pub id: RecordId,
    pub uri: RecordId,
    pub hub: String,
    pub topic: String,
    pub secret: String,
    pub state: String,
    pub lease_expires_at: Option<Datetime>,
    pub requested_at: Option<Datetime>,
    pub last_delivery_at: Option<Datetime>,
    pub deliveries: i64,
    pub last_error: Option<String>,
    pub created_at: Datetime,
}

impl From<SubscriptionRow> for Subscription {
    fn from(r: SubscriptionRow) -> Self {
        Subscription {
            id: SubscriptionId::new(key_of(&r.id)),
            uri: UriId::new(key_of(&r.uri)),
            hub: r.hub,
            topic: r.topic,
            // An unreadable state is `Failed` rather than a decode error: a row
            // written by a newer version should not stop this one from serving
            // every other subscription, and `Failed` is the reading that causes
            // the least harm — it means "do not rely on push for this feed".
            state: SubscriptionState::parse(&r.state).unwrap_or(SubscriptionState::Failed),
            lease_expires_at: from_opt_dt(r.lease_expires_at),
            requested_at: from_opt_dt(r.requested_at),
            last_delivery_at: from_opt_dt(r.last_delivery_at),
            deliveries: r.deliveries.max(0) as u64,
            last_error: r.last_error,
            created_at: from_dt(r.created_at),
        }
    }
}

pub struct Subscriptions<'a> {
    pub(crate) store: &'a Store,
}

impl Subscriptions<'_> {
    /// Every subscription, for the renewal sweep and for the plugins view.
    pub async fn list(&self) -> Result<Vec<Subscription>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM subscription ORDER BY created_at")
            .await
            .map_err(|e| db_err("listing subscriptions", e))?;
        let rows: Vec<SubscriptionRow> = res
            .take(0)
            .map_err(|e| db_err("listing subscriptions", e))?;
        Ok(rows.into_iter().map(Subscription::from).collect())
    }

    pub async fn get(&self, id: &SubscriptionId) -> Result<Option<Subscription>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM type::record($tb, $id)")
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("fetching a subscription", e))?;
        let row: Option<SubscriptionRow> = res
            .take(0)
            .map_err(|e| db_err("fetching a subscription", e))?;
        Ok(row.map(Subscription::from))
    }

    pub async fn by_uri(&self, uri: &UriId) -> Result<Option<Subscription>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM subscription WHERE uri = type::record($tb, $id)")
            .bind(("tb", table::URI))
            .bind(("id", uri.0.clone()))
            .await
            .map_err(|e| db_err("fetching a subscription by uri", e))?;
        let row: Option<SubscriptionRow> = res
            .take(0)
            .map_err(|e| db_err("fetching a subscription by uri", e))?;
        Ok(row.map(Subscription::from))
    }

    /// Note a hub a fetch discovered, without asking it anything.
    ///
    /// Idempotent by URI: a feed polled hourly declares the same hub every time,
    /// and this is called on each fetch. An existing subscription in any state
    /// is left exactly as it is — including `failed`, which must not be retried
    /// on a timer just because the feed still advertises the hub it refused us
    /// from.
    ///
    /// The exception is a hub or topic that CHANGED. That is a different
    /// subscription: the old one will stop delivering and the new one has to be
    /// asked for, so the row is reset to `discovered` and the sweep picks it up.
    ///
    /// Returns whether there is now something for the sweep to send.
    pub async fn discovered(
        &self,
        id: &SubscriptionId,
        uri: &UriId,
        hub: &str,
        topic: &str,
        secret: &str,
    ) -> Result<bool> {
        if let Some(existing) = self.by_uri(uri).await? {
            if existing.hub == hub && existing.topic == topic {
                return Ok(existing.state == SubscriptionState::Discovered);
            }
            // The publisher moved. Start again rather than renewing a lease
            // against an address that no longer serves this feed.
            self.store
                .db()
                .query(
                    "UPDATE type::record($tb, $id) SET
                       hub = $hub, topic = $topic, state = 'discovered',
                       lease_expires_at = NONE, requested_at = NONE, last_error = NONE",
                )
                .bind(("tb", table::SUBSCRIPTION))
                .bind(("id", existing.id.0.clone()))
                .bind(("hub", hub.to_string()))
                .bind(("topic", topic.to_string()))
                .await
                .map_err(|e| db_err("recording a moved hub", e))?
                .check()
                .map_err(|e| db_err("recording a moved hub", e))?;
            return Ok(true);
        }

        self.create(id, uri, hub, topic, secret).await?;
        Ok(true)
    }

    /// Every subscription in a state, for the sweep.
    pub async fn in_state(&self, state: SubscriptionState) -> Result<Vec<Subscription>> {
        let mut res = self
            .store
            .db()
            .query("SELECT * FROM subscription WHERE state = $state")
            .bind(("state", state.as_str().to_string()))
            .await
            .map_err(|e| db_err("listing subscriptions", e))?;
        let rows: Vec<SubscriptionRow> = res
            .take(0)
            .map_err(|e| db_err("listing subscriptions", e))?;
        Ok(rows.into_iter().map(Subscription::from).collect())
    }

    /// Note that a subscribe request has been sent and the hub has not answered.
    pub async fn requested(&self, id: &SubscriptionId) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) SET
                   state = 'pending', requested_at = $now, last_error = NONE",
            )
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("recording a subscribe request", e))?
            .check()
            .map_err(|e| db_err("recording a subscribe request", e))?;
        Ok(())
    }

    /// Record a subscription we are about to send, with the id the callback URL
    /// will carry.
    ///
    /// The id is supplied rather than generated by the database, because it
    /// travels in a URL that anonymous third parties will hold and it therefore
    /// has to be **unguessable** — see `api::websub` for why that is one of the
    /// three things standing in for the bearer token on those routes.
    pub async fn create(
        &self,
        id: &SubscriptionId,
        uri: &UriId,
        hub: &str,
        topic: &str,
        secret: &str,
    ) -> Result<Subscription> {
        let mut res = self
            .store
            .db()
            .query(
                "CREATE type::record($tb, $id) SET
                   uri = type::record($utb, $uid), hub = $hub, topic = $topic,
                   secret = $secret, state = 'discovered', deliveries = 0,
                   created_at = $now",
            )
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .bind(("utb", table::URI))
            .bind(("uid", uri.0.clone()))
            .bind(("hub", hub.to_string()))
            .bind(("topic", topic.to_string()))
            .bind(("secret", secret.to_string()))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("creating a subscription", e))?;

        let row: Option<SubscriptionRow> = res
            .take(0)
            .map_err(|e| db_err("creating a subscription", e))?;
        row.map(Subscription::from)
            .ok_or_else(|| db_err("creating a subscription", "no row returned"))
    }

    /// The shared secret, for verifying a delivery's signature.
    ///
    /// Deliberately not on [`Subscription`]. The model is serialised into API
    /// responses and log lines, and a secret that rides along in a struct will
    /// eventually be printed by something that had no idea it was there. Reading
    /// it is an explicit act with one caller.
    pub async fn secret(&self, id: &SubscriptionId) -> Result<Option<String>> {
        let mut res = self
            .store
            .db()
            .query("SELECT VALUE secret FROM type::record($tb, $id)")
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("reading a subscription secret", e))?;
        let secret: Option<String> = res
            .take(0)
            .map_err(|e| db_err("reading a subscription secret", e))?;
        Ok(secret)
    }

    /// Mark a subscription verified, with the lease the hub actually granted.
    pub async fn activate(
        &self,
        id: &SubscriptionId,
        lease: std::time::Duration,
    ) -> Result<Subscription> {
        let expires = chrono::Utc::now()
            + chrono::Duration::from_std(lease).unwrap_or_else(|_| chrono::Duration::days(10));

        let mut res = self
            .store
            .db()
            .query(
                "UPDATE type::record($tb, $id) SET
                   state = 'active', lease_expires_at = $expires, last_error = NONE",
            )
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .bind(("expires", Datetime::from(expires)))
            .await
            .map_err(|e| db_err("activating a subscription", e))?;

        let row: Option<SubscriptionRow> = res
            .take(0)
            .map_err(|e| db_err("activating a subscription", e))?;
        row.map(Subscription::from)
            .ok_or_else(|| Error::NotFound(format!("subscription {id}")))
    }

    /// Record a delivery. Counts rather than replaces, so the number is a
    /// history rather than a snapshot.
    pub async fn record_delivery(&self, id: &SubscriptionId) -> Result<()> {
        self.store
            .db()
            .query(
                "UPDATE type::record($tb, $id) SET
                   deliveries = deliveries + 1, last_delivery_at = $now",
            )
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .bind(("now", Datetime::from(chrono::Utc::now())))
            .await
            .map_err(|e| db_err("recording a delivery", e))?
            .check()
            .map_err(|e| db_err("recording a delivery", e))?;
        Ok(())
    }

    /// Move a subscription to a terminal state, with the reason.
    pub async fn fail(&self, id: &SubscriptionId, why: &str) -> Result<()> {
        self.store
            .db()
            .query("UPDATE type::record($tb, $id) SET state = 'failed', last_error = $why")
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .bind(("why", why.to_string()))
            .await
            .map_err(|e| db_err("failing a subscription", e))?
            .check()
            .map_err(|e| db_err("failing a subscription", e))?;
        Ok(())
    }

    /// Subscriptions whose lease lapses before `deadline`, for the renewal
    /// sweep.
    ///
    /// A lapsed subscription goes quiet rather than failing, so renewal is
    /// driven by this query rather than by an error path — there is no error to
    /// drive it from.
    pub async fn expiring_before(
        &self,
        deadline: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Subscription>> {
        let mut res = self
            .store
            .db()
            .query(
                "SELECT * FROM subscription
                 WHERE state = 'active' AND lease_expires_at != NONE
                   AND lease_expires_at < $deadline",
            )
            .bind(("deadline", Datetime::from(deadline)))
            .await
            .map_err(|e| db_err("listing expiring subscriptions", e))?;
        let rows: Vec<SubscriptionRow> = res
            .take(0)
            .map_err(|e| db_err("listing expiring subscriptions", e))?;
        Ok(rows.into_iter().map(Subscription::from).collect())
    }

    pub async fn delete(&self, id: &SubscriptionId) -> Result<()> {
        self.store
            .db()
            .query("DELETE type::record($tb, $id)")
            .bind(("tb", table::SUBSCRIPTION))
            .bind(("id", id.0.clone()))
            .await
            .map_err(|e| db_err("deleting a subscription", e))?
            .check()
            .map_err(|e| db_err("deleting a subscription", e))?;
        Ok(())
    }
}
