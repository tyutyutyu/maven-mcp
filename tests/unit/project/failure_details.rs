//! Type, trace, duration and project frame of structured test failures.

use super::*;

/// The layout of a Surefire 3 report of JUnit 5 tests: the failure carries `message`, `type`
/// and the trace in CDATA; the error has no `message`.
const JUNIT5_REPORT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" version="3.0" name="org.example.FooTest" time="0.05" tests="2" errors="1" skipped="0" failures="1">
  <properties>
    <property name="java.version" value="21"/>
  </properties>
  <testcase name="errors" classname="org.example.FooTest" time="1,234.5">
    <error type="java.lang.IllegalStateException"><![CDATA[java.lang.IllegalStateException
	at org.example.Foo$Inner.lambda$run$0(Foo.java:7)
	at org.example.FooTest.errors(FooTest.java:17)
]]></error>
  </testcase>
  <testcase name="fails" classname="org.example.FooTest" time="0.012">
    <failure message="expected: &lt;1&gt; but was: &lt;2&gt;" type="org.opentest4j.AssertionFailedError"><![CDATA[org.opentest4j.AssertionFailedError: expected: <1> but was: <2>
	at org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
	at org.junit.jupiter.api.AssertEquals.failNotEqual(AssertEquals.java:197)
	at org.example.FooTest.fails(FooTest.java:12)
	at java.base/java.lang.reflect.Method.invoke(Method.java:580)
]]></failure>
    <system-out><![CDATA[at org.example.Foo.decoy(Foo.java:99)]]></system-out>
  </testcase>
</testsuite>
"#;

#[tokio::test]
async fn junit5_failures_carry_the_type_trace_duration_and_first_project_frame() {
    let (root, config) = wrapper_project(
        "#!/bin/sh\nmkdir -p core/target/surefire-reports\ncp report.xml core/target/surefire-reports/TEST-org.example.FooTest.xml\nexit 1\n",
    );
    fs::write(root.path().join("report.xml"), JUNIT5_REPORT).unwrap();
    write_source(root.path(), "core/src/test/java/org/example/FooTest.java");
    write_source(root.path(), "core/src/main/java/org/example/Foo.java");
    // The same class in another module, which sorts first, loses to the report's module.
    write_source(root.path(), "apps/web/src/main/java/org/example/Foo.java");
    let runner = MavenRunner::discover(&config).unwrap();

    let result = runner
        .run_focused_test(&FocusedTestInvocation {
            test_class: "org.example.FooTest".to_owned(),
            test_method: None,
            module: None,
            also_make: false,
            kind: TestKind::Unit,
        })
        .await;

    assert_eq!(result.report_status, TestReportStatus::Available);
    let [error, failure] = result.failures.as_slice() else {
        panic!("{:?}", result.failures);
    };
    assert_eq!(
        failure.exception_type.as_deref(),
        Some("org.opentest4j.AssertionFailedError")
    );
    assert_eq!(failure.message, "expected: <1> but was: <2>");
    assert_eq!(failure.duration_ms, Some(12));
    assert_eq!(failure.module.as_deref(), Some("core"));
    assert_eq!(
        failure.location,
        Some(TestFailureLocation {
            file: "core/src/test/java/org/example/FooTest.java".to_owned(),
            line: 12,
        })
    );
    let trace = failure.stack_trace.as_deref().unwrap();
    assert!(
        trace.starts_with("org.opentest4j.AssertionFailedError: expected: <1> but was: <2>\n"),
        "{trace}"
    );
    assert!(trace.contains("\tat org.example.FooTest.fails(FooTest.java:12)\n"));

    // A failure without `@message`.
    assert_eq!(
        error.exception_type.as_deref(),
        Some("java.lang.IllegalStateException")
    );
    assert_eq!(error.duration_ms, Some(1_234_500));
    assert_eq!(error.module.as_deref(), Some("core"));
    assert_eq!(
        error.location,
        Some(TestFailureLocation {
            file: "core/src/main/java/org/example/Foo.java".to_owned(),
            line: 7,
        })
    );
    let trace = error.stack_trace.as_deref().unwrap();
    assert!(
        trace.starts_with("java.lang.IllegalStateException\n"),
        "{trace}"
    );
    // The message stays the element text, as before there was a separate trace.
    assert_eq!(error.message.trim_end(), trace);

    let last = runner.last_test_failures().await;
    assert_eq!(last.failures, result.failures);
    let retained_traces = result
        .failures
        .iter()
        .filter_map(|failure| failure.stack_trace.as_deref())
        .map(str::len)
        .sum::<usize>();
    assert!(runner.retained_test_result_bytes() >= retained_traces as u64);
}

#[test]
fn stack_traces_are_redacted_then_bounded_and_located_beyond_the_bound() {
    let root = TempDir::new().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    write_source(&root_path, "src/test/java/FooTest.java");
    let reports = root_path.join("target/surefire-reports");
    fs::create_dir_all(&reports).unwrap();
    let report = reports.join("TEST-FooTest.xml");
    let library_frames = "\tat org.lib.Deep.call(Deep.java:1)\n".repeat(100);
    let long_line = "x".repeat(MAX_STACK_TRACE_CHARS - 12);
    fs::write(
        &report,
        format!(
            r#"<testsuite tests="3" failures="3">
<testcase classname="FooTest" name="deep" time="soon"><failure type="token={SECRET_MARKER}"><![CDATA[java.lang.AssertionError: password={SECRET_MARKER}
{library_frames}	at FooTest.deep(FooTest.java:3)]]></failure></testcase>
<testcase classname="FooTest" name="long"><failure><![CDATA[{long_line} token={SECRET_MARKER}]]></failure></testcase>
<testcase classname="FooTest" name="untraced" time="-1"><failure message="no trace" type=""/></testcase>
</testsuite>"#
        ),
    )
    .unwrap();
    let redact = |text: &str| crate::redaction::redact_sensitive_values(text).0;

    let parsed = parse_test_reports(&[report], &mut ReactorSources::new(&root_path, []), redact);

    let [deep, long, untraced] = parsed.failures.as_slice() else {
        panic!("{:?} {:?}", parsed.failures, parsed.file_errors);
    };
    assert_eq!(deep.exception_type.as_deref(), Some("token=<redacted>"));
    let trace = deep.stack_trace.as_deref().unwrap();
    assert_eq!(trace.lines().count(), MAX_STACK_TRACE_LINES);
    assert!(
        trace.starts_with("java.lang.AssertionError: password=<redacted>\n"),
        "{trace}"
    );
    assert_eq!(deep.module.as_deref(), Some("."));
    assert_eq!(
        deep.location,
        Some(TestFailureLocation {
            file: "src/test/java/FooTest.java".to_owned(),
            line: 3,
        })
    );
    assert_eq!(deep.duration_ms, None);
    // A secret on the character bound is redacted before the cut.
    let trace = long.stack_trace.as_deref().unwrap();
    assert_eq!(trace.chars().count(), MAX_STACK_TRACE_CHARS);
    assert!(trace.ends_with(" token=<reda"), "{}", &trace[7_900..]);
    assert_eq!(untraced.exception_type, None);
    assert_eq!(untraced.stack_trace, None);
    assert_eq!(untraced.location, None);
    assert_eq!(untraced.module, None);
    assert_eq!(untraced.duration_ms, None);
}

#[test]
fn stack_frames_resolve_only_source_files_inside_the_project() {
    let outside = TempDir::new().unwrap();
    write_source(outside.path(), "org/escape/Secret.java");
    let root = TempDir::new().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    write_source(&root_path, "core/src/main/kotlin/org/example/Util.kt");
    fs::create_dir_all(root_path.join("core/src/test/java/org")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("org/escape"),
        root_path.join("core/src/test/java/org/escape"),
    )
    .unwrap();
    let core = root_path.join("core");
    let mut sources = ReactorSources::new(&root_path, [("core", core.as_path())]);
    let report = root_path.join("core/target/surefire-reports/TEST-FooTest.xml");

    for ignored in [
        "org.example.UtilKt.run(Util.kt:4)",
        "\tat org.example.UtilKt.run(Unknown Source)",
        "\tat org.example.UtilKt.run(Native Method)",
        "\tat org.example.UtilKt.run(Util.kt)",
        "\tat org.example.UtilKt.run(Util.class:4)",
        "\tat org.example.UtilKt.run(../example/Util.kt:4)",
        "\tat .org.example.UtilKt.run(Util.kt:4)",
        "\tat org.escape.Secret.run(Secret.java:4)",
        "\tat org.example.Missing.run(Missing.java:4)",
    ] {
        assert_eq!(
            sources.first_project_frame(ignored, &report),
            None,
            "{ignored}"
        );
    }
    // A Kotlin file facade with a backquoted test name, behind a class loader prefix.
    let frame = sources
        .first_project_frame(
            "Caused by: java.lang.Error\n\tat app//org.example.UtilKt.rejects (empty)(Util.kt:4)",
            &report,
        )
        .unwrap();
    assert_eq!(
        frame,
        stack_frames::ProjectFrame {
            module: "core".to_owned(),
            file: "core/src/main/kotlin/org/example/Util.kt".to_owned(),
            line: 4,
        }
    );
}
