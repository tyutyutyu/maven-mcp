//! The classpath of one index build: the stored manifest or Maven's output, with the local
//! repository root and the stamped resolution inputs.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use rmcp::ErrorData;
use tokio::sync::OwnedMutexGuard;

use super::MavenMcpServer;
use super::classpath_failure::{ClasspathFailure, classify_maven_failure};
use crate::config::Config;
use crate::index::repository_root::{MixedRepositories, derive_repository_root};
use crate::index_cache::{
    ClasspathManifest, ContextSources, ResolutionInputs, ResolutionSources, classpath_context,
    decode_payload, resolution_inputs,
};
use crate::project::{MavenBuildOutcome, MavenBuildResult, MavenClasspathPaths};
use crate::project_cache::RunnerSnapshot;

/// Where a build's classpath came from.
pub(super) struct ResolvedClasspath {
    pub(super) paths: Vec<PathBuf>,
    /// Read from a valid on-disk manifest instead of running Maven.
    pub(super) persisted: bool,
    /// Stamps of every resolution input, captured as Maven returned the classpath; `None`
    /// when an input is unidentifiable or changed after Maven started, so the classpath must
    /// not be persisted.
    pub(super) inputs: Option<ResolutionInputs>,
    /// The persisted classpath context of the resolution; empty without an on-disk cache.
    pub(super) context: String,
    /// The on-disk cache was busy or locked, so this request leaves it alone.
    pub(super) skip_persistence: bool,
    /// The local repository root derived once from `paths`, or the error of a classpath that
    /// mixes repositories.
    pub(super) repository_root: Result<Option<PathBuf>, MixedRepositories>,
}

/// The derived repository root and the stamped resolution inputs of a fresh classpath.
type RootAndInputs = (
    Result<Option<PathBuf>, MixedRepositories>,
    Option<ResolutionInputs>,
    OwnedMutexGuard<()>,
);

impl MavenMcpServer {
    /// The classpath of the project's current context: a valid on-disk manifest when one
    /// exists and nothing invalidated it, otherwise Maven's `dependency:build-classpath`
    /// output (see [`Self::run_classpath_goals`]). The context reads the
    /// project's configuration files, so it is derived in the blocking manifest lookup;
    /// `ownership` moves through it like through every other blocking job.
    pub(super) async fn resolve_classpath(
        &self,
        root: &Path,
        snapshot: &RunnerSnapshot,
        ownership: OwnedMutexGuard<()>,
    ) -> Result<(ResolvedClasspath, OwnedMutexGuard<()>), ErrorData> {
        let reusable = self
            .lock_projects()
            .is_ok_and(|projects| projects.may_reuse_persisted_classpath(root));
        let (persisted, context, skip_persistence, ownership) = match self.index_cache.clone() {
            Some(cache) => {
                let root = root.to_owned();
                let config = self.config.clone();
                let runner = Arc::clone(&snapshot.runner);
                let fingerprint = Arc::clone(&snapshot.fingerprint);
                self.blocking(move || {
                    let context = classpath_context(&ContextSources {
                        root: &root,
                        config: &config,
                        reactor_poms: &runner.reactor_poms(),
                        installation: &runner.installation_configuration(),
                    });
                    let reader = reusable.then(|| cache.reader()).flatten();
                    let classpath = reader
                        .as_ref()
                        .and_then(|reader| reader.load_classpath(&context))
                        .and_then(|payload| decode_payload::<ClasspathManifest>(&payload).ok())
                        .and_then(|manifest| {
                            let environment = &config.execution.child_environment;
                            manifest.reusable_classpath(&context, &fingerprint, environment)
                        })
                        .map(|(paths, inputs)| {
                            let repository_root = repository_root_for(&paths, &root, &config);
                            (paths, inputs, repository_root)
                        });
                    let skip = reader.is_some_and(|reader| reader.skips_persistence());
                    (classpath, context, skip, ownership)
                })
                .await?
            }
            None => (None, String::new(), false, ownership),
        };
        if let Some((paths, inputs, repository_root)) = persisted {
            return Ok((
                ResolvedClasspath {
                    paths,
                    persisted: true,
                    inputs: Some(inputs),
                    context,
                    skip_persistence,
                    repository_root,
                },
                ownership,
            ));
        }
        let started = SystemTime::now();
        let classpath = self.run_classpath_goals(snapshot).await?;
        if classpath.paths_incomplete {
            let (failure, problem) = if classpath.build.run.stdout_truncated {
                (
                    ClasspathFailure::OutputTruncated,
                    "truncated at MAX_MAVEN_OUTPUT_BYTES",
                )
            } else {
                (ClasspathFailure::MalformedOutput, "malformed")
            };
            return Err(failure.into_error(
                &format!(
                    "Maven classpath output was {problem}; the project index was not built because it would be incomplete"
                ),
                &self.config.execution,
            ));
        }
        let (repository_root, inputs, ownership) = self
            .derive_root_and_capture_inputs(
                root,
                snapshot,
                &classpath.paths,
                started,
                self.index_cache.is_some(),
                ownership,
            )
            .await?;
        Ok((
            ResolvedClasspath {
                paths: classpath.paths,
                persisted: false,
                inputs,
                context,
                skip_persistence,
                repository_root,
            },
            ownership,
        ))
    }

    /// The successful classpath run of one build. Only after a run that failed because a
    /// reactor sibling is not built, the goal runs once more in a way that lists the sibling's
    /// output directory; when that fails too, the first failure is reported.
    async fn run_classpath_goals(
        &self,
        snapshot: &RunnerSnapshot,
    ) -> Result<MavenClasspathPaths, ErrorData> {
        let runner = &snapshot.runner;
        let classpath = runner.build_index_classpath_paths().await;
        if classpath.build.outcome == MavenBuildOutcome::Success {
            return Ok(classpath);
        }
        let failure = classify_maven_failure(
            &classpath.build,
            runner.reactor_coordinates(),
            self.config.execution.network_enabled,
        );
        if failure == ClasspathFailure::UnresolvedReactorSibling {
            tracing::debug!(
                reason = %"unresolved_reactor_sibling",
                "project index classpath is resolved again behind test-compile"
            );
            let retried = runner.build_unbuilt_reactor_classpath_paths().await;
            if retried.build.outcome == MavenBuildOutcome::Success {
                return Ok(retried);
            }
        }
        Err(failure.into_error(
            &format!(
                "cannot build Maven classpath for project index: {}",
                maven_failure_detail(&classpath.build)
            ),
            &self.config.execution,
        ))
    }

    /// Derives the local repository root of the classpath Maven just returned, once, and stamps
    /// every input of it when `capture` is set. Only inputs that were already settled when Maven
    /// `started` describe what Maven read: a file changed during the run or the following index
    /// build yields `None`, so that classpath is never persisted. Both steps touch the file
    /// system, so they run as one blocking job.
    async fn derive_root_and_capture_inputs(
        &self,
        root: &Path,
        snapshot: &RunnerSnapshot,
        classpath: &[PathBuf],
        started: SystemTime,
        capture: bool,
        ownership: OwnedMutexGuard<()>,
    ) -> Result<RootAndInputs, ErrorData> {
        let root = root.to_owned();
        let config = self.config.clone();
        let runner = Arc::clone(&snapshot.runner);
        let project = Arc::clone(&snapshot.fingerprint);
        let classpath = classpath.to_vec();
        self.blocking(move || {
            let repository_root = repository_root_for(&classpath, &root, &config);
            let inputs = match (&repository_root, capture) {
                // A mixed classpath fails the build explicitly; the inputs are not needed then.
                (Ok(repository_root), true) => {
                    let reactor_poms = runner.reactor_poms();
                    let installation = runner.installation_configuration();
                    resolution_inputs(&ResolutionSources {
                        root: &root,
                        config: &config,
                        classpath: &classpath,
                        repository_root: repository_root.as_deref(),
                        reactor_poms: &reactor_poms,
                        installation: &installation,
                    })
                    .filter(|inputs| {
                        project.was_settled_at(started) && inputs.was_settled_at(started)
                    })
                }
                _ => None,
            };
            (repository_root, inputs, ownership)
        })
        .await
    }
}

const MAX_MAVEN_FAILURE_DETAIL_CHARS: usize = 2_048;

fn maven_failure_detail(build: &MavenBuildResult) -> String {
    let error_lines = [&build.run.stderr, &build.run.stdout]
        .into_iter()
        .flat_map(|output| output.lines())
        .map(str::trim)
        .filter(|line| line.contains("[ERROR]") && *line != "[ERROR]")
        .collect::<Vec<_>>();
    let fallback_lines = [&build.run.stderr, &build.run.stdout]
        .into_iter()
        .flat_map(|output| output.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let detail = if error_lines.is_empty() {
        fallback_lines.collect::<Vec<_>>().join("\n")
    } else {
        error_lines.join("\n")
    };
    if detail.is_empty() {
        return build.run.exit_code.map_or_else(
            || {
                format!(
                    "Maven failed with outcome {:?} without diagnostic output",
                    build.outcome
                )
            },
            |code| format!("Maven exited with status {code} without diagnostic output"),
        );
    }
    let mut bounded = detail
        .chars()
        .take(MAX_MAVEN_FAILURE_DETAIL_CHARS + 1)
        .collect::<String>();
    if bounded.chars().count() > MAX_MAVEN_FAILURE_DETAIL_CHARS {
        bounded = bounded
            .chars()
            .take(MAX_MAVEN_FAILURE_DETAIL_CHARS - 1)
            .collect();
        bounded.push('…');
    }
    bounded
}

fn repository_root_for(
    paths: &[PathBuf],
    project_root: &Path,
    config: &Config,
) -> Result<Option<PathBuf>, MixedRepositories> {
    derive_repository_root(
        paths,
        project_root,
        config.execution.execution_repository.as_deref(),
    )
}
