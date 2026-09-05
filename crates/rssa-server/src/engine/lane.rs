//! What the lanes after the scheduler share at shutdown.
//!
//! # The rule
//!
//! **A lane exits when its input closes, never on the cancellation token.**
//! Of the five lanes, only the scheduler and the downloader lane watch the
//! token, because they are the two that must stop *starting* work; everything
//! downstream of them lives exactly as long as its input, and shutdown is the
//! closure of one sender cascading through the rest.
//!
//! The periodic watchers — `retention` and the metrics sampler — do watch it,
//! for the same reason the scheduler does: they are timers that start work
//! rather than lanes that carry it. "Only the scheduler and the downloader
//! lane" is a statement about the five lanes, not about every task in the
//! engine.
//!
//! # Why it is written down here
//!
//! Because two lanes broke it in the same way, and the second broke it after
//! the first had been fixed and documented.
//!
//! Both `pipeline::run` and `export::run` used to carry a `select!` arm on the
//! token whose body drained the channel with `try_recv` and then returned. That
//! looks safe — it drains before leaving — but `try_recv` sees only what is
//! *already buffered*. The downloader lane aborts its in-flight fetches when
//! the token fires and reports them, so merge emits its final batches
//! microseconds **after** cancellation, which is after the drain has finished
//! and the receiver has been dropped. Those items were discarded, and worse,
//! their `RunFinished` was never published, so the run row stayed `running`
//! forever — the exact failure the shutdown ordering exists to prevent,
//! reintroduced by the code meant to avoid it.
//!
//! A drain that races the thing it is draining is not a drain. Waiting for the
//! input to close does not race, because the sender is dropped only once the
//! upstream lane has emitted everything it is ever going to emit.
//!
//! # But work still has to be bounded
//!
//! The reason the arms existed is real: shutdown cannot take forever. The
//! `extract` stage makes a network call per item, and an unbounded drain could
//! issue hundreds of them into a process that is about to exit.
//!
//! So the bound moves off the loop and onto the work. [`drain_budget`] hands a
//! lane a token that is *live* until shutdown begins and for
//! [`DRAIN_BUDGET`] after it. The lane's `recv` loop never looks at it; the
//! work it passes to plugins does. Shutdown therefore ends the way it reads:
//! finish what is in hand, spend at most a few seconds doing it, and let the
//! engine's own ten-second cap catch anything that ignores both.
//!
//! When you add a lane, take its input and a budget — the budget itself, built
//! by the caller, not the engine token to build one from. `pipeline::run` took
//! the token for exactly one line (`drain_budget(&cancel, …)`) and was for a
//! while the last lane where the three-times bug was still typeable; it takes
//! the budget now, as `export::run` takes nothing. A lane cannot misuse a token
//! it was never handed, and that is worth more than the paragraph you are
//! reading.
//!
//! Do not add a cancellation arm to a receive loop. That is the bug, and it has
//! been written three times.

use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long a lane may keep doing real work after shutdown begins.
///
/// Comfortably inside the engine's ten-second wait for the lanes, so a lane
/// that spends its whole budget still returns on its own rather than being
/// reported as stuck.
pub const DRAIN_BUDGET: Duration = Duration::from_secs(3);

/// A token that stays live until `cancel` fires, and for `budget` beyond it.
///
/// Pass this to plugins instead of the engine's cancellation token. A plugin
/// handed the engine's token stops working the instant shutdown begins, which
/// for a stage chain means returning a half-processed batch; handed this one, it
/// finishes the batch in hand and only then gives up.
pub fn drain_budget(cancel: &CancellationToken, budget: Duration) -> CancellationToken {
    let token = CancellationToken::new();
    let expire = token.clone();
    let cancel = cancel.clone();

    tokio::spawn(async move {
        cancel.cancelled().await;
        tokio::time::sleep(budget).await;
        expire.cancel();
    });

    token
}

/// Await a plugin's future without letting its panic take the lane with it.
///
/// # The rule
///
/// **A lane never awaits a plugin's future directly.** Wrap it here, or spawn
/// it and read the `JoinError` — which is what the downloader lane does.
///
/// # Why
///
/// A panic inside an exporter or a stage propagated out of the lane's task and
/// killed it. What followed was silent and total: the export lane dying drops
/// the `exported` receiver, so the pipeline's send fails and it returns, which
/// drops merge's receiver, so merge returns — and the downloader lane does not
/// check its send at all, so from that moment every fetch report was discarded.
/// The scheduler kept firing, `RunStarted` kept being published, the
/// bookkeeper's open-run map grew by an entry per fetch that nothing would ever
/// remove, and every `run` row stayed `running` until retention deleted it a
/// month later. The API stayed up and answered `/stats`; every source went on
/// reporting `ok`. One malformed item, and the daemon stored nothing ever again
/// with no error anywhere. Only a restart recovered it.
///
/// The engine already had this right in one place — `run_job` spawns each
/// downloader into a `JoinSet` and turns a panic into a `DownloadError`, with a
/// test — and the protection simply stopped at that lane. It is the same class
/// as every other in this codebase: a rule held on one path out of four.
///
/// A panicking plugin leaves its own state unknown, so the batch is failed and
/// reported rather than retried. That is the point: a batch lost loudly is a
/// bug someone fixes, and a daemon that quietly stops storing is not.
pub async fn guarded<T>(
    what: &str,
    fut: impl std::future::Future<Output = rssa_core::Result<T>>,
) -> rssa_core::Result<T> {
    use futures::FutureExt;

    match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "no message".to_string());
            tracing::error!(plugin = what, "a plugin panicked: {detail}");
            Err(rssa_core::Error::transient(
                what.to_string(),
                anyhow::anyhow!("panicked: {detail}"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_plugin_becomes_an_error_instead_of_a_dead_lane() {
        let caught = guarded::<()>("exploder", async {
            panic!("malformed item");
        })
        .await;

        let err = caught.expect_err("a panic must surface as an error");
        assert!(
            err.to_string().contains("malformed item"),
            "the message must carry what happened: {err}"
        );
        assert!(
            err.is_transient(),
            "our plugin failing is not the publisher's fault"
        );

        // And the task carrying it is still alive to say so.
        let fine = guarded("fine", async { Ok(7) }).await.unwrap();
        assert_eq!(fine, 7);
    }

    #[tokio::test(start_paused = true)]
    async fn the_budget_outlives_cancellation_and_then_expires() {
        let cancel = CancellationToken::new();
        let budget = drain_budget(&cancel, Duration::from_secs(3));

        assert!(!budget.is_cancelled(), "live before shutdown");

        cancel.cancel();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !budget.is_cancelled(),
            "still live just after shutdown: this is the window in which a lane \
             finishes the batch it is holding"
        );

        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(budget.is_cancelled(), "expired once the budget ran out");
    }
}
