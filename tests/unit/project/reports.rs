//! Which report files are read, and the XML limits.

use super::*;

const PASSED_SUITE: &str =
    r#"<testsuite tests="1"><testcase classname="FooTest" name="runs"/></testsuite>"#;

#[tokio::test]
async fn stale_reports_beyond_the_file_limit_do_not_affect_a_focused_test() {
    let script = format!(
        "#!/bin/sh\nprintf '%s' '{PASSED_SUITE}' > core/target/surefire-reports/TEST-FooTest.xml\n"
    );
    let (root, config) = wrapper_project(&script);
    for module in ["core", "apps/web"] {
        let reports = root.path().join(module).join("target/surefire-reports");
        fs::create_dir_all(&reports).unwrap();
        for number in 0..2500 {
            fs::write(reports.join(format!("TEST-Stale{number}.xml")), "<broken>").unwrap();
        }
    }

    let result = run_foo_test(&config).await;

    assert_eq!(result.report_status, TestReportStatus::Available);
    assert_eq!(result.tests_executed, Some(1));
    assert!(
        result.report_errors.is_empty(),
        "{:?}",
        result.report_errors
    );
    assert!(!result.incomplete);
    assert_eq!(result.skipped_reports, 0);
}

#[tokio::test]
async fn a_run_with_more_reports_than_the_limit_reads_the_newest_and_says_so() {
    let count = crate::config::MAX_XML_FILES + 1;
    let script = format!(
        "#!/bin/sh\nmkdir -p target/surefire-reports\nnumber=0\nwhile [ $number -lt {count} ]; do\n  printf '%s' '{PASSED_SUITE}' > target/surefire-reports/TEST-$number.xml\n  number=$((number+1))\ndone\nmkdir -p target/failsafe-reports\nprintf '%s' '{PASSED_SUITE}' > target/failsafe-reports/TEST-BarIT.xml\n"
    );
    let (_root, mut config) = wrapper_project(&script);
    config.timeout = Duration::from_secs(60);

    let result = run_foo_test(&config).await;

    assert_eq!(result.report_status, TestReportStatus::Available);
    assert!(result.incomplete);
    assert_eq!(result.skipped_reports, 1);
    // The limit applies to each report set, so the Failsafe report still counts.
    assert_eq!(
        result.tests_executed,
        Some(crate::config::MAX_XML_FILES + 1)
    );
    assert!(
        result.report_errors.is_empty(),
        "{:?}",
        result.report_errors
    );
}

#[test]
fn the_soft_limit_keeps_the_newest_reports_in_path_order() {
    let at = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    let reports = vec![(at(1), "a"), (at(3), "c"), (at(2), "b")];
    assert_eq!(
        report_files::newest(reports.clone(), 2),
        (vec!["b", "c"], 1)
    );
    assert_eq!(report_files::newest(reports, 3), (vec!["a", "b", "c"], 0));
}

#[tokio::test]
async fn reports_outside_the_module_build_directories_are_never_read() {
    let outside = [
        "node_modules/pkg/target/surefire-reports/TEST-Node.xml",
        "tools/target/surefire-reports/TEST-Tools.xml",
        "core/target/nested/surefire-reports/TEST-Nested.xml",
        "core/surefire-reports/TEST-Source.xml",
    ];
    let writes = outside
        .iter()
        .map(|path| {
            let directory = Path::new(path).parent().unwrap().display();
            format!("mkdir -p {directory}\nprintf '%s' '<broken>' > {path}\n")
        })
        .collect::<String>();
    let script = format!(
        "#!/bin/sh\n{writes}mkdir -p core/target/surefire-reports\nprintf '%s' '{PASSED_SUITE}' > core/target/surefire-reports/TEST-FooTest.xml\n"
    );
    let (root, config) = wrapper_project(&script);
    for path in [
        "node_modules/pkg/target/site/jacoco/jacoco.xml",
        "tools/target/site/jacoco/jacoco.xml",
        "core/target/nested/jacoco.xml",
    ] {
        write_report(root.path(), path, "<broken>");
    }
    // A symbolic link below a module is not followed, also into the project.
    std::os::unix::fs::symlink(
        root.path().join("tools/target"),
        root.path().join("apps/target"),
    )
    .unwrap();

    let result = run_foo_test(&config).await;
    assert_eq!(result.report_status, TestReportStatus::Available);
    assert_eq!(result.tests_executed, Some(1));
    assert!(
        result.report_errors.is_empty(),
        "{:?}",
        result.report_errors
    );

    let coverage = MavenRunner::discover(&config).unwrap().jacoco_coverage();
    assert_eq!(coverage.status, CoverageStatus::Missing, "{coverage:?}");
}

#[test]
fn xml_limits_reach_pom_effective_pom_jacoco_and_surefire_parsers() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let jacoco = root.path().join("core/target/site/jacoco/jacoco.xml");
    fs::create_dir_all(jacoco.parent().unwrap()).unwrap();
    let effective = root.path().join("effective.xml");
    let surefire = root.path().join("TEST-limit.xml");
    let inputs = [
        (
            " ".repeat(crate::config::DEFAULT_MAX_XML_BYTES + 1),
            "MAX_XML_BYTES",
        ),
        (
            format!(
                "{}{}",
                "<a>".repeat(crate::config::MAX_XML_DEPTH + 1),
                "</a>".repeat(crate::config::MAX_XML_DEPTH + 1)
            ),
            "MAX_XML_DEPTH",
        ),
        (
            format!("<a>{}</a>", "<b/>".repeat(crate::config::MAX_XML_ELEMENTS)),
            "MAX_XML_ELEMENTS",
        ),
    ];
    for (xml, limit) in inputs {
        for path in [&root.path().join("pom.xml"), &effective, &jacoco, &surefire] {
            fs::write(path, &xml).unwrap();
        }
        assert!(
            format!(
                "{:#}",
                discover_project(root.path(), true, &[]).unwrap_err()
            )
            .contains(limit)
        );
        assert!(format!("{:#}", parse_effective_pom(&effective).unwrap_err()).contains(limit));
        assert!(format!("{:#}", runner.read_jacoco_reports().err().unwrap()).contains(limit));
        let errors = parse_test_reports(
            std::slice::from_ref(&surefire),
            &mut no_sources(),
            str::to_owned,
        )
        .file_errors;
        assert!(errors[0].contains(limit), "{errors:?}");
    }
}
