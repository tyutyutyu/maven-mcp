//! The on-disk cache side of published builds: what is written, and forgetting the stored
//! classpaths of a project.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, PoisonError},
    time::Instant,
};

use super::MavenMcpServer;
use crate::blocking::{HeavyWork, HeavyWorkError};
use crate::index::{MavenIndex, RecordReuse};
use crate::index_cache::{
    CacheUpdate, ClasspathManifest, ResolutionInputs, encode_payload, is_contended,
    log_persistence_skip,
};
use crate::log_safety::{elapsed_ms, error_category};
use crate::project_cache::ProjectFingerprint;

/// A published build whose derived data goes to the on-disk cache.
pub(super) struct PersistedBuild {
    pub(super) root: PathBuf,
    pub(super) generation: u64,
    pub(super) context: String,
    pub(super) fingerprint: Arc<ProjectFingerprint>,
    pub(super) classpath: Vec<PathBuf>,
    pub(super) inputs: Option<ResolutionInputs>,
    pub(super) index: Arc<MavenIndex>,
    pub(super) records: RecordReuse,
}

impl MavenMcpServer {
    /// Writes a published build's new records, its classpath manifest and the reuse of its
    /// cached records to the on-disk cache, in the background. A failure only loses the cached
    /// copy. The compressed payloads are counted in the memory budget until they are written;
    /// one that does not fit what is free of it is not persisted. The index is released once
    /// its records are encoded. The manifest is written only while every resolution input
    /// still has the stamp captured with Maven's run and the project was not invalidated
    /// since the build. Classpaths that could not be forgotten earlier are deleted first, else
    /// nothing is written. When the project was invalidated while the write ran, the manifest
    /// is forgotten again.
    pub(super) async fn persist_build(&self, build: PersistedBuild) {
        let Some(cache) = self.index_cache.clone() else {
            return;
        };
        let started = Instant::now();
        let stale = self
            .lock_projects()
            .is_ok_and(|projects| projects.has_stale_classpaths(&build.root));
        if stale
            && !self
                .forget_persisted_classpaths(&self.persist_work, &build.root)
                .await
        {
            return;
        }
        let config = self.config.clone();
        let projects = Arc::clone(&self.projects);
        let root = build.root.clone();
        let generation = build.generation;
        let written = self
            .persist_work
            .run(move || {
                let is_current = || {
                    projects
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_current(&build.root, build.generation)
                };
                let reservation = projects
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .hold(0);
                let hold = |bytes| {
                    projects
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .grow_spare(&reservation, bytes)
                };
                let manifest = build
                    .inputs
                    .filter(|_| is_current())
                    .filter(|inputs| inputs.is_current(&config.execution.child_environment))
                    .and_then(|inputs| {
                        ClasspathManifest::settled(
                            &build.context,
                            &build.fingerprint,
                            inputs,
                            build.classpath,
                        )
                    })
                    .and_then(|manifest| encode_payload(&manifest).ok())
                    .filter(|payload| hold(payload.len() as u64));
                let RecordReuse { reused, fresh, .. } = build.records;
                let records = build.index.persistable_records(&fresh, hold)?;
                // The write can wait long for the database; the index must not wait with it.
                drop(build.index);
                tracing::debug!("index cache records encoded");
                anyhow::Ok(
                    cache.write(&CacheUpdate {
                        classpath: manifest
                            .filter(|_| is_current())
                            .map(|payload| (build.context.as_str(), payload)),
                        records: &records,
                        reused: &reused,
                    }),
                )
            })
            .await;
        match written {
            Ok(Ok(Ok(()))) => {
                tracing::debug!(duration_ms = elapsed_ms(started), "index cache written");
            }
            Ok(Ok(Err(error))) if is_contended(&error) => log_persistence_skip(&error),
            Ok(Ok(Err(error))) => {
                tracing::warn!(
                    error_kind = %error_category(&error),
                    "cannot write the index cache"
                );
            }
            // The server is shutting down.
            Ok(Err(_)) | Err(HeavyWorkError::Cancelled) => return,
            Err(_) => tracing::warn!(error_kind = %"heavy_work", "cannot write the index cache"),
        }
        let current = self
            .lock_projects()
            .is_ok_and(|projects| projects.is_current(&root, generation));
        if !current {
            self.forget_persisted_classpaths(&self.persist_work, &root)
                .await;
        }
    }

    /// Makes the next build of the project at `root` resolve its classpath through Maven, in
    /// this process and in every other process sharing the on-disk cache, whatever
    /// environment the stored classpaths were resolved with. `false` when they could not be
    /// deleted: this process then ignores them until a later write has deleted them.
    pub(super) async fn forget_persisted_classpaths(&self, pool: &HeavyWork, root: &Path) -> bool {
        let Some(cache) = self.index_cache.clone() else {
            return true;
        };
        let project = root.to_owned();
        let forgotten = match pool
            .run(move || cache.forget_project_classpaths(&project))
            .await
        {
            Ok(Ok(())) => true,
            Ok(Err(error)) if is_contended(&error) => {
                log_persistence_skip(&error);
                false
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    error_kind = %error_category(&error),
                    "cannot forget a cached classpath"
                );
                false
            }
            Err(_) => {
                tracing::warn!(
                    error_kind = %"heavy_work",
                    "cannot forget a cached classpath"
                );
                false
            }
        };
        if let Ok(mut projects) = self.lock_projects() {
            projects.set_stale_classpaths(root, !forgotten);
        }
        forgotten
    }
}
