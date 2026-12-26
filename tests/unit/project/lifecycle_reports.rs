//! Surefire and Failsafe reports of lifecycle runs.

use super::*;

/// A fake Maven that records its arguments and writes the reports a run of the requested
/// phase would write: a failing unit test for `test` and `verify`, and a failing
/// integration test with its summary for `verify`.
const REPORTING_MAVEN: &str = r#"#!/bin/sh
printf '%s\n' "$@" > arguments
unit=true
for arg in "$@"; do
  case "$arg" in
    -Dtest=org.example.FooTest|-Dtest=org.example.FooTest#*) ;;
    -Dtest=*) unit=false ;;
  esac
done
case " $* " in
  *" test "*|*" verify "*)
    if [ "$unit" = true ]; then
      mkdir -p core/target/surefire-reports
      printf '%s' '<testsuite tests="2" failures="1" errors="0" skipped="0"><testcase classname="org.example.FooTest" name="passes"/><testcase classname="org.example.FooTest" name="fails"><failure message="unit"/></testcase></testsuite>' > core/target/surefire-reports/TEST-org.example.FooTest.xml
    fi
    ;;
esac
case " $* " in
  *" verify "*)
    mkdir -p core/target/failsafe-reports
    printf '%s' '<testsuite tests="3" failures="0" errors="1" skipped="1"><testcase classname="org.example.FooIT" name="starts"><error message="integration"/></testcase></testsuite>' > core/target/failsafe-reports/TEST-org.example.FooIT.xml
    printf '%s' '<?xml version="1.0" encoding="UTF-8"?><failsafe-summary xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" result="255" timeout="false"><completed>3</completed><errors>1</errors><failures>0</failures><skipped>1</skipped><failureMessage xsi:nil="true"/></failsafe-summary>' > core/target/failsafe-reports/failsafe-summary.xml
    ;;
esac
"#;

#[tokio::test]
async fn integration_tests_run_through_failsafe_in_the_verify_phase() {
    let (root, config) = wrapper_project(REPORTING_MAVEN);
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .run_focused_test(&FocusedTestInvocation {
            test_class: "org.example.FooIT".to_owned(),
            test_method: Some("starts".to_owned()),
            module: None,
            also_make: false,
            kind: TestKind::Integration,
        })
        .await;

    let arguments = recorded_arguments(root.path());
    for expected in [
        "verify",
        "-Dit.test=org.example.FooIT#starts",
        "-Dsurefire.skip=true",
        "-Dtest=MavenMcpNoUnitTest",
        "-Dsurefire.failIfNoSpecifiedTests=false",
        "-Dfailsafe.failIfNoSpecifiedTests=false",
        "-Dit.failIfNoSpecifiedTests=false",
    ] {
        assert!(
            arguments.iter().any(|argument| argument == expected),
            "{expected}: {arguments:?}"
        );
    }
    assert!(!arguments.iter().any(|argument| argument == "test"));
    assert_eq!(result.report_status, TestReportStatus::Available);
    assert_eq!(result.report_sources, [ReportSource::Failsafe]);
    // The summary repeats the counts of the TEST file, which are counted once.
    assert_eq!(
        result.summary,
        Some(TestSummary {
            passed: 1,
            failed: 0,
            errors: 1,
            skipped: 1,
        })
    );
    assert_eq!(result.failures.len(), 1);
    assert_eq!(result.failures[0].source, ReportSource::Failsafe);
    assert_eq!(result.failures[0].message, "integration");
    assert_eq!(result.report_error, None);
    // The fake Maven exits with 0, as with testFailureIgnore; the reports still decide.
    assert_eq!(result.build.outcome, MavenBuildOutcome::TestFailure);
    assert_eq!(runner.last_test_failures().await.failures, result.failures);
}

#[tokio::test]
async fn lifecycle_phases_that_run_tests_return_the_reports_of_both_plugins() {
    let (root, config) = wrapper_project(REPORTING_MAVEN);
    let runner = MavenRunner::discover(&config).unwrap();

    let verify = runner
        .run_lifecycle(&lifecycle(LifecyclePhase::Verify))
        .await;
    assert_eq!(recorded_arguments(root.path()).last().unwrap(), "verify");
    assert_eq!(verify.outcome, MavenBuildOutcome::TestFailure);
    assert_eq!(verify.report_status, Some(TestReportStatus::Available));
    assert_eq!(
        verify.report_sources,
        [ReportSource::Surefire, ReportSource::Failsafe]
    );
    assert_eq!(
        verify.summary,
        Some(TestSummary {
            passed: 2,
            failed: 1,
            errors: 1,
            skipped: 1,
        })
    );
    let attributed = verify
        .failures
        .iter()
        .map(|failure| (failure.class_name.as_str(), failure.source))
        .collect::<Vec<_>>();
    assert_eq!(
        attributed,
        [
            ("org.example.FooIT", ReportSource::Failsafe),
            ("org.example.FooTest", ReportSource::Surefire),
        ]
    );
    // A lifecycle run is not a focused test run.
    assert!(!runner.last_test_failures().await.available);

    // The reports of the verify run are not updated again, so only Surefire's count.
    std::thread::sleep(Duration::from_millis(20));
    let test = runner.run_lifecycle(&lifecycle(LifecyclePhase::Test)).await;
    assert_eq!(recorded_arguments(root.path()).last().unwrap(), "test");
    assert_eq!(test.report_sources, [ReportSource::Surefire]);
    assert_eq!(test.failures.len(), 1);

    for phase in [LifecyclePhase::Compile, LifecyclePhase::TestCompile] {
        let compiled = runner.run_lifecycle(&lifecycle(phase)).await;
        assert_eq!(compiled.outcome, MavenBuildOutcome::Success);
        assert_eq!(compiled.report_status, None);
        assert!(compiled.report_sources.is_empty());
        assert!(compiled.summary.is_none());
        assert!(compiled.failures.is_empty());
    }

    let refused = runner
        .run_lifecycle(&MavenInvocation {
            phase: LifecyclePhase::Test,
            module: Some("unknown".to_owned()),
            also_make: false,
        })
        .await;
    assert_eq!(refused.outcome, MavenBuildOutcome::RunnerError);
    assert_eq!(refused.report_status, Some(TestReportStatus::Missing));
}

#[tokio::test]
async fn a_failing_report_does_not_hide_a_timeout_or_a_compilation_error() {
    const REPORT: &str = "mkdir -p target/surefire-reports\nprintf '%s' '<testsuite tests=\"1\" failures=\"1\"><testcase classname=\"FooTest\" name=\"runs\"><failure message=\"unit\"/></testcase></testsuite>' > target/surefire-reports/TEST-FooTest.xml\n";
    for (ending, expected) in [
        ("exec sleep 30", MavenBuildOutcome::Timeout),
        (
            "echo '[ERROR] COMPILATION ERROR'\nexit 1",
            MavenBuildOutcome::CompilationError,
        ),
        ("exit 1", MavenBuildOutcome::TestFailure),
    ] {
        let (_root, mut config) = wrapper_project(&format!("#!/bin/sh\n{REPORT}{ending}\n"));
        config.timeout = Duration::from_secs(1);
        let runner = MavenRunner::discover(&config).unwrap();

        let result = runner
            .run_lifecycle(&lifecycle(LifecyclePhase::Verify))
            .await;

        assert_eq!(result.outcome, expected, "{ending}");
        assert_eq!(result.report_status, Some(TestReportStatus::Available));
        assert_eq!(result.failures.len(), 1, "{ending}");
    }
}

fn failsafe_summary(root: &Path, content: &str) -> PathBuf {
    let directory = root.join("target/failsafe-reports");
    fs::create_dir_all(&directory).unwrap();
    let summary = directory.join("failsafe-summary.xml");
    fs::write(&summary, content).unwrap();
    summary
}

#[test]
fn failsafe_summary_reports_a_crashed_test_jvm_without_test_files() {
    let root = TempDir::new().unwrap();
    let summary = failsafe_summary(
        root.path(),
        "<failsafe-summary result=\"254\" timeout=\"false\"><completed>2</completed><errors>1</errors><failures>0</failures><skipped>0</skipped><failureMessage>fork crashed in /home/secret</failureMessage></failsafe-summary>",
    );
    let discovered = report_files::test_reports(&[root.path().to_owned()]).unwrap();
    assert_eq!(discovered.keys().collect::<Vec<_>>(), [&summary]);
    let outcome = parse_test_reports(&[summary], &mut no_sources(), |text| {
        text.replace("/home/secret", "<HOME>")
    })
    .into_outcome();
    assert_eq!(outcome.status, TestReportStatus::Available);
    assert_eq!(outcome.sources, [ReportSource::Failsafe]);
    assert_eq!(
        outcome.summary,
        Some(TestSummary {
            passed: 1,
            failed: 0,
            errors: 1,
            skipped: 0,
        })
    );
    assert_eq!(outcome.error.as_deref(), Some("fork crashed in <HOME>"));
}

#[test]
fn failsafe_summary_without_tests_is_no_report_and_a_broken_one_is_an_error() {
    let root = TempDir::new().unwrap();
    let empty = failsafe_summary(
        root.path(),
        "<failsafe-summary xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><completed>0</completed><errors>0</errors><failures>0</failures><skipped>0</skipped><failureMessage xsi:nil=\"true\" /></failsafe-summary>",
    );
    let outcome = parse_test_reports(
        std::slice::from_ref(&empty),
        &mut no_sources(),
        str::to_owned,
    )
    .into_outcome();
    assert_eq!(outcome.status, TestReportStatus::Missing);
    assert!(outcome.sources.is_empty());
    assert!(outcome.summary.is_none());

    let out_of_range = format!(
        "<failsafe-summary><completed>{}</completed><errors>1</errors></failsafe-summary>",
        usize::MAX
    );
    for broken in [
        "<failsafe-summary><broken></failsafe-summary>",
        "<testsuite><completed>1</completed></testsuite>",
        out_of_range.as_str(),
    ] {
        fs::write(&empty, broken).unwrap();
        let parsed = parse_test_reports(
            std::slice::from_ref(&empty),
            &mut no_sources(),
            str::to_owned,
        );
        assert_eq!(parsed.file_errors.len(), 1, "{broken}");
    }

    fs::write(
        &empty,
        "<failsafe-summary><completed>many</completed></failsafe-summary>",
    )
    .unwrap();
    let errors = parse_test_reports(&[empty], &mut no_sources(), str::to_owned).file_errors;
    assert_eq!(errors, ["invalid Failsafe XML report failsafe-summary.xml"]);
}
