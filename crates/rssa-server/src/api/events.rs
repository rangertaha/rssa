//! `GET /api/v1/events` — the live event stream, as Server-Sent Events.
//!
//! This is what makes the TUI's meters move without polling. The underlying
//! channel is a `broadcast`, so a client that cannot keep up is told it lagged
//! and carries on from the present, rather than stalling the engine.

use super::AppState;
use axum::extract::State;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures::stream::Stream;
use std::convert::Infallible;
use std::time::Duration;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

pub async fn stream(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    // `watch`, not `subscribe`: this is an observer from outside the engine, and
    // the metrics sampler only does its work when there is one. The guard is
    // moved into the stream below so the count lasts exactly as long as the
    // connection.
    let (receiver, watching) = state.engine.events.watch().into_parts();
    let cancel = state.engine.cancel_token();

    let stream = BroadcastStream::new(receiver).filter_map(|result| match result {
        Ok(event) => serde_json::to_string(&event)
            .ok()
            .map(|json| Ok(SseEvent::default().data(json))),

        // The client fell behind. Say so rather than dropping silently, so the
        // TUI can refresh its state instead of drifting out of date.
        //
        // Built through `Event::Lagged`, not through a hand-written JSON object.
        // The hand-written one had no matching variant, so `serde_json::from_str`
        // in the client returned `None` and the frame was discarded by the very
        // code path this exists to avoid — the notice about dropped events,
        // dropped.
        Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
            let event = rssa_core::bus::Event::Lagged {
                missed: n,
                at: chrono::Utc::now(),
            };
            serde_json::to_string(&event)
                .ok()
                .map(|json| Ok(SseEvent::default().data(json)))
        }
    });

    // End the stream when the engine is shutting down.
    //
    // Without this, a graceful shutdown never completes: hyper waits for live
    // connections, and this one only ends when the broadcast Sender drops —
    // which it cannot, because the Engine holding it is owned by the router
    // state that hyper is waiting on. The 15s keep-alive holds the socket open
    // indefinitely, so one attached TUI meant the process had to be SIGKILLed.
    let stream =
        futures::stream::StreamExt::take_until(stream, async move { cancel.cancelled().await });

    // Carry the watch guard for the life of the stream. Without this the count
    // would drop the moment this function returned, and the metrics sampler
    // would go quiet with a client attached.
    let stream = stream.map(move |item| {
        let _watching = &watching;
        item
    });

    // A comment every 15s keeps proxies from closing an idle stream.
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}
