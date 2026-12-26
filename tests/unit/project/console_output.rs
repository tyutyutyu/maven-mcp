//! Reading Maven's console output.

use super::*;

#[test]
fn classifies_compiler_test_and_reactor_results() {
    let compilation = MavenBuildResult::from_run(MavenRunResult {
            status: MavenRunStatus::BuildFailure,
            exit_code: Some(1),
            duration_ms: 10,
            timed_out: false,
            output_cut_short: false,
            stdout: "[INFO] Reactor Summary:\n[INFO] core .... SUCCESS [ 1.0 s ]\n[INFO] web ..... FAILURE [ 0.2 s ]\n[INFO] BUILD FAILURE".to_owned(),
            stderr: "[ERROR] COMPILATION ERROR\n[ERROR] <PROJECT_ROOT>/src/Foo.java:[2,3] missing symbol".to_owned(),
            stdout_truncated: false,
            stderr_truncated: false,
            redaction_count: 1,
            stream_tails: StreamTails::default(),
        });
    assert_eq!(compilation.outcome, MavenBuildOutcome::CompilationError);
    assert_eq!(compilation.compiler_diagnostics.len(), 2);
    assert_eq!(
        compilation.reactor_summary,
        vec![
            ReactorModuleResult {
                module: "core".to_owned(),
                status: ReactorModuleStatus::Success,
            },
            ReactorModuleResult {
                module: "web".to_owned(),
                status: ReactorModuleStatus::Failure,
            },
        ]
    );

    let tests = MavenBuildResult::from_run(MavenRunResult {
        status: MavenRunStatus::BuildFailure,
        exit_code: Some(1),
        duration_ms: 1,
        timed_out: false,
        output_cut_short: false,
        stdout: "Tests run: 2, Failures: 1, Errors: 0, Skipped: 0".to_owned(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        redaction_count: 0,
        stream_tails: StreamTails::default(),
    });
    assert_eq!(tests.outcome, MavenBuildOutcome::TestFailure);
}

// Captured with Apache Maven 3.9.9 from a copy of tests/fixtures/real_maven, with temporary
// paths replaced by /work and stack frame lines removed: a `compile` of a source that calls a
// missing method (the colored one with -Dstyle.color=always), a `test` run with ten failing
// tests, and a colored `-pl core dependency:tree dependency:build-classpath`.
const COMPILER_ERROR: &str = include_str!("../../fixtures/maven_output/compiler_error.txt");

const COLORED_COMPILER_ERROR: &str =
    include_str!("../../fixtures/maven_output/colored_compiler_error.txt");

const COLORED_TREE_AND_CLASSPATH: &str =
    include_str!("../../fixtures/maven_output/colored_dependency_tree_classpath.txt");

const TEN_TEST_FAILURES: &str = include_str!("../../fixtures/maven_output/ten_test_failures.txt");

const BROKEN_SOURCE_ERROR: &str = "[ERROR] /work/project/core/src/main/java/org/example/compiled/core/Broken.java:[6,32] cannot find symbol\n  symbol:   method subtract(int,int)\n  location: class org.example.compiled.core.Calculator";

fn classified(stdout: &str) -> MavenBuildResult {
    MavenBuildResult::from_run(run_with_output(MavenRunStatus::BuildFailure, stdout, ""))
}

fn diagnostic_messages(build: &MavenBuildResult) -> Vec<&str> {
    build
        .compiler_diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect()
}

#[test]
fn compiler_diagnostics_keep_the_lines_that_continue_them() {
    let build = classified(COMPILER_ERROR);
    assert_eq!(build.outcome, MavenBuildOutcome::CompilationError);
    let messages = diagnostic_messages(&build);
    // Once from the compiler plugin, without a level on the continuation lines, and once from
    // the failure summary, which repeats the level on every line.
    assert_eq!(
        messages
            .iter()
            .filter(|message| **message == BROKEN_SOURCE_ERROR)
            .count(),
        2,
        "{messages:#?}"
    );
    assert_eq!(messages.len(), 4, "{messages:#?}");
    assert!(messages.iter().all(|message| !message.contains("Help 1")));
}

#[test]
fn colored_output_is_classified_like_plain_output() {
    let plain = classified(COMPILER_ERROR);
    let colored = classified(COLORED_COMPILER_ERROR);
    assert!(COLORED_COMPILER_ERROR.contains('\x1b'));
    assert_eq!(colored.outcome, MavenBuildOutcome::CompilationError);
    assert_eq!(diagnostic_messages(&colored), diagnostic_messages(&plain));
    assert_eq!(colored.reactor_summary, plain.reactor_summary);
    assert_eq!(colored.reactor_summary.len(), 3);
}

#[tokio::test]
async fn colored_dependency_tree_and_classpath_output_still_parse() {
    let (_root, mut config) = wrapper_project(&format!(
        "#!/bin/sh\ncat <<'MAVEN'\n{COLORED_TREE_AND_CLASSPATH}MAVEN\n"
    ));
    config.max_output_bytes = 1 << 20;
    let runner = MavenRunner::discover(&config).unwrap();

    let tree = runner.dependency_tree(None, None, None).await;
    assert_eq!(tree.dependencies.len(), 9);
    assert_eq!(
        tree.dependencies[0].coordinate,
        "org.jspecify:jspecify:1.0.0"
    );
    assert_eq!(
        tree.dependencies[8].coordinate,
        "org.junit.platform:junit-platform-engine:1.14.5"
    );
    assert_eq!(tree.dependencies[8].scope.as_deref(), Some("test"));

    // The wrapper ignores the output file property, so the classpath is read from stdout.
    let classpath = runner
        .build_classpath_paths(None, ClasspathKind::Test)
        .await;
    assert!(!classpath.paths_incomplete);
    assert_eq!(classpath.paths.len(), 9);
    assert_eq!(
        classpath.paths[0],
        Path::new(
            "/work/repository/org/apiguardian/apiguardian-api/1.1.2/apiguardian-api-1.1.2.jar"
        )
    );
}

#[test]
fn test_failures_are_counted_from_the_summary_lines() {
    assert_eq!(
        classified(TEN_TEST_FAILURES).outcome,
        MavenBuildOutcome::TestFailure
    );
    // Without the closing Maven message, only the counters tell.
    let counters = TEN_TEST_FAILURES.replace("There are test failures", "");
    assert!(counters.contains("Failures: 10") && !counters.contains("Failures: 1,"));
    assert_eq!(
        classified(&counters).outcome,
        MavenBuildOutcome::TestFailure
    );

    for (output, expected) in [
        (
            "Tests run: 3, Failures: 0, Errors: 2, Skipped: 0",
            MavenBuildOutcome::TestFailure,
        ),
        (
            "Tests run: 15, Failures: 0, Errors: 0, Skipped: 10",
            MavenBuildOutcome::BuildFailure,
        ),
        // Not a summary line, so no count of failed tests.
        (
            "[INFO] retry failures: 10, errors: 1",
            MavenBuildOutcome::BuildFailure,
        ),
        (
            "[INFO] Previous Tests run: 10, Failures: 2, Errors: 0",
            MavenBuildOutcome::BuildFailure,
        ),
        (
            "[INFO] Tests run: many, Failures: 2, Errors: 0",
            MavenBuildOutcome::BuildFailure,
        ),
    ] {
        assert_eq!(classified(output).outcome, expected, "{output}");
    }
}

#[test]
fn every_offline_resolution_wording_gets_the_policy_notice() {
    for output in [
        "[ERROR] Cannot access central (https://repo.maven.apache.org/maven2) in offline mode and the artifact org.example:demo:jar:1.0 has not been downloaded from it before.",
        "[ERROR] The repository system is offline but the artifact org.example:demo:jar:1.0 is not available in the local repository.",
    ] {
        assert!(classified(output).policy_notice.is_some(), "{output}");
    }
}

#[tokio::test]
async fn structured_runs_disable_maven_colors() {
    let (root, config) = wrapper_project("#!/bin/sh\nprintf '%s\\n' \"$@\" >> arguments\n");
    let runner = MavenRunner::discover(&config).unwrap();
    runner
        .run_lifecycle(&lifecycle(LifecyclePhase::Compile))
        .await;
    runner.effective_pom(None).await;
    runner.dependency_tree(None, None, None).await;
    runner.explain_dependency_resolution(None, None, None).await;
    runner.build_classpath(None, ClasspathKind::Build).await;
    run_foo_test(&config).await;
    let arguments = recorded_arguments(root.path());
    let count = |expected: &str| arguments.iter().filter(|value| *value == expected).count();
    assert_eq!(count("--batch-mode"), 6, "{arguments:?}");
    assert_eq!(count("-Dstyle.color=never"), 6, "{arguments:?}");

    // `run_maven` passes the caller's arguments only, behind the host's settings.
    fs::remove_file(root.path().join("arguments")).unwrap();
    runner
        .run_arguments(&["validate".to_owned()])
        .await
        .unwrap();
    assert!(!recorded_arguments(root.path()).contains(&"-Dstyle.color=never".to_owned()));
}
