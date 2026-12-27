//! The progress heartbeat of a running `tools/call`, so that a host which resets its request
//! timeout on progress keeps waiting for a long Maven run or index build.
//!
//! The heartbeat runs inside the request's own task, never a spawned one: it ends with the
//! call, and no notification follows the response.

use std::{future::Future, time::Duration};

use rmcp::{
    Peer, RoleServer,
    model::{ProgressNotificationParam, ProgressToken},
};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

/// The time between two progress notifications of one call.
pub(crate) const PROGRESS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// The message of every heartbeat; constant, so that it never carries a path, an argument or
/// Maven output.
const PROGRESS_MESSAGE: &str = "running";

/// Runs `work` and, when the request named a progress token, reports to its peer at once and
/// then every `interval` that the call is still running.
pub(super) async fn report_progress<T>(
    target: Option<(Peer<RoleServer>, ProgressToken)>,
    interval: Duration,
    work: impl Future<Output = T>,
) -> T {
    let Some((peer, token)) = target else {
        return work.await;
    };
    let send = |progress| {
        let peer = peer.clone();
        let notification = heartbeat_notification(token.clone(), progress);
        async move { peer.notify_progress(notification).await }
    };
    with_heartbeat(interval, send, work).await
}

fn heartbeat_notification(token: ProgressToken, progress: f64) -> ProgressNotificationParam {
    ProgressNotificationParam::new(token, progress).with_message(PROGRESS_MESSAGE)
}

/// Runs `work` while calling `send` with 1.0 at once and with the next value after every
/// `interval`. A failed send ends the heartbeat only. When `work` ends, no further call is
/// made, but a send in progress is awaited: its notification must precede the result.
async fn with_heartbeat<T, S, F, E>(
    interval: Duration,
    mut send: S,
    work: impl Future<Output = T>,
) -> T
where
    S: FnMut(f64) -> F,
    F: Future<Output = Result<(), E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    let finished = CancellationToken::new();
    let heartbeat = async {
        let mut ticks = tokio::time::interval_at(Instant::now() + interval, interval);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut progress = 1.0;
        loop {
            if let Err(error) = send(progress).await {
                tracing::debug!(
                    error_kind = crate::log_safety::error_category(&anyhow::Error::new(error)),
                    "progress heartbeat stopped"
                );
                break;
            }
            tokio::select! {
                biased;
                () = finished.cancelled() => break,
                _ = ticks.tick() => progress += 1.0,
            }
        }
    };
    let work = async {
        let output = work.await;
        finished.cancel();
        output
    };
    tokio::join!(work, heartbeat).0
}

#[cfg(test)]
#[path = "../../tests/unit/server_progress.rs"]
mod tests;
