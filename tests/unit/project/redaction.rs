//! Redaction and bounded truncation of results.

use super::*;

#[tokio::test]
async fn unicode_and_complete_authorization_output_is_redacted_without_panicking() {
    let (root, config) = wrapper_project(&format!(
        "#!/bin/sh\nprintf '%s\\n' 'İ password=é' 'Authorization: Bearer {SECRET_MARKER}' \"$PWD/x secret={SECRET_MARKER}\"\n"
    ));
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner.run_arguments(&[]).await.unwrap();
    assert_eq!(result.status, MavenRunStatus::Success);
    assert_eq!(
        result.stdout,
        "İ password=<redacted>\nAuthorization: <redacted>\n<PROJECT_ROOT>/x secret=<redacted>\n"
    );
    assert_eq!(result.redaction_count, 4);
    assert!(
        !result
            .stdout
            .contains(root.path().to_string_lossy().as_ref())
    );
}

#[tokio::test]
async fn structured_test_failures_and_last_failures_are_redacted_before_truncation() {
    let long_message = format!("{} token={SECRET_MARKER}", "x".repeat(1_988));
    let report = format!(
        r#"<testsuite tests="3" failures="2" errors="1" skipped="0">
            <testcase classname="org.example.FooTest" name="fails[password={SECRET_MARKER}]"><failure message="{long_message}"/></testcase>
            <testcase classname="org.example.FooTest" name="quoted"><failure message="{{&quot;password&quot;:&quot;a\&quot;{SECRET_MARKER}&quot;}} secret=a;{SECRET_MARKER}"/></testcase>
            <testcase classname="org.example.FooTest" name="errors"><error>Authorization: Basic {SECRET_MARKER} at ROOT/src</error></testcase>
        </testsuite>"#
    );
    let script = format!(
        "#!/bin/sh\nmkdir -p core/target/surefire-reports\nprintf '%s' '{}' | sed \"s#ROOT#$PWD#\" > core/target/surefire-reports/TEST-org.example.FooTest.xml\nexit 1\n",
        report.replace('\'', "'\\''")
    );
    let (root, config) = wrapper_project(&script);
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
    assert_eq!(result.failures.len(), 3);
    assert_eq!(result.failures[0].class_name, "org.example.FooTest");
    assert_eq!(result.failures[0].message, "Authorization: <redacted>");
    assert_eq!(result.failures[1].test_name, "fails[password=<redacted>]");
    assert_eq!(result.failures[1].message.chars().count(), 2_000);
    assert!(result.failures[1].message.ends_with(" token=<reda"));
    assert_eq!(
        result.failures[2].message,
        r#"{"password":<redacted>} secret=<redacted>"#
    );
    let last = runner.last_test_failures().await;
    assert_eq!(last.failures, result.failures);
    let serialized = serde_json::to_string(&last).unwrap();
    assert!(!serialized.contains(SECRET_MARKER), "{serialized}");
    assert!(!serialized.contains(root.path().to_string_lossy().as_ref()));
}

#[test]
fn effective_pom_masks_sensitive_properties_and_keeps_other_values() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("effective.xml");
    fs::write(
        &path,
        format!(
            "<project><artifactId>a</artifactId><properties><db.password>{SECRET_MARKER}</db.password><repository.url>https://ci:{SECRET_MARKER}@repo.example/r</repository.url><java.version>21</java.version><encoding>UTF-8</encoding></properties></project>"
        ),
    )
    .unwrap();
    let properties = &parse_effective_pom(&path).unwrap()[0].properties;
    assert_eq!(properties["db.password"], "<redacted>");
    assert_eq!(
        properties["repository.url"],
        "https://<credentials>@repo.example/r"
    );
    assert_eq!(properties["java.version"], "21");
    assert_eq!(properties["encoding"], "UTF-8");
}

#[tokio::test]
async fn a_truncated_tail_never_starts_inside_a_key_value_pair() {
    // The last 24 bytes of each stream start within the value, after its key.
    const SCRIPT: &str = "printf 'first line\\npassword=synthetic-secret-value-0123\\nlast line\\n'\nprintf 'first line\\ntoken: synthetic-secret-value-0123\\nlast line\\n' >&2";
    for exit in [0, 1] {
        let (_root, mut config) = wrapper_project(&format!("#!/bin/sh\n{SCRIPT}\nexit {exit}\n"));
        config.max_output_bytes = 24;
        let mut run = MavenRunner::discover(&config)
            .unwrap()
            .run_arguments(&[])
            .await
            .unwrap();
        run.apply_output(MavenOutputMode::Tail);

        assert_eq!(run.stdout, "last line\n", "exit {exit}");
        assert_eq!(run.stderr, "last line\n", "exit {exit}");
        assert!(run.stdout_truncated && run.stderr_truncated);
    }
}

#[tokio::test]
async fn a_truncated_tail_hides_the_rest_of_a_private_key_whose_start_was_cut() {
    let (_root, mut config) = wrapper_project(
        "#!/bin/sh\nprintf -- '-----BEGIN PRIVATE KEY-----\\nsyntheticsecretline\\nsyntheticsecretline\\n-----END PRIVATE KEY-----\\nlast line\\n'\nexit 1\n",
    );
    config.max_output_bytes = 64;
    let run = MavenRunner::discover(&config)
        .unwrap()
        .run_arguments(&[])
        .await
        .unwrap();

    assert_eq!(run.stdout, "<redacted>\nlast line\n");
    assert_eq!(run.redaction_count, 1);
}

#[test]
fn the_selector_cuts_at_a_line_boundary_and_redacts_the_tail_again() {
    let kept = "--password synthetic-secret-value\n";
    let filler = "x".repeat(MAVEN_OUTPUT_TAIL_BYTES - kept.len() - 1);
    let mut run = run_with_output(
        MavenRunStatus::Success,
        &format!("cut\n{filler}\n{kept}"),
        &"y".repeat(MAVEN_OUTPUT_TAIL_BYTES + 1),
    );

    run.apply_output(MavenOutputMode::Tail);

    assert_eq!(run.stdout, format!("{filler}\n--password <redacted>\n"));
    assert_eq!(run.redaction_count, 1);
    assert_eq!(run.stderr, "", "a part of one line is not returned");
    assert!(run.stdout_truncated && run.stderr_truncated);
}
