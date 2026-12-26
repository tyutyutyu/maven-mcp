//! The on-disk cache writes that follow published builds. They run in the background, so no
//! answer waits for them, one at a time and in publication order.

use std::{
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio_util::sync::CancellationToken;
use tracing::Instrument;

#[derive(Debug, Clone, Default)]
pub(super) struct Persistence {
    /// Cancelled when the write spawned last has ended. Each write waits for the one before
    /// it, so this also means that no earlier one is left.
    latest: Arc<Mutex<Option<CancellationToken>>>,
}

impl Persistence {
    /// Runs `write` after every write spawned before it, detached from the request.
    pub(super) fn spawn(&self, write: impl Future<Output = ()> + Send + 'static) {
        let done = CancellationToken::new();
        let previous = self.lock().replace(done.clone());
        let ordered = async move {
            let _done = done.drop_guard();
            if let Some(previous) = previous {
                previous.cancelled().await;
            }
            write.await;
        };
        tokio::spawn(ordered.in_current_span());
    }

    /// Returns once every write spawned before this call has ended.
    pub(super) async fn drained(&self) {
        if let Some(pending) = self.pending() {
            pending.cancelled().await;
        }
    }

    /// Cancelled once every write spawned before this call has ended; `None` when they all
    /// have.
    pub(super) fn pending(&self) -> Option<CancellationToken> {
        self.lock().clone().filter(|latest| !latest.is_cancelled())
    }

    fn lock(&self) -> MutexGuard<'_, Option<CancellationToken>> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
