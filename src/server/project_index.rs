//! The runner and the lazy index of one trusted project: lookup, validation, the single
//! build per generation, invalidation and refresh.

use std::{
    env,
    path::{Path, PathBuf},
    sync::{Arc, MutexGuard},
    time::{Duration, Instant},
};

use rmcp::{ErrorData, model::ErrorCode};

use super::MavenMcpServer;
use super::classpath_failure::ClasspathFailure;
use super::requests::Indexed;
use super::runtime_publish::BuildStatusGuard;
use crate::index::{IndexStats, MavenIndex};
use crate::log_safety::{elapsed_ms, error_category};
use crate::project::{
    MavenRunner, UNTRUSTED_PROJECT, UnusableExecutable, canonical_project_root,
    recheck_project_root, resolve_trusted_path,
};
use crate::project_cache::{
    BuildChange, BuildOutcome, BuildOwner, IndexLookup, ProjectCache, ProjectFingerprint,
    RunnerSnapshot,
};

/// Builds one request waits for while the project model or a classpath archive keeps changing
/// during them; after the last one the request fails. Changes of reactor class directories
/// alone discard at most one build a request waits for: the next one, also one that another
/// request started, is published with stale reactor outputs.
const MAX_INDEX_BUILD_ATTEMPTS: usize = 4;
/// Pause after a discarded build, so that a running compiler or copy can finish.
const BUILD_SETTLE_WAIT: Duration = Duration::from_millis(500);

/// Why a project has no runner.
enum RunnerFailure {
    /// The error every tool reports as it is.
    Request(ErrorData),
    /// An index-backed tool reports this as a classpath resolution failure.
    UnusableExecutable(String),
}

impl From<ErrorData> for RunnerFailure {
    fn from(error: ErrorData) -> Self {
        Self::Request(error)
    }
}

impl MavenMcpServer {
    /// Resolves the project's index and evaluates `work` on it as a heavy job.
    pub(super) async fn query<T, F>(
        &self,
        project_path: &str,
        work: F,
    ) -> Result<Indexed<T>, ErrorData>
    where
        F: FnOnce(&MavenIndex) -> T + Send + 'static,
        T: Send + 'static,
    {
        let index = self.index_for(project_path).await?;
        self.blocking(move || Indexed::new(&index, work(&index)))
            .await
    }

    pub(super) fn lock_projects(&self) -> Result<MutexGuard<'_, ProjectCache>, ErrorData> {
        self.projects
            .lock()
            .map_err(|_| ErrorData::internal_error("project cache is poisoned", None))
    }

    /// Canonicalizes `project_path` and requires it inside a host-trusted directory tree.
    /// Trust is decided first: only a trusted path is told what else is wrong with it.
    pub(super) fn trusted_project_root(&self, project_path: &str) -> Result<PathBuf, ErrorData> {
        let path = Path::new(project_path);
        let trusted = &self.config.execution.trusted_project_directories;
        let root = if path.is_absolute() {
            let Some(resolved) = resolve_trusted_path(path, trusted) else {
                tracing::debug!(
                    reason = %"outside_trusted_directories",
                    trusted_directories = trusted.len(),
                    "project path rejected"
                );
                return Err(ErrorData::invalid_params(UNTRUSTED_PROJECT, None));
            };
            recheck_project_root(resolved)
        } else {
            // Rejected by `canonical_project_root` without looking at the file system.
            canonical_project_root(path)
        };
        root.map_err(|error| {
            tracing::debug!(
                reason = %"invalid_project_path",
                error_kind = %error_category(&error),
                "project path rejected"
            );
            ErrorData::invalid_params(error.to_string(), None)
        })
    }

    pub(super) fn runner_for(&self, project_path: &str) -> Result<Arc<MavenRunner>, ErrorData> {
        match self.project_runner(project_path) {
            Ok((_, snapshot)) => Ok(snapshot.runner),
            Err(RunnerFailure::Request(error)) => Err(error),
            Err(RunnerFailure::UnusableExecutable(reason)) => {
                Err(ErrorData::invalid_params(reason, None))
            }
        }
    }

    /// Returns the project's runner, re-reading the reactor model when a POM, the wrapper or
    /// the Maven configuration changed or Maven ran in the project since it was discovered.
    fn project_runner(
        &self,
        project_path: &str,
    ) -> Result<(PathBuf, RunnerSnapshot), RunnerFailure> {
        let root = self.trusted_project_root(project_path)?;
        let cached = self.lock_projects()?.runner(&root);
        let miss_reason = match cached.as_ref() {
            None => "absent",
            Some(snapshot) if snapshot.revalidate => "maven_ran",
            Some(snapshot)
                if !snapshot.fingerprint.is_current()
                    || snapshot.runner.wrapper_lost_executable_bit() =>
            {
                "project_changed"
            }
            Some(snapshot) => {
                tracing::debug!("project runner cache hit");
                return Ok((root, snapshot.clone()));
            }
        };
        tracing::debug!(reason = %miss_reason, "project runner cache miss");
        let discovered = match &cached {
            Some(snapshot) => snapshot
                .runner
                .rediscover(&self.config.execution, Arc::clone(&self.execution_permit)),
            None => MavenRunner::discover_canonical_with_permit(
                root.clone(),
                &self.config.execution,
                Arc::clone(&self.execution_permit),
            ),
        };
        let runner = match discovered {
            Ok(runner) => Arc::new(runner),
            Err(error) => {
                tracing::debug!(
                    error_kind = %error_category(&error),
                    "project runner discovery failed"
                );
                self.lock_projects()?.discard_project(&root);
                self.publish_runtime_status();
                return Err(if error.is::<UnusableExecutable>() {
                    RunnerFailure::UnusableExecutable(error.to_string())
                } else {
                    ErrorData::invalid_params(error.to_string(), None).into()
                });
            }
        };
        tracing::debug!(
            modules = runner.project().modules.len(),
            "project runner discovered"
        );
        let fingerprint = ProjectFingerprint::capture(runner.fingerprint_paths());
        let snapshot = self
            .lock_projects()?
            .install_runner(&root, runner, fingerprint);
        self.publish_runtime_status();
        Ok((root, snapshot))
    }

    pub(super) async fn index_for(&self, project_path: &str) -> Result<Arc<MavenIndex>, ErrorData> {
        let mut input_changes = 0;
        let mut class_directories_changed = false;
        while input_changes < MAX_INDEX_BUILD_ATTEMPTS {
            let (root, snapshot) =
                self.project_runner(project_path)
                    .map_err(|failure| match failure {
                        RunnerFailure::Request(error) => error,
                        RunnerFailure::UnusableExecutable(reason) => ClasspathFailure::RunnerError
                            .into_error(
                                &format!(
                                    "cannot build Maven classpath for project index: {reason}"
                                ),
                                &self.config.execution,
                            ),
                    })?;
            let lookup = {
                let mut projects = self.lock_projects()?;
                let lookup = projects.lookup_index(&root, &snapshot.fingerprint);
                if class_directories_changed {
                    projects.accept_stale_outputs(&root);
                }
                lookup
            };
            match lookup {
                IndexLookup::Cached { entry, generation } => {
                    // Validation stats every stamped artifact and class-directory file: it
                    // blocks, but is short, so it never waits for a heavy slot.
                    let checked = Arc::clone(&entry);
                    if self
                        .light_blocking(move || checked.artifacts_are_current())
                        .await?
                    {
                        tracing::debug!(generation, "project index cache hit");
                        self.lock_projects()?.record_hit(&root);
                        self.publish_runtime_status_after_hit();
                        return Ok(Arc::clone(&entry.index));
                    }
                    tracing::debug!(
                        generation,
                        reason = %"artifacts_changed",
                        "project index invalidated"
                    );
                    self.lock_projects()?
                        .invalidate_generation(&root, generation);
                }
                IndexLookup::Build {
                    cell,
                    owner,
                    generation,
                } => {
                    tracing::debug!(generation, "project index cache miss");
                    // Reports the project as building while the build runs.
                    self.publish_runtime_status();
                    let mut build = BuildStatusGuard {
                        projects: Arc::downgrade(&self.projects),
                        status: self.runtime_status.as_ref().map(Arc::downgrade),
                        cell,
                        owner,
                        awaiting: true,
                    };
                    // The build future borrows the guard, so a cancelled request drops it, and
                    // with it every clone the build holds, before the guard.
                    let outcome = build
                        .cell
                        .get_or_init(|| {
                            self.build_index(&root, &snapshot, generation, Arc::clone(&build.owner))
                        })
                        .await
                        .clone();
                    build.awaiting = false;
                    self.publish_runtime_status();
                    match outcome {
                        BuildOutcome::Built(index) => return Ok(index),
                        BuildOutcome::Failed(error) => return Err(error),
                        BuildOutcome::Stale(change) => {
                            match change {
                                BuildChange::Inputs => input_changes += 1,
                                BuildChange::ClassDirectories => class_directories_changed = true,
                            }
                            if input_changes < MAX_INDEX_BUILD_ATTEMPTS {
                                tracing::debug!(generation, "project index build stale; retrying");
                                tokio::time::sleep(BUILD_SETTLE_WAIT).await;
                            }
                        }
                    }
                }
            }
        }
        Err(ErrorData::internal_error(
            "the project changed repeatedly while its index was being built; retry the request",
            None,
        ))
    }

    /// Runs the single build of one project generation; failures are shared with every waiter
    /// and leave the project ready for a retry.
    async fn build_index(
        &self,
        root: &Path,
        snapshot: &RunnerSnapshot,
        generation: u64,
        owner: BuildOwner,
    ) -> BuildOutcome {
        // Blocking work of a cancelled build of this generation may still run: wait for it.
        let ownership = owner.lock_owned().await;
        tracing::debug!(generation, "project index build started");
        let started = Instant::now();
        let outcome = self
            .try_build_index(root, snapshot, generation, ownership)
            .await;
        // A published build logs its own figures in `try_build_index`.
        let unbuilt = match &outcome {
            BuildOutcome::Built(_) => None,
            BuildOutcome::Stale(_) => Some("stale"),
            BuildOutcome::Failed(error) if error.code == ErrorCode::INVALID_PARAMS => {
                Some("invalid_params")
            }
            BuildOutcome::Failed(_) => Some("internal_error"),
        };
        if let Some(result) = unbuilt {
            tracing::debug!(
                generation,
                result = %result,
                duration_ms = elapsed_ms(started),
                "project index build finished"
            );
        }
        if matches!(outcome, BuildOutcome::Failed(_))
            && let Ok(mut projects) = self.lock_projects()
        {
            projects.finish_failed(root, generation);
        }
        outcome
    }

    /// Maven may have changed dependencies, sources, outputs or POMs: drop the project's
    /// index, abandon its running build and re-read the model on the next request.
    /// The project is named by the canonical root that its runner was trusted for, so the
    /// path the run may have replaced is not resolved again.
    pub(super) async fn invalidate_project(&self, root: &Path) -> Result<(), ErrorData> {
        {
            let mut projects = self.lock_projects()?;
            projects.invalidate_after_maven(root);
            // Until they are deleted, also when this request is cancelled while it waits.
            if self.index_cache.is_some() {
                projects.set_stale_classpaths(root, true);
            }
        }
        tracing::debug!(reason = %"maven_ran", "project cache invalidated");
        self.publish_runtime_status();
        // A write that already passed its check must not store the classpath afterwards.
        self.persistence.drained().await;
        self.forget_persisted_classpaths(&self.heavy_work, root)
            .await;
        Ok(())
    }

    /// Invalidates the trusted project's cached model and index, then rebuilds both. The
    /// rebuild starts Maven (the classpath goal) through the shared execution permit like any
    /// cold request. Only an index that was built after the invalidation counts as refreshed;
    /// every failure says the cache is already invalidated, so it is never reported as success.
    pub(super) async fn refresh_project(
        &self,
        project_path: &str,
    ) -> Result<Indexed<IndexStats>, ErrorData> {
        let root = self.trusted_project_root(project_path)?;
        {
            let mut projects = self.lock_projects()?;
            projects.invalidate_after_maven(&root);
            projects.require_full_rebuild(&root);
        }
        tracing::debug!(reason = %"refresh", "project cache invalidated");
        self.publish_runtime_status();
        // The rebuild's records must not be overwritten by those of an earlier build.
        self.persistence.drained().await;
        if !self
            .forget_persisted_classpaths(&self.heavy_work, &root)
            .await
        {
            self.lock_projects()?.leave_cache_alone_once(&root);
        }
        let index = self.index_for(project_path).await.map_err(|error| {
            ErrorData::new(
                error.code,
                format!(
                    "the project cache was invalidated but the refresh did not complete: {}",
                    error.message
                ),
                error.data,
            )
        })?;
        Ok(Indexed::new(&index, index.stats()))
    }

    pub(super) fn artifact_repository_for(&self, project_path: &str) -> Result<PathBuf, ErrorData> {
        self.runner_for(project_path)?;
        let repository = match &self.config.execution.execution_repository {
            Some(repository) => repository.clone(),
            None => PathBuf::from(env::var_os("HOME").ok_or_else(|| {
                ErrorData::invalid_params("HOME is required to locate the Maven repository", None)
            })?)
            .join(".m2/repository"),
        };
        if repository.exists() {
            repository.canonicalize().map_err(|error| {
                ErrorData::invalid_params(
                    format!("cannot access local Maven repository: {error}"),
                    None,
                )
            })
        } else if self.config.execution.execution_repository.is_some() {
            Err(ErrorData::invalid_params(
                "MAVEN_EXECUTION_REPO_PATH must name an existing directory",
                None,
            ))
        } else {
            Ok(repository)
        }
    }
}
