//! WebSub callbacks: the two routes a hub calls.
//!
//! # These routes are NOT behind the bearer token, deliberately
//!
//! Every other route in this API sits inside `require_bearer`. These two cannot:
//! a hub is an anonymous third party that has never heard of rssa's token, and
//! a callback it cannot reach is a subscription that verifies against nothing.
//!
//! That is a real hole in an otherwise uniform auth model, so it is worth being
//! explicit about what stands in its place. Three things, and they are defence
//! in depth rather than one mechanism:
//!
//! 1. **The URL is unguessable.** The subscription id is 128 bits of randomness
//!    generated when the subscription is created, not a sequential key. Without
//!    it there is no route to call.
//! 2. **Deliveries are signed.** A hub given a `hub.secret` at subscribe time
//!    signs every delivery body with HMAC-SHA256, and a delivery whose signature
//!    does not verify is refused. The comparison is constant-time.
//! 3. **The blast radius is a fetch.** A delivery does not carry content into
//!    the pipeline — it triggers rssa to fetch a feed it already tracks, using
//!    its own client, its own robots check and its own conditional headers. The
//!    most a forged delivery achieves is one conditional GET of a URL rssa was
//!    going to poll anyway.
//!
//! It is worth stating what that last point buys: because the body is thrown
//! away, a signature failure is not a security boundary holding back injected
//! articles. It is a rate-limit and a diagnostic. The system is safe even if the
//! signature check is wrong, which is the property you want on the one route
//! that anonymous callers can reach.
//!
//! # Verification, and why the topic is checked
//!
//! A hub confirms a subscription by GETting the callback with a challenge, and
//! expects the challenge echoed back verbatim. rssa also checks that
//! `hub.topic` matches what it subscribed to: a hub that confirms a subscription
//! to a topic nobody asked for is either confused or being used to point our
//! callback at someone else's feed.

use crate::api::{ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use rssa_core::bus::SchedulerCmd;
use rssa_core::model::{SubscriptionId, SubscriptionState};
use serde::Deserialize;

/// What a hub sends when confirming or denying a subscription.
///
/// The field names are `hub.mode` and friends, which is not a Rust identifier,
/// hence the renames. `hub.reason` arrives only on a denial.
#[derive(Debug, Deserialize)]
pub struct Verification {
    #[serde(rename = "hub.mode")]
    mode: String,
    #[serde(rename = "hub.topic")]
    topic: Option<String>,
    #[serde(rename = "hub.challenge")]
    challenge: Option<String>,
    #[serde(rename = "hub.lease_seconds")]
    lease_seconds: Option<u64>,
    #[serde(rename = "hub.reason")]
    reason: Option<String>,
}

/// `GET /websub/{id}` — the hub confirming a subscription.
///
/// Answering with the challenge is what completes it. Answering 404 is what
/// declines one, and a hub treats that as a refusal rather than an error, which
/// is exactly right for a callback id that does not exist.
pub async fn verify(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<Verification>,
) -> ApiResult<String> {
    let id = SubscriptionId::new(id);
    let Some(subscription) = state.engine.store.subscriptions().get(&id).await? else {
        // No such subscription. Not an error to log loudly: an unguessable URL
        // being probed is exactly what it looks like.
        return Err(ApiError::not_found("subscription"));
    };

    if query.mode == "denied" {
        let why = query.reason.unwrap_or_else(|| "no reason given".into());
        tracing::warn!(hub = %subscription.hub, topic = %subscription.topic, "hub denied the subscription: {why}");
        state.engine.store.subscriptions().fail(&id, &why).await?;
        // A denial is still answered 200: the hub is informing us, not asking.
        return Ok(String::new());
    }

    // The topic must be the one we subscribed to. A hub confirming something
    // else is either confused or being used to aim our callback at a feed we
    // never asked for.
    if let Some(topic) = &query.topic {
        if topic != &subscription.topic {
            tracing::warn!(
                expected = %subscription.topic,
                got = %topic,
                "refusing a verification for a topic we did not subscribe to"
            );
            return Err(ApiError::bad_request("unexpected hub.topic"));
        }
    }

    let Some(challenge) = query.challenge else {
        return Err(ApiError::bad_request("missing hub.challenge"));
    };

    match query.mode.as_str() {
        "subscribe" => {
            // The lease the hub GRANTED, which may be shorter than the one
            // asked for. Renewal must run off this and not off the request, or
            // a hub that quietly halves every lease leaves rssa renewing after
            // it has already gone quiet.
            let lease = std::time::Duration::from_secs(query.lease_seconds.unwrap_or(86_400));
            state
                .engine
                .store
                .subscriptions()
                .activate(&id, lease)
                .await?;
            tracing::info!(
                topic = %subscription.topic,
                lease_secs = lease.as_secs(),
                "websub subscription active"
            );
        }
        "unsubscribe" => {
            state.engine.store.subscriptions().delete(&id).await?;
            tracing::info!(topic = %subscription.topic, "websub subscription removed");
        }
        other => {
            return Err(ApiError::bad_request(format!("unknown hub.mode `{other}`")));
        }
    }

    // Verbatim, and as the whole body. A hub compares byte for byte.
    Ok(challenge)
}

/// `POST /websub/{id}` — the hub delivering an update.
///
/// The body is **verified and then discarded**; see the module header. What it
/// triggers is an ordinary fetch of a feed rssa already tracks.
pub async fn deliver(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> ApiResult<()> {
    let id = SubscriptionId::new(id);
    let Some(subscription) = state.engine.store.subscriptions().get(&id).await? else {
        return Err(ApiError::not_found("subscription"));
    };

    if subscription.state != SubscriptionState::Active {
        // A delivery for something we have not verified, or have failed. Not
        // fatal, but not something to act on either.
        tracing::debug!(topic = %subscription.topic, "delivery for an inactive subscription");
        return Err(ApiError::bad_request("subscription is not active"));
    }

    let secret = state.engine.store.subscriptions().secret(&id).await?;
    if let Some(secret) = secret {
        let signature = headers
            .get("x-hub-signature")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();

        if !signature_matches(signature, secret.as_bytes(), body.as_bytes()) {
            tracing::warn!(
                topic = %subscription.topic,
                "refusing a delivery whose signature does not verify"
            );
            return Err(ApiError::bad_request("bad signature"));
        }
    }

    state
        .engine
        .store
        .subscriptions()
        .record_delivery(&id)
        .await?;

    // The whole point: fetch now rather than at the next scheduled poll. The
    // fetch is conditional, so an unchanged feed costs a 304.
    state
        .engine
        .notify(SchedulerCmd::FetchNow(subscription.uri.clone()))
        .await;

    tracing::info!(topic = %subscription.topic, "websub delivery; fetching now");
    Ok(())
}

/// Does `X-Hub-Signature` verify against the body?
///
/// The header is `method=hexdigest`, e.g. `sha256=ab12…`. Only SHA-256 is
/// accepted: SHA-1 is also permitted by the specification and is not worth
/// carrying, since the only cost of refusing it is that a hub stuck on SHA-1
/// gets its deliveries rejected — and a delivery is a hint, not data.
///
/// The comparison is constant-time. A byte-by-byte early exit on an HMAC leaks
/// how much of a forged signature was correct, which is enough to construct one
/// given patience.
pub fn signature_matches(header: &str, secret: &[u8], body: &[u8]) -> bool {
    use hmac::{Mac, SimpleHmac};
    use sha2::Sha256;

    let Some((method, hex)) = header.split_once('=') else {
        return false;
    };
    if !method.eq_ignore_ascii_case("sha256") {
        return false;
    }

    let Ok(expected) = decode_hex(hex) else {
        return false;
    };

    let Ok(mut mac) = SimpleHmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    // `verify_slice` is the constant-time comparison; do not replace it with
    // `==` on the computed digest.
    mac.verify_slice(&expected).is_ok()
}

fn decode_hex(s: &str) -> Result<Vec<u8>, ()> {
    if s.len() % 2 != 0 {
        return Err(());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| ()))
        .collect()
}
