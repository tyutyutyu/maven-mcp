//! Cause categories of the classpath resolution failures that index-backed tools report, and
//! the next step each category names.
//!
//! None of them is caused by the request arguments, so every one is an internal error; a
//! rejected `project_path` stays an invalid-params error.

use std::collections::{BTreeMap, BTreeSet};

use rmcp::ErrorData;

use crate::config::MavenExecutionConfig;
use crate::index::UnindexedReason;
use crate::project::{MavenBuildOutcome, MavenBuildResult, strip_ansi};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClasspathFailure {
    /// Maven ran offline and a required artifact or plugin is not in the local repository.
    OfflineArtifactMissing,
    /// A reactor module depends on a sibling module that has not been built and installed.
    UnresolvedReactorSibling,
    Timeout,
    /// Maven could not be selected, started or supervised.
    RunnerError,
    /// Any other Maven failure.
    MavenError,
    /// The classpath output reached `MAX_MAVEN_OUTPUT_BYTES`.
    OutputTruncated,
    MalformedOutput,
    MixedRepositories,
    NoIndexableEntries,
    UnindexableEntries(UnindexedReason),
}

impl ClasspathFailure {
    pub(super) fn category(self) -> &'static str {
        match self {
            Self::OfflineArtifactMissing => "offline_artifact_missing",
            Self::UnresolvedReactorSibling => "unresolved_reactor_sibling",
            Self::Timeout => "timeout",
            Self::RunnerError => "runner_error",
            Self::MavenError => "maven_error",
            Self::OutputTruncated => "output_truncated",
            Self::MalformedOutput => "malformed_output",
            Self::MixedRepositories => "mixed_repositories",
            Self::NoIndexableEntries => "no_indexable_entries",
            Self::UnindexableEntries(_) => "unindexable_entries",
        }
    }

    /// One sentence. It names settings and tool calls, never a local path.
    fn next_step(self, execution: &MavenExecutionConfig) -> String {
        // Restricted `run_maven` applies the host's settings itself and refuses the repository
        // property; with arbitrary execution it injects nothing, so the arguments carry them.
        let unrestricted = execution.allow_arbitrary_execution;
        let repository = if unrestricted && execution.execution_repository.is_some() {
            ", adding \"-Dmaven.repo.local=<directory of MAVEN_EXECUTION_REPO_PATH>\""
        } else {
            ""
        };
        let offline = if unrestricted && !execution.network_enabled {
            "\"--offline\","
        } else {
            ""
        };
        let go_offline = if unrestricted {
            format!("run_maven with arguments [\"dependency:go-offline\"]{repository}")
        } else if execution.execution_repository.is_some() {
            "outside this server, with the directory of MAVEN_EXECUTION_REPO_PATH as maven.repo.local".to_owned()
        } else {
            "outside this server".to_owned()
        };
        match self {
            Self::OfflineArtifactMissing => format!(
                "For a trusted project, set MAVEN_EXECUTION_NETWORK=true in the MCP server environment and restart the server, or fill the local repository once online with dependency:go-offline ({go_offline})."
            ),
            Self::UnresolvedReactorSibling => format!(
                "Build and install the sibling modules by calling run_maven with arguments [\"install\",\"-DskipTests\"]{repository}, then retry."
            ),
            Self::Timeout => "Raise MAVEN_TIMEOUT_SECONDS in the MCP server environment and restart the server.".to_owned(),
            Self::RunnerError => "Make sure that the project's Maven Wrapper or MAVEN_EXECUTABLE and its Java selection work, then retry.".to_owned(),
            Self::MavenError => format!(
                "Fix the reported Maven error, using run_maven with arguments [{offline}\"dependency:build-classpath\"]{repository} to see the full output."
            ),
            Self::OutputTruncated => "Raise MAX_MAVEN_OUTPUT_BYTES in the MCP server environment and restart the server.".to_owned(),
            Self::MalformedOutput => format!(
                "Call run_maven with arguments [{offline}\"dependency:build-classpath\"]{repository} and check that an absolute classpath follows every \"Dependencies classpath:\" line and that no POM configures an outputFile for that goal and no -q option hides Maven's goal lines."
            ),
            Self::MixedRepositories => "Set MAVEN_EXECUTION_REPO_PATH to the one local repository that Maven resolves from and restart the server.".to_owned(),
            Self::NoIndexableEntries => "Make sure that the project declares dependencies, and set MAVEN_EXECUTION_REPO_PATH when its local repository is not recognized.".to_owned(),
            Self::UnindexableEntries(UnindexedReason::Missing) => format!(
                "Create the missing files by calling run_maven with arguments [\"install\",\"-DskipTests\"]{repository}, then retry."
            ),
            Self::UnindexableEntries(UnindexedReason::NotMavenRepositoryLayout) => "Replace the listed entries with dependencies that are stored in the Maven repository layout.".to_owned(),
            Self::UnindexableEntries(UnindexedReason::OutsideRepositoryAndReactor) => "Replace the listed entries, such as system-scope JARs, with dependencies from the local repository.".to_owned(),
            Self::UnindexableEntries(UnindexedReason::UnresolvedReactorCoordinate) => "Declare a resolvable groupId, artifactId and version in the POM of the module that owns the listed output.".to_owned(),
        }
    }

    /// The MCP error: `message`, then the category and the next step.
    pub(super) fn into_error(self, message: &str, execution: &MavenExecutionConfig) -> ErrorData {
        ErrorData::internal_error(
            format!(
                "{message}\nCategory: {}. Next step: {}",
                self.category(),
                self.next_step(execution)
            ),
            None,
        )
    }
}

/// Classifies a failed classpath run. `reactor` maps the `groupId:artifactId` of every
/// reactor project to its version, or to `None` when that version is not a literal.
pub(super) fn classify_maven_failure(
    build: &MavenBuildResult,
    reactor: &BTreeMap<String, Option<String>>,
    network_enabled: bool,
) -> ClasspathFailure {
    match build.outcome {
        MavenBuildOutcome::Timeout => return ClasspathFailure::Timeout,
        MavenBuildOutcome::RunnerError => return ClasspathFailure::RunnerError,
        _ => {}
    }
    let output = format!("{}\n{}", build.run.stdout, build.run.stderr);
    let output = strip_ansi(&output);
    // A plugin prefix cannot be resolved offline without downloaded plugin metadata.
    let offline = build.policy_notice.is_some()
        || (!network_enabled && output.contains("No plugin found for prefix"));
    let unresolved = unresolved_artifacts(&output);
    // Building the reactor cannot provide a version other than its own.
    let siblings = unresolved
        .iter()
        .filter(|(coordinate, version)| {
            reactor
                .get(coordinate)
                .is_some_and(|built| built.as_ref().is_none_or(|built| built == version))
        })
        .count();
    // Building siblings cannot help while an external artifact is missing offline.
    if siblings > 0 && (siblings == unresolved.len() || !offline) {
        ClasspathFailure::UnresolvedReactorSibling
    } else if offline {
        ClasspathFailure::OfflineArtifactMissing
    } else {
        ClasspathFailure::MavenError
    }
}

/// `groupId:artifactId` and version of every artifact that Maven's error lines report as
/// unresolved. Other coordinates, such as the project being built or the failing plugin goal,
/// are not included.
fn unresolved_artifacts(output: &str) -> BTreeSet<(String, String)> {
    let mut artifacts = BTreeSet::new();
    for line in output.lines().filter(|line| line.contains("[ERROR]")) {
        let tokens = line.split_whitespace().collect::<Vec<_>>();
        let mut listed = false;
        for (index, token) in tokens.iter().enumerate() {
            let previous = index.checked_sub(1).map(|previous| tokens[previous]);
            // "The following artifacts could not be resolved: a, b: ..."
            listed |= previous == Some("resolved:");
            let Some(artifact) = artifact_of(token) else {
                listed &= token.starts_with('(');
                continue;
            };
            let announced = matches!(previous, Some("artifact" | "find"));
            let marked = tokens
                .get(index + 1)
                .is_some_and(|next| next.starts_with("(absent") || next.starts_with("(present"));
            if listed || announced || marked {
                artifacts.insert(artifact);
            }
        }
    }
    artifacts
}

/// `groupId:artifactId` and version of a `groupId:artifactId:type[:classifier]:version` token.
fn artifact_of(token: &str) -> Option<(String, String)> {
    let parts = token
        .trim_end_matches([',', ':', '.'])
        .split(':')
        .collect::<Vec<_>>();
    ((4..=5).contains(&parts.len()) && parts.iter().all(|part| !part.is_empty())).then(|| {
        (
            format!("{}:{}", parts[0], parts[1]),
            parts[parts.len() - 1].to_owned(),
        )
    })
}

#[cfg(test)]
#[path = "../../tests/unit/server_classpath_failure.rs"]
mod tests;
