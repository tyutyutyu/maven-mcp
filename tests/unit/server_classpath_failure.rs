use std::time::Duration;

use super::*;
use crate::config::{ChildEnvironment, JavaEnvironment};
use crate::project::{MavenRunResult, MavenRunStatus, StreamTails};

fn build(status: MavenRunStatus, stdout: &str) -> MavenBuildResult {
    MavenBuildResult::from_run(MavenRunResult {
        status,
        exit_code: Some(1),
        duration_ms: 1,
        timed_out: false,
        output_cut_short: false,
        stdout_truncated: false,
        stderr_truncated: false,
        redaction_count: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
        stream_tails: StreamTails::default(),
    })
}

fn execution(network_enabled: bool, repository: bool) -> MavenExecutionConfig {
    MavenExecutionConfig {
        trusted_project_directories: Vec::new(),
        maven_executable: None,
        execution_repository: repository.then(|| "/private/repository".into()),
        timeout: Duration::from_secs(1),
        max_output_bytes: 1,
        max_results: 1,
        network_enabled,
        allow_arbitrary_execution: false,
        java_environment: JavaEnvironment::Inherit,
        child_environment: ChildEnvironment::default(),
    }
}

fn reactor() -> BTreeMap<String, Option<String>> {
    ["org.example:app", "org.example:core"]
        .map(|coordinate| (coordinate.to_owned(), Some("1.0-SNAPSHOT".to_owned())))
        .into()
}

fn classify(stdout: &str) -> ClasspathFailure {
    classify_maven_failure(
        &build(MavenRunStatus::BuildFailure, stdout),
        &reactor(),
        false,
    )
}

#[test]
fn unresolved_artifacts_are_read_from_every_maven_wording() {
    let output = "\
[ERROR] Failed to execute goal org.apache.maven.plugins:maven-dependency-plugin:3.8.1:build-classpath on project app: Could not resolve dependencies for project org.example:app:jar:1.0: The following artifacts could not be resolved: a:one:jar:1.0, b:two:jar:tests:1.0: Could not find artifact c:three:jar:1.0 in central
[ERROR] dependency: d:four:jar:1.0 (absent), e:five:jar:1.0 (present, but unavailable)
[ERROR] Failure to find f:six:pom:1.0 in https://repo.example was cached
[WARNING] Could not find artifact g:seven:jar:1.0
";

    assert_eq!(
        unresolved_artifacts(output),
        ["a:one", "b:two", "c:three", "d:four", "e:five", "f:six"]
            .map(|coordinate| (coordinate.to_owned(), "1.0".to_owned()))
            .into()
    );
}

#[test]
fn siblings_are_named_only_when_building_them_can_help() {
    let sibling = "[ERROR] Could not find artifact org.example:core:jar:1.0-SNAPSHOT";
    assert_eq!(
        classify(sibling),
        ClasspathFailure::UnresolvedReactorSibling
    );
    let offline_sibling = "[ERROR] Cannot access central in offline mode and the artifact org.example:core:jar:1.0-SNAPSHOT has not been downloaded from it before.";
    assert_eq!(
        classify(offline_sibling),
        ClasspathFailure::UnresolvedReactorSibling
    );
    let offline_mixed = format!(
        "{offline_sibling}\n[ERROR] Could not find artifact org.other:library:jar:1.0 (absent)"
    );
    assert_eq!(
        classify(&offline_mixed),
        ClasspathFailure::OfflineArtifactMissing
    );
    // Another group's artifact with a module's name is not a sibling.
    assert_eq!(
        classify("[ERROR] Could not find artifact org.other:core:jar:1.0"),
        ClasspathFailure::MavenError
    );
}

#[test]
fn a_version_the_reactor_does_not_build_is_not_a_sibling() {
    let other_version = "[ERROR] Could not find artifact org.example:core:jar:2.0";
    assert_eq!(classify(other_version), ClasspathFailure::MavenError);
    let offline = "[ERROR] Cannot access central in offline mode and the artifact org.example:core:jar:tests:2.0 has not been downloaded from it before.";
    assert_eq!(classify(offline), ClasspathFailure::OfflineArtifactMissing);
}

#[test]
fn a_reactor_version_that_is_not_a_literal_matches_any_version() {
    let reactor = [("org.example:core".to_owned(), None)].into();
    let output = build(
        MavenRunStatus::BuildFailure,
        "[ERROR] Could not find artifact org.example:core:jar:2.0",
    );

    assert_eq!(
        classify_maven_failure(&output, &reactor, false),
        ClasspathFailure::UnresolvedReactorSibling
    );
}

#[test]
fn a_missing_plugin_prefix_means_offline_only_when_maven_runs_offline() {
    let output = build(
        MavenRunStatus::BuildFailure,
        "[ERROR] No plugin found for prefix 'dependency' in the current project",
    );

    assert_eq!(
        classify_maven_failure(&output, &reactor(), false),
        ClasspathFailure::OfflineArtifactMissing
    );
    assert_eq!(
        classify_maven_failure(&output, &reactor(), true),
        ClasspathFailure::MavenError
    );
}

#[test]
fn a_run_that_never_finished_is_classified_by_its_outcome() {
    for (status, expected) in [
        (MavenRunStatus::Timeout, ClasspathFailure::Timeout),
        (MavenRunStatus::RunnerError, ClasspathFailure::RunnerError),
    ] {
        assert_eq!(
            classify_maven_failure(&build(status, ""), &reactor(), false),
            expected
        );
    }
}

#[test]
fn every_category_is_an_internal_error_with_one_next_step_without_local_paths() {
    let failures = [
        ClasspathFailure::OfflineArtifactMissing,
        ClasspathFailure::UnresolvedReactorSibling,
        ClasspathFailure::Timeout,
        ClasspathFailure::RunnerError,
        ClasspathFailure::MavenError,
        ClasspathFailure::OutputTruncated,
        ClasspathFailure::MalformedOutput,
        ClasspathFailure::MixedRepositories,
        ClasspathFailure::NoIndexableEntries,
        ClasspathFailure::UnindexableEntries(UnindexedReason::Missing),
        ClasspathFailure::UnindexableEntries(UnindexedReason::NotMavenRepositoryLayout),
        ClasspathFailure::UnindexableEntries(UnindexedReason::OutsideRepositoryAndReactor),
        ClasspathFailure::UnindexableEntries(UnindexedReason::UnresolvedReactorCoordinate),
    ];
    for failure in failures {
        let error = failure.into_error("failed", &execution(false, true));

        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        let expected = format!("failed\nCategory: {}. Next step: ", failure.category());
        assert!(error.message.starts_with(&expected), "{}", error.message);
        assert!(!error.message.contains("/private"), "{}", error.message);
    }
}

#[test]
fn restricted_run_maven_suggestions_leave_the_host_settings_to_the_server() {
    let restricted = execution(false, true);
    for failure in [
        ClasspathFailure::MavenError,
        ClasspathFailure::MalformedOutput,
        ClasspathFailure::UnresolvedReactorSibling,
        ClasspathFailure::OfflineArtifactMissing,
    ] {
        let step = failure.next_step(&restricted);
        assert!(!step.contains("--offline"), "{step}");
        assert!(!step.contains("-Dmaven.repo.local="), "{step}");
    }
    let go_offline = ClasspathFailure::OfflineArtifactMissing.next_step(&restricted);
    assert!(go_offline.contains("outside this server"), "{go_offline}");
    assert!(
        go_offline.contains("MAVEN_EXECUTION_REPO_PATH"),
        "{go_offline}"
    );
}

#[test]
fn unrestricted_run_maven_suggestions_follow_the_network_policy_and_repository() {
    let unrestricted = |network_enabled, repository| MavenExecutionConfig {
        allow_arbitrary_execution: true,
        ..execution(network_enabled, repository)
    };
    let offline = ClasspathFailure::MavenError.next_step(&unrestricted(false, true));
    assert!(
        offline.contains("[\"--offline\",\"dependency:build-classpath\"]"),
        "{offline}"
    );
    assert!(offline.contains("-Dmaven.repo.local="), "{offline}");
    let online = ClasspathFailure::MavenError.next_step(&unrestricted(true, false));
    assert!(
        online.contains("[\"dependency:build-classpath\"]"),
        "{online}"
    );
    assert!(!online.contains("-Dmaven.repo.local="), "{online}");
    let go_offline =
        ClasspathFailure::OfflineArtifactMissing.next_step(&unrestricted(false, false));
    assert!(
        go_offline.contains("run_maven with arguments [\"dependency:go-offline\"]"),
        "{go_offline}"
    );
}
