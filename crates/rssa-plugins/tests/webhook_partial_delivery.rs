//! One item's refusal does not throw away the rest of the batch.
//!
//! # The class, and the second exporter to fall into it
//!
//! `exporters/store.rs` carries a long comment about the loop that used to `?`
//! on the first error: the items already written stayed written, the report
//! carrying their count was dropped, the run was recorded with `stored = 0`
//! while the database disagreed, and every item AFTER the failure was never
//! attempted. Nothing retries a batch, so on a fast-rotating feed those stories
//! were gone by the next poll.
//!
//! The webhook exporter still had exactly that loop, and no tests at all. A 413
//! on one oversized article body meant the other forty-nine were never POSTed.
//!
//! The two failures are not the same and this pins both halves of the
//! distinction:
//!
//! - a **permanent** refusal is about that item, so the batch continues;
//! - a **transient** failure is about the destination, so it stops rather than
//!   sending N more requests to a server that has already said it cannot cope.
//!
//! Either way the report is RETURNED, not thrown: `export_batch` turns
//! `failed` into a note on the run and an unhealthy URI, and that note is the
//! only way an operator learns a slice of every batch is being dropped.

use rssa_core::model::{DomainId, Event, UriId};
use rssa_core::plugin::{Batch, Exporter};
use rssa_plugins::exporters::webhook::{WebhookExporter, WebhookOptions};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// An endpoint that answers `status` for the `nth` request and 200 otherwise.
///
/// Raw HTTP rather than a framework: the exporter builds its own `reqwest`
/// client against a URL, so what is needed is a socket, and adding a test
/// server dependency to check a loop would be the larger change.
async fn endpoint(nth: usize, status: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let addr = listener.local_addr().expect("an address");
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let count = count.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                // One request per connection is all this needs; the client does
                // not pipeline.
                if socket.read(&mut buf).await.is_err() {
                    return;
                }
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                let line = if n == nth { status } else { "200 OK" };
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {line}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (format!("http://{addr}/hook"), seen)
}

fn batch_of(n: usize) -> Batch {
    Batch {
        run_id: uuid::Uuid::nil(),
        uri: rssa_core::model::UriId::new("u"),
        domain: rssa_core::model::DomainId::new("d"),
        events: (0..n)
            .map(|i| {
                let mut e = Event::new(UriId::new("u"), DomainId::new("d"), chrono::Utc::now());
                e.url = format!("https://example.com/{i}");
                e
            })
            .collect(),
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    }
}

fn exporter(url: String) -> WebhookExporter {
    WebhookExporter::new(WebhookOptions {
        url,
        // Per item: the whole point. With `batch = true` it is one request and
        // genuinely all-or-nothing.
        batch: false,
        timeout: std::time::Duration::from_secs(5),
        ..Default::default()
    })
    .expect("building the exporter")
}

#[tokio::test]
async fn a_permanently_refused_item_does_not_stop_the_others() {
    // 413 is the realistic one: a single article whose body is over the
    // endpoint's limit. Nothing is wrong with the other forty-nine.
    let (url, seen) = endpoint(3, "413 Payload Too Large").await;
    let report = exporter(url)
        .export(&batch_of(10))
        .await
        .expect("a partial delivery is a report, not an error");

    assert_eq!(
        seen.load(Ordering::SeqCst),
        10,
        "every item must still be attempted — the refusal was about item 3, \
         and abandoning the batch loses seven stories that nothing will retry"
    );
    assert_eq!(report.exported, 9, "nine landed and the report must say so");
    let failed = report.failed.expect("the one refusal is reported");
    assert_eq!(failed.count, 1);
    assert!(
        failed.first.contains("413"),
        "the operator needs the reason, not just a count: {}",
        failed.first
    );
}

#[tokio::test]
async fn a_transient_failure_stops_rather_than_hammering() {
    // 503 is about the DESTINATION. Continuing means nine more requests to a
    // server that has just said it cannot cope, each waiting out the timeout,
    // to learn what the first one said.
    let (url, seen) = endpoint(3, "503 Service Unavailable").await;
    let report = exporter(url)
        .export(&batch_of(10))
        .await
        .expect("a partial delivery is a report, not an error");

    assert_eq!(
        seen.load(Ordering::SeqCst),
        3,
        "it must stop at the failure rather than send the remaining seven"
    );
    assert_eq!(report.exported, 2, "the two that landed before it");
    let failed = report.failed.expect("the rest are undelivered");
    assert_eq!(
        failed.count, 8,
        "the item that failed AND the seven never attempted are all \
         undelivered, and a report that counted only the one would tell the \
         operator seven stories arrived that never did"
    );
}
