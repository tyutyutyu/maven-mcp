//! Focused test runs and their selectors.

use super::*;

#[tokio::test]
async fn discovers_and_runs_focused_tests_with_structured_surefire_results() {
    // Synthetic minimal Surefire XML with only the elements the parser reads.
    let report = r#"<testsuite tests="3" failures="1" errors="1" skipped="0">
            <testcase classname="org.example.FooTest" name="passes"/>
            <testcase classname="org.example.FooTest" name="fails"><failure message="expected true"/></testcase>
            <testcase classname="org.example.FooTest" name="errors"><error>boom</error></testcase>
        </testsuite>"#;
    let script = format!(
        "#!/bin/sh\nmkdir -p core/target/surefire-reports\nprintf '%s' '{}' > core/target/surefire-reports/TEST-org.example.FooTest.xml\nprintf 'Tests run: 3, Failures: 1, Errors: 1, Skipped: 0\\n'\nexit 1\n",
        report.replace('\'', "'\\''")
    );
    let (root, config) = wrapper_project(&script);
    let java = root
        .path()
        .join("core/src/test/java/org/example/FooTest.java");
    fs::create_dir_all(java.parent().unwrap()).unwrap();
    fs::write(&java, "package org.example; class FooTest {}").unwrap();
    let kotlin = root
        .path()
        .join("apps/web/src/test/kotlin/org/example/WebTest.kt");
    fs::create_dir_all(kotlin.parent().unwrap()).unwrap();
    fs::write(&kotlin, "package org.example; class WebTest").unwrap();
    let runner = MavenRunner::discover(&config).unwrap();

    assert_eq!(
        runner.test_classes(None, None, None).unwrap().results,
        vec!["org.example.FooTest", "org.example.WebTest"]
    );
    assert_eq!(runner.retained_test_result_bytes(), 0);
    let result = runner
        .run_focused_test(&FocusedTestInvocation {
            test_class: "org.example.FooTest".to_owned(),
            test_method: Some("fails".to_owned()),
            module: Some("core".to_owned()),
            also_make: true,
            kind: TestKind::Unit,
        })
        .await;
    assert_eq!(result.report_status, TestReportStatus::Available);
    assert_eq!(result.tests_executed, Some(3));
    assert!(result.report_errors.is_empty());
    assert_eq!(
        result.summary,
        Some(TestSummary {
            passed: 1,
            failed: 1,
            errors: 1,
            skipped: 0,
        })
    );
    assert_eq!(result.failures.len(), 2);
    assert_eq!(result.failures[0].test_name, "errors");
    assert_eq!(result.failures[1].message, "expected true");
    assert_eq!(result.build.outcome, MavenBuildOutcome::TestFailure);

    let last = runner.last_test_failures().await;
    assert!(last.available);
    assert_eq!(last.failures, result.failures);
    // The retained result is charged to the runner's share of the project cache budget.
    let retained = runner.retained_test_result_bytes();
    let payload = result.build.run.stdout.len()
        + result.build.run.stderr.len()
        + result
            .failures
            .iter()
            .map(|failure| failure.message.len())
            .sum::<usize>();
    assert!(retained >= payload as u64, "{retained} < {payload}");
}

#[tokio::test]
async fn focused_test_snapshots_only_after_acquiring_the_global_permit() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    let (root, config) = wrapper_project(
        r#"#!/bin/sh
mkdir -p target/surefire-reports
printf '%s' '<testsuite tests="1" failures="0" errors="0" skipped="0"><testcase classname="SecondTest" name="passes"/></testsuite>' > target/surefire-reports/TEST-SecondTest.xml
"#,
    );
    let runner = MavenRunner::discover(&config).unwrap();
    let permit = runner.permit.acquire().await.unwrap();
    let invocation = FocusedTestInvocation {
        test_class: "SecondTest".to_owned(),
        test_method: None,
        module: None,
        also_make: false,
        kind: TestKind::Unit,
    };
    let call = runner.run_focused_test(&invocation);
    tokio::pin!(call);
    assert!(matches!(
        call.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));

    // Simulate the in-flight request producing its own report while the next
    // request waits. The old implementation captured its snapshot too early.
    let reports = root.path().join("target/surefire-reports");
    fs::create_dir_all(&reports).unwrap();
    fs::write(reports.join("TEST-FirstTest.xml"), r#"<testsuite tests="1" failures="0" errors="0" skipped="0"><testcase classname="FirstTest" name="passes"/></testsuite>"#).unwrap();
    drop(permit);
    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap();
    assert_eq!(result.report_status, TestReportStatus::Available);
    assert_eq!(result.summary.as_ref().unwrap().passed, 1);
    assert_eq!(runner.last_test_failures().await.summary, result.summary);
}

#[tokio::test]
async fn focused_test_holds_the_permit_until_the_last_result_is_saved() {
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let last = runner.last_test_result.read().await;
    let worker = runner.clone();
    let task = tokio::spawn(async move {
        worker
            .run_focused_test(&FocusedTestInvocation {
                test_class: "FirstTest".to_owned(),
                test_method: None,
                module: None,
                also_make: false,
                kind: TestKind::Unit,
            })
            .await
    });
    // A queued writer makes new readers wait. This handshake proves that the
    // child has finished and the request is blocked saving its result.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if runner.last_test_result.try_read().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runner.permit.available_permits(), 0);
    drop(last);
    let result = task.await.unwrap();
    assert!(runner.last_test_failures().await.available);
    assert_eq!(result.report_status, TestReportStatus::Missing);
    assert_eq!(runner.permit.available_permits(), 1);
}

#[tokio::test]
async fn rejects_shell_syntax_in_focused_test_selectors() {
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .run_focused_test(&FocusedTestInvocation {
            test_class: "FooTest;touch /tmp/escape".to_owned(),
            test_method: None,
            module: None,
            also_make: false,
            kind: TestKind::Unit,
        })
        .await;
    assert_eq!(result.build.outcome, MavenBuildOutcome::RunnerError);
    assert_eq!(result.report_status, TestReportStatus::Missing);
}

#[tokio::test]
async fn focused_test_reports_missing_xml_and_compilation_errors_without_fabricating_counts() {
    let (_root, config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\n' '[ERROR] COMPILATION ERROR' '[ERROR] src/Test.java:[2,1] broken' >&2\nexit 1\n",
    );
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .run_focused_test(&FocusedTestInvocation {
            test_class: "org.example.UnknownTest".to_owned(),
            test_method: Some("missing".to_owned()),
            module: Some("apps/web".to_owned()),
            also_make: true,
            kind: TestKind::Unit,
        })
        .await;
    assert_eq!(result.report_status, TestReportStatus::Missing);
    assert!(result.summary.is_none());
    assert!(result.failures.is_empty());
    assert_eq!(result.build.outcome, MavenBuildOutcome::CompilationError);
}

#[test]
fn malformed_surefire_xml_is_an_explicit_error() {
    let root = TempDir::new().unwrap();
    let report = root.path().join("TEST-broken.xml");
    fs::write(&report, "<testsuite><broken></testsuite>").unwrap();
    let outcome = parse_test_reports(&[report], &mut no_sources(), str::to_owned).into_outcome();
    assert_eq!(outcome.status, TestReportStatus::Invalid);
    assert!(outcome.summary.is_none());
    let error = outcome.error.unwrap();
    assert!(
        error.starts_with("cannot read Surefire XML report TEST-broken.xml: "),
        "{error}"
    );
    assert_eq!(outcome.file_errors, [error]);
}

#[test]
fn a_corrupt_report_file_keeps_the_results_of_the_other_files() {
    let root = TempDir::new().unwrap();
    let broken = root.path().join("TEST-broken.xml");
    fs::write(&broken, "<testsuite><broken></testsuite>").unwrap();
    // The counts of this file do not fit, so none of them may reach the totals.
    let oversized = root.path().join("TEST-oversized.xml");
    fs::write(
        &oversized,
        format!(r#"<testsuite tests="{}" failures="0"/>"#, usize::MAX),
    )
    .unwrap();
    let valid = root.path().join("TEST-valid.xml");
    fs::write(
        &valid,
        r#"<testsuite tests="2" failures="1"><testcase classname="FooTest" name="fails"><failure message="expected"/></testcase></testsuite>"#,
    )
    .unwrap();
    let missing = root.path().join("TEST-unreadable.xml");
    // Well-formed XML that is not a suite must not count as an empty one.
    let wrong_root = root.path().join("TEST-wrong-root.xml");
    fs::write(&wrong_root, "<broken/>").unwrap();

    let outcome = parse_test_reports(
        &[broken, valid, oversized, missing, wrong_root],
        &mut no_sources(),
        str::to_owned,
    )
    .into_outcome();

    assert_eq!(outcome.status, TestReportStatus::Available);
    assert_eq!(
        outcome.summary,
        Some(TestSummary {
            passed: 1,
            failed: 1,
            errors: 0,
            skipped: 0,
        })
    );
    assert_eq!(outcome.failures.len(), 1);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.file_errors.len(), 4, "{:?}", outcome.file_errors);
    for (error, expected) in outcome.file_errors.iter().zip([
        "cannot read Surefire XML report TEST-broken.xml",
        "test report counts are out of range in Surefire XML report TEST-oversized.xml",
        "cannot read Surefire XML report TEST-unreadable.xml",
        "invalid Surefire XML report TEST-wrong-root.xml",
    ]) {
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn focused_test_selectors_follow_the_surefire_grammar() {
    let invocation = |test_class: &str, test_method: Option<&str>| FocusedTestInvocation {
        test_class: test_class.to_owned(),
        test_method: test_method.map(str::to_owned),
        module: None,
        also_make: false,
        kind: TestKind::Unit,
    };
    for (test_class, test_method, expected) in [
        ("FooTest", None, "FooTest"),
        ("*IT", None, "*IT"),
        ("com.acme.*Test", None, "com.acme.*Test"),
        ("Outer$*", None, "Outer$*"),
        ("Fo?Test", None, "Fo?Test"),
        ("A,B", None, "A,B"),
        ("Class#method", None, "Class#method"),
        ("A#first*,com.acme.B", None, "A#first*,com.acme.B"),
        ("FooTest#parameterized[0]", None, "FooTest#parameterized[0]"),
        ("*Test", Some("starts*"), "*Test#starts*"),
        ("FooTest", Some("param[*]"), "FooTest#param[*]"),
    ] {
        assert_eq!(
            focused_test_selector(&invocation(test_class, test_method)).unwrap(),
            expected
        );
    }

    let too_long = "A".repeat(MAX_TEST_SELECTOR_BYTES + 1);
    for test_class in [
        "",
        " ",
        "Foo Test",
        "Foo\tTest",
        "Foo\nTest",
        "com/acme/FooTest",
        "com\\acme\\FooTest",
        "Foo\0Test",
        "-DskipTests",
        "-Test",
        "A,-B",
        "!FooTest",
        "%regex[.*]",
        "FooTest;true",
        "Foo(Test)",
        "A,",
        ",A",
        "A,,B",
        "A#",
        "#method",
        "A#b#c",
        too_long.as_str(),
    ] {
        assert!(
            focused_test_selector(&invocation(test_class, None)).is_err(),
            "{test_class:?}"
        );
    }
    for (test_class, test_method) in [
        ("A,B", "method"),
        ("A#first", "second"),
        ("A", ""),
        ("A", "first,B"),
        ("A", "B#second"),
        ("A", "two words"),
        ("A", "-method"),
        ("A", too_long.as_str()),
    ] {
        assert!(
            focused_test_selector(&invocation(test_class, Some(test_method))).is_err(),
            "{test_class:?} {test_method:?}"
        );
    }
}

/// Runs a focused test against a fake Maven that runs `script` and exits successfully.
async fn focused_run(script: &str, test_class: &str, kind: TestKind) -> FocusedTestResult {
    let (_root, config) = wrapper_project(&format!("#!/bin/sh\n{script}\n"));
    MavenRunner::discover(&config)
        .unwrap()
        .run_focused_test(&FocusedTestInvocation {
            test_class: test_class.to_owned(),
            test_method: None,
            module: None,
            also_make: false,
            kind,
        })
        .await
}

// The log lines below are those of Surefire and Failsafe 3.2.5.
const SUREFIRE_GOAL: &str = "echo '[INFO] --- surefire:3.2.5:test (default-test) @ demo ---'";

const FAILSAFE_GOAL: &str =
    "echo '[INFO] --- failsafe:3.2.5:integration-test (default) @ demo ---'";

const SKIPPED_LINE: &str = "echo '[INFO] Tests are skipped.'";

const NO_TEST_COUNT: &str = "echo '[INFO] Tests run: 0, Failures: 0, Errors: 0, Skipped: 0'";

const EMPTY_SUITE: &str = "mkdir -p target/surefire-reports\nprintf '<testsuite tests=\"0\"/>' > target/surefire-reports/TEST-FooTest.xml";

const EMPTY_SUMMARY: &str = "mkdir -p target/failsafe-reports\necho '<failsafe-summary><completed>0</completed></failsafe-summary>' > target/failsafe-reports/failsafe-summary.xml";

#[tokio::test]
async fn a_selector_without_a_match_is_reported_as_no_tests_matched() {
    for (script, kind) in [
        (SUREFIRE_GOAL.to_owned(), TestKind::Unit),
        (format!("{SUREFIRE_GOAL}\n{NO_TEST_COUNT}"), TestKind::Unit),
        (
            "echo '[INFO] --- maven-surefire-plugin:2.22.2:test (default-test) @ demo ---'"
                .to_owned(),
            TestKind::Unit,
        ),
        (format!("{SUREFIRE_GOAL}\n{EMPTY_SUITE}"), TestKind::Unit),
        // The integration run skips Surefire on purpose, which says nothing about Failsafe.
        (
            format!("{SUREFIRE_GOAL}\n{SKIPPED_LINE}\n{FAILSAFE_GOAL}\n{EMPTY_SUMMARY}"),
            TestKind::Integration,
        ),
    ] {
        let result = focused_run(&script, "Nope*Test", kind).await;

        assert_eq!(
            result.report_status,
            TestReportStatus::NoTestsMatched,
            "{script}"
        );
        assert_eq!(result.tests_executed, Some(0), "{script}");
        assert!(
            result
                .report_error
                .as_deref()
                .unwrap()
                .contains("no test matched the selector `Nope*Test`"),
            "{result:?}"
        );
        assert_eq!(result.build.outcome, MavenBuildOutcome::Success);
    }
}

#[tokio::test]
async fn skipped_tests_are_named_in_the_result() {
    for (script, kind) in [
        (format!("{SUREFIRE_GOAL}\n{SKIPPED_LINE}"), TestKind::Unit),
        (
            format!("{SUREFIRE_GOAL}\n{SKIPPED_LINE}\n{FAILSAFE_GOAL}\n{SKIPPED_LINE}"),
            TestKind::Integration,
        ),
    ] {
        let result = focused_run(&script, "FooTest", kind).await;

        assert_eq!(result.report_status, TestReportStatus::Missing, "{script}");
        assert_eq!(result.tests_executed, Some(0), "{script}");
        let error = result.report_error.unwrap();
        for part in [
            "tests are skipped",
            "-DskipTests",
            "maven.test.skip",
            "`FooTest`",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }
}

#[tokio::test]
async fn an_unknown_number_of_executed_tests_is_not_reported_as_zero() {
    for (script, kind, confirmable) in [
        // Neither a report nor the test goal, for example without a bound Failsafe.
        ("exit 0".to_owned(), TestKind::Unit, false),
        (SUREFIRE_GOAL.to_owned(), TestKind::Integration, false),
        // A quiet build logs neither the mojo header nor Surefire's INFO lines.
        (
            "echo '[WARNING] quiet build'".to_owned(),
            TestKind::Unit,
            false,
        ),
        // Tests ran without XML reports.
        (
            format!("{SUREFIRE_GOAL}\necho '[INFO] Tests run: 3, Failures: 0, Errors: 0'"),
            TestKind::Unit,
            true,
        ),
        // A failed build explains itself.
        (format!("{SUREFIRE_GOAL}\nexit 1"), TestKind::Unit, true),
    ] {
        let result = focused_run(&script, "FooTest", kind).await;

        assert_eq!(result.report_status, TestReportStatus::Missing, "{script}");
        assert_eq!(result.tests_executed, None, "{script}");
        if confirmable {
            assert_eq!(result.report_error, None, "{script}");
            continue;
        }
        let error = result.report_error.unwrap();
        for part in [
            "test execution could not be confirmed",
            "`FooTest`",
            "-q",
            "-DskipTests",
            "maven.test.skip",
            "unbound test goal",
            "disabled XML reports",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }
}

/// Far more output than the 4096 bytes that the runner keeps of each end.
const LONG_OUTPUT: &str = "i=0\nwhile [ $i -lt 400 ]; do echo '[INFO] Downloading a dependency of the build'; i=$((i+1)); done";

#[tokio::test]
async fn truncated_output_does_not_hide_what_the_test_goal_logged() {
    let count = "echo '[INFO] Tests run: 3, Failures: 0, Errors: 0, Skipped: 0'";
    for (script, expected) in [
        // The skip line is in the retained tail, its mojo header is not.
        (
            format!("{LONG_OUTPUT}\n{SUREFIRE_GOAL}\n{LONG_OUTPUT}\n{SKIPPED_LINE}"),
            Some(0),
        ),
        (
            format!("{SUREFIRE_GOAL}\n{LONG_OUTPUT}\n{SKIPPED_LINE}"),
            Some(0),
        ),
        // The skip line is in the lost middle.
        (
            format!("{SUREFIRE_GOAL}\n{LONG_OUTPUT}\n{SKIPPED_LINE}\n{LONG_OUTPUT}"),
            Some(0),
        ),
        // A positive count in a tail without a header: tests ran.
        (format!("{SUREFIRE_GOAL}\n{LONG_OUTPUT}\n{count}"), None),
    ] {
        let result = focused_run(&script, "FooTest", TestKind::Unit).await;

        assert!(result.build.run.stdout_truncated, "{script}");
        assert_eq!(result.report_status, TestReportStatus::Missing, "{script}");
        assert_eq!(result.tests_executed, expected, "{script}");
        assert_eq!(
            result
                .report_error
                .is_some_and(|error| error.contains("tests are skipped")),
            expected.is_some(),
            "{script}"
        );
    }
}

#[test]
fn the_test_goal_scanner_reads_lines_that_arrive_in_pieces() {
    let mut scanner = TestGoalScanner::new(TestKind::Unit);
    let long_line = "x".repeat(MAX_SCANNED_LINE_BYTES * 2);
    let log = format!(
        "{long_line}\n[INFO] --- surefire:3.2.5:test (default-test) @ core ---\r\n{long_line}\n[INFO] Tests are skipped."
    );
    // The last line has no newline.
    for piece in log.as_bytes().chunks(7) {
        scanner.feed(piece);
        assert!(scanner.line.len() <= MAX_SCANNED_LINE_BYTES);
    }
    assert_eq!(
        scanner.finish(),
        TestGoalOutput {
            ran: true,
            skipped: true,
            counted_tests: false,
        }
    );
}
