//! One index build of one project generation: the checks on its classpath, the artifact
//! stamps, the memory budget, the scan of the artifacts and the publication of the index.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use rmcp::ErrorData;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use super::MavenMcpServer;
use super::classpath_failure::ClasspathFailure;
use super::classpath_resolution::ResolvedClasspath;
use super::failure::read_error;
use super::index_persist::PersistedBuild;
use super::persistence::Persistence;
use crate::index::{
    BuildMemory, BuildResources, IndexStats, MavenIndex, MemoryBudgetExceeded, PersistedRecords,
    ReactorLayout, RecordReuse, ScopedIndex, UnindexedClasspathEntry, UnindexedReason,
};
use crate::index_cache::PersistentIndexCache;
use crate::log_safety::elapsed_ms;
use crate::project_cache::{
    ArtifactFingerprint, BuildChange, BuildLedger, BuildOutcome, FinishedBuild, ProjectFingerprint,
    Publication, Reservation, ReserveError, RunnerSnapshot,
};

/// The running build: the project state it was started for.
#[derive(Clone, Copy)]
struct Build<'a> {
    root: &'a Path,
    snapshot: &'a RunnerSnapshot,
    generation: u64,
    started: Instant,
}

/// A classpath that passed every check made before the first artifact is read.
struct BuildClasspath {
    resolved: ResolvedClasspath,
    repository_root: Option<PathBuf>,
    modules: Vec<PathBuf>,
}

/// The memory a build starts with.
struct BuildBudget {
    reservation: Arc<Reservation>,
    extra_workers: usize,
    worker_reservation: Arc<Reservation>,
}

/// What the blocking job that reads the artifacts owns. `ownership` is the last field, so a
/// job that is dropped before it runs gives back its memory before another build may start.
struct ArtifactScan {
    cache: Option<Arc<PersistentIndexCache>>,
    reuse_records: bool,
    root: PathBuf,
    repository_root: Option<PathBuf>,
    modules: Vec<PathBuf>,
    classpath: Vec<PathBuf>,
    max_results: usize,
    max_source_bytes: usize,
    extra_workers: usize,
    worker_reservation: Arc<Reservation>,
    writes: Persistence,
    earlier_writes: Option<CancellationToken>,
    fingerprint: Arc<ProjectFingerprint>,
    artifacts: ArtifactFingerprint,
    ledger: BuildLedger,
    ownership: OwnedMutexGuard<()>,
}

/// What that job found, with the build ownership it hands back.
struct ScannedArtifacts {
    scoped: anyhow::Result<ScopedIndex>,
    /// The on-disk cache was busy or locked while it was read.
    contended: bool,
    state: ScanState,
    ownership: OwnedMutexGuard<()>,
}

/// What the publication of a scanned index needs besides the index.
struct ScanState {
    inputs_changed: bool,
    classes_changed: bool,
    artifacts: ArtifactFingerprint,
    ledger: BuildLedger,
}

impl ArtifactScan {
    fn run(self) -> ScannedArtifacts {
        let reader = self.cache.as_deref().and_then(PersistentIndexCache::reader);
        // An explicit refresh reads every archive again; its fresh records replace the
        // stored ones.
        let persisted: Option<&dyn PersistedRecords> = match &reader {
            Some(_) if !self.reuse_records => Some(&NoPersistedRecords),
            Some(reader) => Some(reader),
            None => None,
        };
        let build = |workers| {
            MavenIndex::build_scoped_with(
                self.repository_root.as_deref(),
                &ReactorLayout {
                    root: &self.root,
                    modules: &self.modules,
                },
                &self.classpath,
                self.max_results,
                self.max_source_bytes,
                BuildResources {
                    persisted,
                    workers,
                    memory: &self.ledger,
                },
            )
        };
        let mut scoped = build(1 + self.extra_workers);
        // The workers have ended, and their buffers with them.
        drop(self.worker_reservation);
        // Parallel workers claim several artifacts and their buffers at once, so
        // whether a project fits the budget is decided by a serial build.
        if self.extra_workers > 0 && is_over_budget(&scoped) {
            self.ledger.shrink(u64::MAX);
            scoped = build(1);
        }
        // Nor is it decided while a pending cache write holds memory.
        if is_over_budget(&scoped)
            && let Some(pending) = self.writes.pending().or(self.earlier_writes)
        {
            self.ledger.shrink(u64::MAX);
            tracing::debug!("project index build waits for pending cache writes");
            let cancel = crate::blocking::current_token();
            tokio::runtime::Handle::current().block_on(async {
                tokio::select! {
                    _ = pending.cancelled() => {}
                    _ = cancel.cancelled() => {}
                }
            });
            scoped = build(1);
        }
        // Files that changed while Maven and the indexer ran describe a different project.
        // The inputs are checked last: walking the class directories takes long, and
        // an archive replaced during that walk must not be missed.
        let classes_changed = !self.artifacts.class_directories_are_current();
        let inputs_changed =
            !self.fingerprint.is_current() || !self.artifacts.archives_are_current();
        ScannedArtifacts {
            scoped,
            contended: reader.is_some_and(|reader| reader.skips_persistence()),
            state: ScanState {
                inputs_changed,
                classes_changed,
                artifacts: self.artifacts,
                ledger: self.ledger,
            },
            ownership: self.ownership,
        }
    }
}

impl MavenMcpServer {
    /// `ownership` moves into every blocking job of the build, so it is released only when the
    /// build's blocking work has stopped, even after the request was cancelled. When only
    /// reactor class directories changed during the build, the index is discarded unless a
    /// waiting request accepts it marked as stale.
    pub(super) async fn try_build_index(
        &self,
        root: &Path,
        snapshot: &RunnerSnapshot,
        generation: u64,
        ownership: OwnedMutexGuard<()>,
    ) -> BuildOutcome {
        let build = Build {
            root,
            snapshot,
            generation,
            started: Instant::now(),
        };
        let (classpath, ownership) = match self.checked_classpath(build, ownership).await {
            Ok(checked) => checked,
            Err(error) => return BuildOutcome::Failed(error),
        };
        let stamped = self.stamp_artifacts(build, &classpath, ownership).await;
        let (artifacts, worker_bytes, ownership) = match stamped {
            Ok(stamped) => stamped,
            Err(error) => return BuildOutcome::Failed(error),
        };
        // Pending cache writes hold the indexes and payloads of earlier builds.
        let writes = self.persistence.clone();
        let earlier_writes = writes.pending();
        let pending = earlier_writes.is_some();
        let budget = match self.reserve_build(build, &artifacts, &worker_bytes, pending) {
            Ok(budget) => budget,
            Err(outcome) => return outcome,
        };
        // The ledger moves into the job: an abandoned build keeps counting against the memory
        // budget until its blocking thread has really stopped.
        let ledger = BuildLedger::new(Arc::clone(&self.projects), root, budget.reservation);
        let reuse_records = !self
            .lock_projects()
            .is_ok_and(|projects| projects.requires_full_rebuild(root));
        // A cache that was already contended is left alone, so the request waits only once.
        let cache = self
            .index_cache
            .clone()
            .filter(|_| !classpath.resolved.skip_persistence);
        let scan = ArtifactScan {
            cache,
            reuse_records,
            root: root.to_owned(),
            repository_root: classpath.repository_root,
            modules: classpath.modules,
            classpath: classpath.resolved.paths.clone(),
            max_results: self.config.max_results,
            max_source_bytes: self.config.max_source_bytes,
            extra_workers: budget.extra_workers,
            worker_reservation: budget.worker_reservation,
            writes,
            earlier_writes,
            fingerprint: Arc::clone(&snapshot.fingerprint),
            artifacts,
            ledger,
            ownership,
        };
        match self.blocking(move || scan.run()).await {
            Ok(scanned) => self.publish_scan(build, classpath.resolved, scanned),
            Err(error) => BuildOutcome::Failed(error),
        }
    }

    /// Resolves the classpath and rejects one that mixes repositories or has nothing to index.
    async fn checked_classpath(
        &self,
        build: Build<'_>,
        ownership: OwnedMutexGuard<()>,
    ) -> Result<(BuildClasspath, OwnedMutexGuard<()>), ErrorData> {
        let leave_cache_alone = self
            .lock_projects()
            .is_ok_and(|mut projects| projects.take_leave_cache_alone(build.root));
        let (mut resolved, ownership) = self
            .resolve_classpath(build.root, build.snapshot, ownership)
            .await?;
        resolved.skip_persistence |= leave_cache_alone;
        // The error's own text names both repository roots, which are host paths.
        let Ok(repository_root) = resolved.repository_root.clone() else {
            return Err(ClasspathFailure::MixedRepositories.into_error(
                "Maven classpath mixes entries from more than one local repository",
                &self.config.execution,
            ));
        };
        let modules = build.snapshot.runner.module_layout();
        let reactor = ReactorLayout {
            root: build.root,
            modules: &modules,
        };
        if !has_indexable_jars(&resolved.paths, &reactor, repository_root.is_some()) {
            return Err(ClasspathFailure::NoIndexableEntries.into_error(
                "Maven classpath did not contain indexable local repository JARs",
                &self.config.execution,
            ));
        }
        let checked = BuildClasspath {
            resolved,
            repository_root,
            modules,
        };
        Ok((checked, ownership))
    }

    /// Stamps every artifact of the classpath before it is read, and sizes the buffers of the
    /// index workers beyond the first.
    async fn stamp_artifacts(
        &self,
        build: Build<'_>,
        classpath: &BuildClasspath,
        ownership: OwnedMutexGuard<()>,
    ) -> Result<(ArtifactFingerprint, Vec<u64>, OwnedMutexGuard<()>), ErrorData> {
        // Class directories are stamped file by file, so editing a nested class invalidates.
        let stamped_paths = classpath.resolved.paths.clone();
        let stamped_repository = classpath.repository_root.clone();
        let stamped_root = build.root.to_owned();
        let stamped_modules = classpath.modules.clone();
        let (workers, max_source_bytes) =
            (self.config.max_index_workers, self.config.max_source_bytes);
        self.blocking(move || {
            let reactor = ReactorLayout {
                root: &stamped_root,
                modules: &stamped_modules,
            };
            // A class directory that does not exist yet is stamped as absent, so building
            // its module invalidates the index.
            let (unbuilt, present): (Vec<_>, Vec<_>) = stamped_paths
                .iter()
                .cloned()
                .partition(|path| reactor.unbuilt_output(path).is_some());
            let mut artifacts =
                ArtifactFingerprint::capture_trees(present.iter().flat_map(|path| {
                    [path.clone()]
                        .into_iter()
                        .chain(crate::index::source_jar_stamp_paths(
                            stamped_repository.as_deref(),
                            &reactor,
                            path,
                        ))
                }));
            artifacts.add_class_directories(unbuilt);
            let worker_bytes = crate::index::extra_worker_bytes(
                artifacts.file_lengths(),
                workers,
                max_source_bytes,
            );
            (artifacts, worker_bytes, ownership)
        })
        .await
    }

    /// Reserves the build's memory, and as many worker buffers as are spare. `writes_pending`
    /// lets a build over the budget start anyway, because pending cache writes will free some.
    fn reserve_build(
        &self,
        build: Build<'_>,
        artifacts: &ArtifactFingerprint,
        worker_bytes: &[u64],
        writes_pending: bool,
    ) -> Result<BuildBudget, BuildOutcome> {
        let Ok(mut projects) = self.lock_projects() else {
            return Err(poisoned_project_cache());
        };
        // The build claims each artifact's size as it reads it. The buffers of further
        // index workers come from what is free beyond one byte per classpath JAR byte,
        // about the size of an index, so a nearly full budget slows a build down
        // instead of rejecting it.
        let (reservation, (extra_workers, worker_reservation)) =
            match projects.reserve(build.root, build.generation, 0) {
                Ok(reservation) => (
                    reservation,
                    projects.reserve_spare(artifacts.file_bytes(), worker_bytes),
                ),
                Err(ReserveError::Stale) => {
                    return Err(BuildOutcome::Stale(BuildChange::Inputs));
                }
                // The build's first claim decides, after it has waited for the writes.
                Err(ReserveError::OverBudget { .. }) if writes_pending => (
                    projects.hold(0),
                    projects.reserve_spare(artifacts.file_bytes(), worker_bytes),
                ),
                Err(ReserveError::OverBudget { needed, limit }) => {
                    return Err(BuildOutcome::Failed(read_error(
                        MemoryBudgetExceeded { needed, limit }.into(),
                    )));
                }
            };
        Ok(BuildBudget {
            reservation,
            extra_workers,
            worker_reservation,
        })
    }

    /// Publishes the scanned index unless it is incomplete or outdated, and starts its cache
    /// write. The build ownership is held until this returns.
    fn publish_scan(
        &self,
        build: Build<'_>,
        classpath: ResolvedClasspath,
        scanned: ScannedArtifacts,
    ) -> BuildOutcome {
        let ScannedArtifacts {
            scoped,
            contended,
            state,
            ownership: _ownership,
        } = scanned;
        let scoped = match scoped {
            Ok(scoped) => scoped,
            Err(error) => {
                return BuildOutcome::Failed(read_error(error));
            }
        };
        // The next step follows the first reason in the order the message counts them.
        if let Some(reason) = scoped.unindexed.iter().map(|entry| entry.reason).min() {
            return BuildOutcome::Failed(ClasspathFailure::UnindexableEntries(reason).into_error(
                &unindexed_classpath_message(&scoped.unindexed),
                &self.config.execution,
            ));
        }
        let mut index = scoped.index;
        let runner = &build.snapshot.runner;
        let mut unbuilt = scoped
            .unbuilt
            .iter()
            .map(|pom| runner.module_selector(pom))
            .collect::<Vec<_>>();
        unbuilt.sort();
        index.set_unbuilt_modules(unbuilt);
        if state.classes_changed {
            index.mark_stale_reactor_outputs();
        }
        let index = Arc::new(index);
        match self.publish_index(build, &classpath, &index, &scoped.records, state) {
            Err(outcome) => outcome,
            Ok(Publication::Stale) => BuildOutcome::Stale(BuildChange::Inputs),
            Ok(Publication::Retained | Publication::Uncached) => {
                if self.index_cache.is_some() && !(classpath.skip_persistence || contended) {
                    self.spawn_persistence(build, classpath, &index, scoped.records);
                }
                BuildOutcome::Built(index)
            }
        }
    }

    /// Hands the index to the project cache, under one lock with the check that the project
    /// did not change while it was built.
    fn publish_index(
        &self,
        build: Build<'_>,
        classpath: &ResolvedClasspath,
        index: &Arc<MavenIndex>,
        records: &RecordReuse,
        state: ScanState,
    ) -> Result<Publication, BuildOutcome> {
        let Build {
            root,
            snapshot,
            generation,
            started,
        } = build;
        let Ok(mut projects) = self.lock_projects() else {
            return Err(poisoned_project_cache());
        };
        if state.inputs_changed
            || (state.classes_changed && !projects.accepts_stale_outputs(root, generation))
        {
            let change = if state.inputs_changed || !projects.is_current(root, generation) {
                BuildChange::Inputs
            } else {
                BuildChange::ClassDirectories
            };
            projects.invalidate_generation(root, generation);
            return Err(BuildOutcome::Stale(change));
        }
        if self.index_cache.is_some() {
            projects.record_persisted_use(
                classpath.persisted,
                records.reused.len() as u64,
                records.built as u64,
            );
        }
        let publication = projects.publish(
            root,
            generation,
            index,
            FinishedBuild {
                artifacts: state.artifacts,
                classpath_entries: classpath.paths.len(),
                duration: started.elapsed(),
            },
            Arc::clone(&snapshot.fingerprint),
            state.ledger.into_reservation(),
        );
        if publication != Publication::Stale {
            projects.finish_full_rebuild(root, generation);
            // A stale publication is logged by `build_index`, like every unbuilt outcome.
            log_build_finished(&BuildSummary {
                generation,
                stats: index.stats(),
                classpath_entries: classpath.paths.len(),
                persisted_classpath: classpath.persisted,
                records_reused: records.reused.len(),
                records_built: records.built,
                publication,
                duration_ms: elapsed_ms(started),
            });
        }
        Ok(publication)
    }

    fn spawn_persistence(
        &self,
        build: Build<'_>,
        classpath: ResolvedClasspath,
        index: &Arc<MavenIndex>,
        records: RecordReuse,
    ) {
        let server = self.clone();
        let persisted = PersistedBuild {
            root: build.root.to_owned(),
            generation: build.generation,
            context: classpath.context,
            fingerprint: Arc::clone(&build.snapshot.fingerprint),
            classpath: classpath.paths,
            inputs: classpath.inputs,
            index: Arc::clone(index),
            records,
        };
        self.persistence
            .spawn(async move { server.persist_build(persisted).await });
    }
}

fn poisoned_project_cache() -> BuildOutcome {
    BuildOutcome::Failed(ErrorData::internal_error("project cache is poisoned", None))
}

fn is_over_budget<T>(built: &anyhow::Result<T>) -> bool {
    built
        .as_ref()
        .is_err_and(|error| error.is::<MemoryBudgetExceeded>())
}

/// The safe figures of one published index build: counts and sizes only.
struct BuildSummary {
    generation: u64,
    stats: IndexStats,
    classpath_entries: usize,
    persisted_classpath: bool,
    records_reused: usize,
    records_built: usize,
    publication: Publication,
    duration_ms: u64,
}

fn log_build_finished(summary: &BuildSummary) {
    let result = match summary.publication {
        Publication::Retained => "retained",
        Publication::Uncached => "uncached",
        Publication::Stale => "stale",
    };
    tracing::debug!(
        generation = summary.generation,
        result = %result,
        jar_count = summary.stats.jar_count,
        source_jar_count = summary.stats.source_jar_count,
        class_count = summary.stats.class_count,
        unique_class_count = summary.stats.unique_class_count,
        artifact_count = summary.stats.artifact_count,
        skipped_classes = summary.stats.skipped_classes,
        skipped_oversized_classes = summary.stats.skipped_oversized_classes,
        duplicate_entries = summary.stats.duplicate_entries,
        unaddressable_entries = summary.stats.unaddressable_entries,
        classpath_entries = summary.classpath_entries,
        persisted_classpath = summary.persisted_classpath,
        records_reused = summary.records_reused,
        records_built = summary.records_built,
        duration_ms = summary.duration_ms,
        "project index build finished"
    );
}

/// The records of a build that must read every archive again: nothing is reused, but the
/// fresh records are still stamped and persisted.
struct NoPersistedRecords;

impl PersistedRecords for NoPersistedRecords {
    fn load(&self, _: &Path) -> Option<Vec<u8>> {
        None
    }
}

/// A classpath is indexable when it names repository artifacts below a recognized repository
/// root, or reactor outputs of the project. Entries that are neither fail the build later.
fn has_indexable_jars(
    paths: &[PathBuf],
    reactor: &ReactorLayout<'_>,
    has_repository: bool,
) -> bool {
    has_repository
        || paths
            .iter()
            .any(|path| path.starts_with(reactor.root) || reactor.output_module(path).is_some())
}

const MAX_REPORTED_UNINDEXED_ENTRIES: usize = 3;

/// Explains why a classpath could not be indexed completely: counts per reason and the file
/// names, not the full local paths, of the first entries.
fn unindexed_classpath_message(unindexed: &[UnindexedClasspathEntry]) -> String {
    let mut counts = BTreeMap::<UnindexedReason, usize>::new();
    for entry in unindexed {
        *counts.entry(entry.reason).or_default() += 1;
    }
    let reasons = counts
        .iter()
        .map(|(reason, count)| format!("{count} {}", reason.description()))
        .collect::<Vec<_>>()
        .join(", ");
    let names = unindexed
        .iter()
        .take(MAX_REPORTED_UNINDEXED_ENTRIES)
        .map(|entry| {
            entry.path.file_name().map_or_else(
                || "?".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let more = if unindexed.len() > MAX_REPORTED_UNINDEXED_ENTRIES {
        ", …"
    } else {
        ""
    };
    format!(
        "{} selected classpath entries cannot be indexed ({reasons}: {names}{more}); the project index was not built because it would be incomplete",
        unindexed.len()
    )
}
