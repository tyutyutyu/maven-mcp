//! Publication of the runtime status that `maven-mcp stats` reads.

use std::sync::{Arc, Mutex, Weak};

use super::MavenMcpServer;
use crate::config::Config;
use crate::log_safety::error_category;
use crate::project_cache::{BuildCell, BuildOwner, ProjectCache};
use crate::runtime_stats::{RuntimeCacheStatus, RuntimeStatusPublisher};

impl MavenMcpServer {
    pub(super) fn publish_runtime_status(&self) {
        if let Some(status) = &self.runtime_status {
            publish_runtime_status(&self.projects, status);
        }
    }

    /// A cache hit does not write the status file: hits are coalesced into one write at most
    /// [`crate::runtime_stats::HIT_PUBLICATION_DELAY`] after the previous write.
    pub(super) fn publish_runtime_status_after_hit(&self) {
        let Some(status) = &self.runtime_status else {
            return;
        };
        let Some(delay) = status.record_hit() else {
            return;
        };
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) if !delay.is_zero() => runtime,
            _ => return flush_runtime_hits(&self.projects, status),
        };
        // Weak handles: a pending write must not keep a stopped server's state alive.
        let projects = Arc::downgrade(&self.projects);
        let status = Arc::downgrade(status);
        runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            if let (Some(projects), Some(status)) = (projects.upgrade(), status.upgrade()) {
                flush_runtime_hits(&projects, &status);
            }
        });
    }
}

/// A request awaiting a project's index build. When the request is cancelled, nothing after
/// its await runs, while the build's blocking work keeps running and the project keeps
/// reporting `building`. The guard then publishes the status again once that work has
/// released the build owner, so the status shows the real state without a further request.
pub(super) struct BuildStatusGuard {
    pub(super) projects: Weak<Mutex<ProjectCache>>,
    pub(super) status: Option<Weak<RuntimeStatusPublisher>>,
    pub(super) cell: BuildCell,
    pub(super) owner: BuildOwner,
    /// The request is still waiting for the build; cleared once the outcome is known.
    pub(super) awaiting: bool,
}

impl Drop for BuildStatusGuard {
    fn drop(&mut self) {
        if !self.awaiting {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Only the owner clone moved into the task may remain from this request; the cell
        // clone would report the build as live.
        drop(std::mem::take(&mut self.cell));
        let owner = std::mem::take(&mut self.owner);
        let (projects, status) = (self.projects.clone(), self.status.clone());
        runtime.spawn(async move {
            drop(owner.lock().await);
            drop(owner);
            let status = status.and_then(|status| status.upgrade());
            if let (Some(projects), Some(status)) = (projects.upgrade(), status) {
                publish_runtime_status(&projects, &status);
            }
        });
    }
}

/// Registers the runtime status file. Statistics are diagnostic only, so a failure is one
/// warning and the server continues without them. The event carries a closed `error_kind`,
/// never the error text, which can quote the directory path.
pub(super) fn register_runtime_status(config: &Config) -> Option<Arc<RuntimeStatusPublisher>> {
    match RuntimeStatusPublisher::register(config) {
        Ok(publisher) => Some(Arc::new(publisher)),
        Err(error) => {
            tracing::warn!(
                error_kind = %error_category(&error),
                "runtime status unavailable; serving without `maven-mcp stats` data; \
                 set MAVEN_MCP_RUNTIME_DIR (or XDG_RUNTIME_DIR, or HOME) to a directory you own"
            );
            None
        }
    }
}

fn publish_runtime_status(projects: &Mutex<ProjectCache>, status: &RuntimeStatusPublisher) {
    let Ok(projects) = projects.lock() else {
        return;
    };
    let cache = projects.runtime_cache();
    let published = status.update_cache(cache.clone(), projects.runtime_projects());
    log_runtime_publication("update", &cache, &published);
}

fn flush_runtime_hits(projects: &Mutex<ProjectCache>, status: &RuntimeStatusPublisher) {
    let Ok(projects) = projects.lock() else {
        return;
    };
    let cache = projects.runtime_cache();
    let published = status.flush_hits(cache.clone(), projects.runtime_projects());
    log_runtime_publication("hit_flush", &cache, &published);
}

/// A failed status write only affects `maven-mcp stats`, so it is a debug event; the counters
/// are the published figures, never a project path.
fn log_runtime_publication(
    kind: &'static str,
    cache: &RuntimeCacheStatus,
    published: &anyhow::Result<()>,
) {
    match published {
        Ok(()) => tracing::debug!(
            kind = %kind,
            entries = cache.entries,
            runners = cache.runners,
            hits = cache.hits,
            misses = cache.misses,
            evictions = cache.evictions,
            invalidations = cache.invalidations,
            retained_bytes = cache.retained_bytes,
            "runtime status published"
        ),
        Err(error) => tracing::debug!(
            kind = %kind,
            error_kind = %error_category(error),
            "runtime status not published"
        ),
    }
}
