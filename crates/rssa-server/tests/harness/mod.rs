//! End-to-end harness: a real server, a real origin to fetch from, and the
//! real client — all on ephemeral ports, all in one process.

use axum::routing::get;
use axum::Router;
use rssa_client::Client;
use rssa_core::config::Config;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A local origin serving fixture documents, standing in for a publisher.
pub struct Origin {
    pub addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Origin {
    pub async fn start() -> Origin {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();

        let feed = include_str!("../fixtures/feed.xml");
        let index = include_str!("../fixtures/index.html");

        let app =
            Router::new()
                .route(
                    "/feed.xml",
                    get(move || {
                        counter.fetch_add(1, Ordering::SeqCst);
                        async move {
                            (
                                [(axum::http::header::CONTENT_TYPE, "application/rss+xml")],
                                feed,
                            )
                        }
                    }),
                )
                .route(
                    "/",
                    get(move || async move {
                        ([(axum::http::header::CONTENT_TYPE, "text/html")], index)
                    }),
                )
                // A feed that takes its time, so a test can shut the server down
                // while a fetch is genuinely still in flight — the case the
                // bookkeeper's ordering exists for, and which a fast local origin
                // cannot produce.
                .route(
                    "/slow-feed.xml",
                    get(move || async move {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/rss+xml")],
                            feed,
                        )
                    }),
                )
                // A feed whose publisher gives it a hostile title: markup,
                // newlines and far more characters than any list can show. A
                // source adopts a title exactly once, so whatever this returns
                // would have named it forever.
                .route(
                    "/rude-title.xml",
                    get(move || async move {
                        let padding = "A".repeat(4000);
                        let body = format!(
                            "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel>\
                             <title>&lt;b&gt;Shouty\n\n   News&lt;/b&gt; {padding}</title>\
                             <link>http://example.com</link>\
                             <item><title>One</title>\
                             <link>http://example.com/one</link></item>\
                             </channel></rss>"
                        );
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/rss+xml")],
                            body,
                        )
                    }),
                )
                // A feed that puts the real fields inside the HTML of its
                // description — the case per-source extraction rules exist for.
                // Its <title> is the site, the section and the headline joined
                // by pipes, which is exactly what a feed reader should not show.
                .route(
                    "/html-fields.xml",
                    get(move || async move {
                        let body = "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel>\
                             <title>Fields</title><link>http://example.com</link>\
                             <item>\
                             <title>Example News | World | Ada writes a compiler</title>\
                             <link>http://example.com/compiler</link>\
                             <description><![CDATA[\
                               <div class=\"promo\"><h1>Subscribe today</h1></div>\
                               <div class=\"article\">\
                                 <h1>Ada writes a compiler</h1>\
                                 <p class=\"byline\">Ada Lovelace</p>\
                                 <p>She did, and it worked.</p>\
                               </div>]]></description>\
                             </item></channel></rss>";
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/rss+xml")],
                            body,
                        )
                    }),
                )
                // A URL that always fails, for exercising the failure path.
                .route(
                    "/broken",
                    get(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
                );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .ok();
        });

        Origin {
            addr,
            hits,
            _shutdown: tx,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// How many times the feed has actually been fetched.
    pub fn feed_hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// A running rssa server on an ephemeral port, backed by an in-memory database.
pub struct Harness {
    pub client: Client,
    pub origin: Origin,
    /// The server's own store.
    ///
    /// Exposed so a test can force a state the engine would otherwise take
    /// hours of real time to reach — a long backoff window, an aged item — and
    /// then assert on behaviour through the public API as usual.
    pub store: rssa_store::Store,
    /// `http://host:port` of the server, for the handful of assertions that
    /// have to be made about the HTTP layer itself rather than about a call —
    /// response headers, for instance.
    pub base: String,
    cancel: tokio_util::sync::CancellationToken,
}

impl Harness {
    pub async fn start() -> Harness {
        Harness::with_config(|_| {}).await
    }

    /// Start with the default test config, adjusted by `tweak`.
    ///
    /// For behaviour that only appears under a non-default setting — a short
    /// retention window, a different pipeline — where asserting it any other
    /// way would mean testing a function instead of the running system.
    pub async fn with_config(tweak: impl FnOnce(&mut Config)) -> Harness {
        let origin = Origin::start().await;

        let mut config = Config::default();
        config.server.listen = "127.0.0.1:0".into();
        config.database.url = "memory".into();
        // Deterministic: no jitter, and nothing fires on its own during a test —
        // every fetch here is triggered explicitly.
        config.scheduler.jitter = Duration::ZERO;
        config.scheduler.max_concurrent = 4;
        config.scheduler.catch_up_on_start = false;
        tweak(&mut config);
        config.validate().expect("the test config must be valid");

        let data_dir = std::env::temp_dir();
        let server = rssa_server::Server::bind(config, &data_dir)
            .await
            .expect("the test server must bind");
        let addr = server.local_addr().unwrap();
        let cancel = server.engine.cancel_token();
        let store = server.engine.store.clone();

        tokio::spawn(async move {
            server.serve(std::future::pending::<()>()).await.ok();
        });

        let client = Client::new(&format!("http://{addr}"), None).unwrap();

        // Wait for the socket to answer rather than sleeping a fixed amount.
        for _ in 0..100 {
            if client.healthy().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(client.healthy().await, "the server did not come up");

        Harness {
            client,
            origin,
            store,
            base: format!("http://{addr}"),
            cancel,
        }
    }
}

impl Harness {
    /// Stop the server under the test, as a restart or a crash would.
    ///
    /// Exposed because some behaviour is only visible when the daemon goes
    /// away while a client is attached — an event stream that must end, for
    /// instance, rather than hanging on a socket nobody is answering.
    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Poll until `check` passes, or fail naming what was expected.
///
/// The engine is asynchronous, so a test cannot assert immediately after asking
/// for a fetch. Waiting for the outcome rather than sleeping a guessed amount
/// keeps these tests both fast and reliable.
pub async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}
