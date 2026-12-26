use std::fs;

use tempfile::TempDir;

use super::*;

#[path = "../support/annotated_class.rs"]
mod annotated_class;

use annotated_class::{ABSTRACT, TestClassFile};

/// Reactor sources that hold no file, for tests that only read reports.
fn no_sources() -> ReactorSources<'static> {
    ReactorSources::new(Path::new("/nonexistent"), [])
}

const PASSED_SUITE: &str =
    r#"<testsuite tests="1"><testcase classname="FooTest" name="runs"/></testsuite>"#;

fn write_report(root: &Path, relative: &str, xml: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, xml).unwrap();
}

async fn run_foo_test(config: &ProjectExecutionConfig) -> FocusedTestResult {
    MavenRunner::discover(config)
        .unwrap()
        .run_focused_test(&FocusedTestInvocation {
            test_class: "FooTest".to_owned(),
            test_method: None,
            module: None,
            also_make: false,
            kind: TestKind::Unit,
        })
        .await
}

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

fn jacoco_class(name: &str, missed: u64, covered: u64) -> String {
    format!(
        r#"<class name="org/example/{name}"><counter type="LINE" missed="{missed}" covered="{covered}"/></class>"#
    )
}

fn jacoco_body(classes: &[(&str, u64, u64)]) -> String {
    let (missed, covered) = classes.iter().fold((0, 0), |(missed, covered), class| {
        (missed + class.1, covered + class.2)
    });
    let source_files = classes
        .iter()
        .map(|(name, missed, covered)| {
            let lines = (1..=missed + covered)
                .map(|number| (number, number <= *covered))
                .collect::<Vec<_>>();
            jacoco_source_file(name, &lines)
        })
        .collect::<String>();
    let classes = classes
        .iter()
        .map(|(name, missed, covered)| jacoco_class(name, *missed, *covered))
        .collect::<String>();
    format!(
        r#"<package name="org/example">{classes}{source_files}</package><counter type="LINE" missed="{missed}" covered="{covered}"/>"#
    )
}

/// `lines` are `(number, covered)` pairs.
fn jacoco_source_file(name: &str, lines: &[(u64, bool)]) -> String {
    let lines = lines
        .iter()
        .map(|(number, covered)| {
            let (missed, covered) = (u64::from(!covered), u64::from(*covered));
            format!(r#"<line nr="{number}" mi="{missed}" ci="{covered}" mb="0" cb="0"/>"#)
        })
        .collect::<String>();
    format!(r#"<sourcefile name="{name}.java">{lines}</sourcefile>"#)
}

fn gap_lines(result: &CoverageGapResult) -> Vec<(&str, &str, u64)> {
    result
        .gaps
        .iter()
        .map(|gap| {
            let covered = gap.line.as_ref().unwrap().covered;
            (gap.module.as_str(), gap.class_name.as_str(), covered)
        })
        .collect()
}

#[test]
fn unit_and_integration_coverage_of_a_module_counts_each_class_once() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    write_report(
        root.path(),
        "core/target/site/jacoco/jacoco.xml",
        &format!(
            "<report>{}</report>",
            jacoco_body(&[("Both", 8, 2), ("UnitOnly", 0, 5)])
        ),
    );
    write_report(
        root.path(),
        "core/target/site/jacoco-it/jacoco.xml",
        &format!(
            "<report>{}</report>",
            jacoco_body(&[("Both", 3, 7), ("ItOnly", 1, 1)])
        ),
    );
    let runner = MavenRunner::discover(&config).unwrap();

    let summary = runner.jacoco_coverage();
    assert_eq!(summary.reports.len(), 1);
    let lines = summary.project_metrics.lines.as_ref().unwrap();
    assert_eq!((lines.missed, lines.covered), (4, 13));
    assert_eq!(
        gap_lines(&runner.jacoco_coverage_gaps(None)),
        [
            ("core", "org.example.ItOnly", 1),
            ("core", "org.example.Both", 7),
            ("core", "org.example.UnitOnly", 5),
        ]
    );
}

/// A report whose outer class and anonymous class share line 2.
fn shared_line_report(covered: [bool; 3]) -> String {
    let count = |lines: &[bool]| lines.iter().filter(|line| **line).count() as u64;
    let outer = count(&covered[..2]);
    let nested = count(&covered[1..]);
    let all = count(&covered);
    let lines = [(1, covered[0]), (2, covered[1]), (3, covered[2])];
    format!(
        r#"<report><package name="org/example">{}{}{}</package><counter type="LINE" missed="{}" covered="{all}"/></report>"#,
        jacoco_class("Outer", 2 - outer, outer),
        jacoco_class("Outer$1", 2 - nested, nested),
        jacoco_source_file("Outer", &lines),
        3 - all,
    )
}

#[test]
fn merged_line_totals_count_a_line_that_classes_share_once() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let unit = "core/target/site/jacoco/jacoco.xml";
    let integration = "core/target/site/jacoco-it/jacoco.xml";
    let report = shared_line_report([true, true, false]);
    write_report(root.path(), unit, &report);
    write_report(root.path(), integration, &report);
    let runner = MavenRunner::discover(&config).unwrap();
    let lines = || {
        let metrics = runner.jacoco_coverage().project_metrics;
        let lines = metrics.lines.unwrap();
        (lines.missed, lines.covered)
    };

    assert_eq!(lines(), (1, 2));

    write_report(
        root.path(),
        integration,
        &shared_line_report([false, false, true]),
    );
    assert_eq!(lines(), (0, 3));
}

#[test]
fn reports_without_line_data_keep_the_best_line_total() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    for (path, missed, covered) in [
        ("core/target/site/jacoco/jacoco.xml", 3, 1),
        ("core/target/site/jacoco-it/jacoco.xml", 1, 3),
    ] {
        let report = format!(
            r#"<report><package name="org/example">{}</package><counter type="LINE" missed="{missed}" covered="{covered}"/></report>"#,
            jacoco_class("Foo", missed, covered)
        );
        write_report(root.path(), path, &report);
    }

    let summary = MavenRunner::discover(&config).unwrap().jacoco_coverage();

    let lines = summary.project_metrics.lines.unwrap();
    assert_eq!((lines.missed, lines.covered), (1, 3));
}

fn aggregate_of(groups: &[(&str, &str)]) -> String {
    let groups = groups
        .iter()
        .map(|(name, class)| {
            format!(
                r#"<group name="{name}">{}</group>"#,
                jacoco_body(&[(class, 1, 3)])
            )
        })
        .collect::<String>();
    format!("<report>{groups}</report>")
}

#[test]
fn an_aggregate_group_named_like_a_module_selector_replaces_nothing() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    write_pom(&root.path().join("core/pom.xml"), "core-lib", "jar", &[]);
    write_report(
        root.path(),
        "core/target/site/jacoco/jacoco.xml",
        &format!("<report>{}</report>", jacoco_body(&[("Own", 0, 2)])),
    );
    write_report(
        root.path(),
        "target/site/jacoco-aggregate/jacoco.xml",
        &aggregate_of(&[("core", "External")]),
    );
    let runner = MavenRunner::discover(&config).unwrap();

    assert_eq!(
        gap_lines(&runner.jacoco_coverage_gaps(None)),
        [
            ("core", "org.example.External", 3),
            ("core", "org.example.Own", 2),
        ]
    );
    let summary = runner.jacoco_coverage();
    assert_eq!(summary.reports.len(), 2);
    assert_eq!(summary.missing_modules, ["apps/web"]);
}

#[test]
fn a_group_of_an_artifact_id_that_modules_share_is_never_assigned_to_one() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    write_pom(&root.path().join("apps/web/pom.xml"), "core", "war", &[]);
    write_report(
        root.path(),
        "target/site/jacoco-aggregate/jacoco.xml",
        &aggregate_of(&[("core", "Same"), ("core", "Same")]),
    );
    let runner = MavenRunner::discover(&config).unwrap();

    // Without own reports the two projects are listed together and both count.
    let summary = runner.jacoco_coverage();
    assert_eq!(summary.reports.len(), 1);
    assert_eq!(summary.reports[0].module, "core");
    assert_eq!(summary.missing_modules, ["apps/web", "core"]);
    let lines = summary.project_metrics.lines.unwrap();
    assert_eq!((lines.missed, lines.covered), (2, 6));

    write_report(
        root.path(),
        "core/target/site/jacoco/jacoco.xml",
        &format!("<report>{}</report>", jacoco_body(&[("Own", 0, 2)])),
    );
    // With own reports the group cannot be told apart from them and does not count.
    let summary = runner.jacoco_coverage();
    assert_eq!(summary.reports.len(), 1);
    assert_eq!(summary.missing_modules, ["apps/web"]);
    let lines = summary.project_metrics.lines.unwrap();
    assert_eq!((lines.missed, lines.covered), (0, 2));
}

#[test]
fn an_aggregate_report_replaces_the_reports_of_the_modules_it_covers() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let own = |name| format!("<report>{}</report>", jacoco_body(&[(name, 9, 1)]));
    write_report(
        root.path(),
        "core/target/site/jacoco/jacoco.xml",
        &own("Core"),
    );
    write_report(root.path(), "apps/web/target/jacoco.xml", &own("Web"));
    let aggregate = format!(
        r#"<report><group name="root"><group name="core">{}</group></group></report>"#,
        jacoco_body(&[("Core", 2, 8)])
    );
    write_report(
        root.path(),
        "target/site/jacoco-aggregate/jacoco.xml",
        &aggregate,
    );
    // A second aggregate report does not count the module again.
    write_report(
        root.path(),
        "apps/target/site/jacoco-aggregate/jacoco.xml",
        &aggregate,
    );
    let runner = MavenRunner::discover(&config).unwrap();

    let summary = runner.jacoco_coverage();
    assert_eq!(summary.status, CoverageStatus::Available);
    assert!(summary.missing_modules.is_empty());
    let lines = summary.project_metrics.lines.as_ref().unwrap();
    assert_eq!((lines.missed, lines.covered), (11, 9));
    assert_eq!(
        gap_lines(&runner.jacoco_coverage_gaps(None)),
        [
            ("apps/web", "org.example.Web", 1),
            ("core", "org.example.Core", 8),
        ]
    );
}

#[test]
fn an_aggregate_group_that_names_no_module_is_listed_without_becoming_a_path() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let outside = TempDir::new().unwrap();
    let name = outside.path().display().to_string();
    write_report(
        root.path(),
        "target/site/jacoco-aggregate/jacoco.xml",
        &format!(
            r#"<report><group name="{name}">{}</group></report>"#,
            jacoco_body(&[("Other", 1, 1)])
        ),
    );
    // Newer classes below the named directory would make a report that looked there stale.
    std::thread::sleep(Duration::from_millis(20));
    write_report(outside.path(), "target/classes/Foo.class", "later");

    let summary = MavenRunner::discover(&config).unwrap().jacoco_coverage();

    assert_eq!(summary.reports.len(), 1);
    assert_eq!(summary.reports[0].module, name);
    assert!(!summary.reports[0].stale);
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

fn write_pom(path: &Path, artifact_id: &str, packaging: &str, modules: &[&str]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let modules = modules
        .iter()
        .map(|module| format!("<module>{module}</module>"))
        .collect::<String>();
    fs::write(
            path,
            format!(
                "<project><modelVersion>4.0.0</modelVersion><artifactId>{artifact_id}</artifactId><packaging>{packaging}</packaging><modules>{modules}</modules></project>"
            ),
        )
        .unwrap();
}

/// Writes the script through a separate `install` process: a write descriptor of this process,
/// inherited by a child that a parallel test forks, would make executing it fail with ETXTBSY.
fn write_executable(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let staged = path.with_extension("tmp");
    fs::write(&staged, script).unwrap();
    let status = std::process::Command::new("install")
        .arg("-m")
        .arg("0755")
        .arg(&staged)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "install failed for {}", path.display());
    fs::remove_file(staged).unwrap();
}

/// Names a local file as the wrapper's distribution, so that the wrapper needs no download.
fn write_wrapper_properties(root: &Path) {
    let distribution = root.join(".mvn/wrapper/maven.zip");
    fs::create_dir_all(root.join(".mvn/wrapper")).unwrap();
    fs::write(&distribution, "").unwrap();
    fs::write(
        root.join(".mvn/wrapper/maven-wrapper.properties"),
        format!("distributionUrl=file://{}", distribution.display()),
    )
    .unwrap();
}

fn wrapper_project(script: &str) -> (TempDir, ProjectExecutionConfig) {
    let root = TempDir::new().unwrap();
    write_pom(
        &root.path().join("pom.xml"),
        "root",
        "pom",
        &["core", "apps"],
    );
    write_pom(&root.path().join("core/pom.xml"), "core", "jar", &[]);
    write_pom(&root.path().join("apps/pom.xml"), "apps", "pom", &["web"]);
    write_pom(&root.path().join("apps/web/pom.xml"), "web", "war", &[]);
    write_wrapper_properties(root.path());
    write_executable(&root.path().join("mvnw"), script);
    let repository = root.path().join("execution-repository");
    fs::create_dir(&repository).unwrap();
    let config = ProjectExecutionConfig {
        project_root: root.path().to_owned(),
        maven_executable: None,
        execution_repository: Some(repository),
        timeout: Duration::from_secs(2),
        max_output_bytes: 4096,
        max_results: 100,
        network_enabled: false,
        allow_arbitrary_execution: false,
        java_environment: JavaEnvironment::Inherit,
        child_environment: ChildEnvironment::default(),
    };
    (root, config)
}

#[test]
fn discovers_wrapper_and_nested_reactor_modules() {
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();

    assert!(runner.project().wrapper);
    assert_eq!(runner.project().artifact_id, "root");
    assert_eq!(runner.project().packaging, "pom");
    assert_eq!(
        runner
            .project()
            .modules
            .iter()
            .map(|module| (module.selector.clone(), module.packaging.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("apps".to_owned(), "pom".to_owned()),
            ("apps/web".to_owned(), "war".to_owned()),
            ("core".to_owned(), "jar".to_owned()),
        ]
    );
}

#[test]
fn selects_an_absolute_system_maven_without_a_wrapper() {
    let root = TempDir::new().unwrap();
    write_pom(&root.path().join("pom.xml"), "single", "jar", &[]);
    let executable_dir = TempDir::new().unwrap();
    let executable = executable_dir.path().join("mvn");
    write_executable(&executable, "#!/bin/sh\nexit 0\n");
    let config = ProjectExecutionConfig {
        project_root: root.path().to_owned(),
        maven_executable: Some(executable),
        execution_repository: None,
        timeout: Duration::from_secs(1),
        max_output_bytes: 1024,
        max_results: 100,
        network_enabled: false,
        allow_arbitrary_execution: false,
        java_environment: JavaEnvironment::Inherit,
        child_environment: ChildEnvironment::default(),
    };

    let runner = MavenRunner::discover(&config).unwrap();
    assert!(!runner.project().wrapper);
    assert_eq!(runner.project().artifact_id, "single");
}

#[tokio::test]
async fn arbitrary_arguments_reject_nul_before_starting_maven() {
    let (root, config) = wrapper_project("#!/bin/sh\ntouch child-started\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let error = runner
        .run_arguments(&["bad\0argument".to_owned()])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("NUL"));
    assert!(!root.path().join("child-started").exists());
}

#[tokio::test]
async fn runs_validated_module_arguments_and_redacts_sensitive_output() {
    let (root, config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\\n' \"$@\"\nprintf 'password=hunter2 root=%s url=https://user:pass@example.invalid/repo\\n' \"$PWD\" >&2\n",
    );
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: Some("apps/web".to_owned()),
            also_make: true,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::Success);
    assert!(result.stdout.contains("--offline"));
    assert!(
        result
            .stdout
            .contains("--projects\napps/web\n--also-make\ncompile")
    );
    assert!(
        !result.stdout.contains(
            config
                .execution_repository
                .as_ref()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
    assert!(!result.stderr.contains("hunter2"));
    assert!(!result.stderr.contains("user:pass"));
    assert!(
        !result
            .stderr
            .contains(root.path().to_string_lossy().as_ref())
    );
    assert!(result.redaction_count >= 3);
}

#[tokio::test]
async fn applies_jenv_selected_java_only_to_the_maven_child() {
    let jenv_root = TempDir::new().unwrap();
    let java_home = jenv_root.path().join("jdks/selected");
    write_executable(&java_home.join("bin/java"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &jenv_root.path().join("bin/jenv"),
        "#!/bin/sh\nversion=$(sed -n '1p' .java-version)\nprintf '%s\\n' \"$JENV_ROOT/jdks/$version\"\n",
    );
    let wrapper = format!(
        "#!/bin/sh\n[ \"$JAVA_HOME\" = '{}' ] || exit 8\ncase \"$PATH\" in \"$JAVA_HOME/bin:\"*) exit 0 ;; *) exit 9 ;; esac\n",
        java_home.display()
    );
    let (project, mut config) = wrapper_project(&wrapper);
    fs::write(project.path().join(".java-version"), "selected\n").unwrap();
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::Success, "{result:#?}");
}

/// Cargo sets `CARGO_MANIFEST_DIR` for the test process: a variable no child needs.
/// The fake jenv and wrapper record variable names only, never the host's values.
#[tokio::test]
async fn jenv_and_maven_children_receive_the_reduced_environment() {
    let jenv_root = TempDir::new().unwrap();
    let java_home = jenv_root.path().join("jdks/selected");
    write_executable(&java_home.join("bin/java"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &jenv_root.path().join("bin/jenv"),
        &format!(
            "#!/bin/sh\nawk 'BEGIN {{ for (name in ENVIRON) print name }}' > \"$JENV_ROOT/child-environment\"\nprintf '%s\\n' '{}'\n",
            java_home.display()
        ),
    );
    let (project, mut config) = wrapper_project(
        "#!/bin/sh\nawk 'BEGIN { for (name in ENVIRON) print name }' > child-environment\n",
    );
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    for (child_environment, inherited) in [
        (ChildEnvironment::default(), false),
        (ChildEnvironment::Inherit, true),
    ] {
        config.child_environment = child_environment;
        let result = MavenRunner::discover(&config)
            .unwrap()
            .run(&MavenInvocation {
                phase: LifecyclePhase::Compile,
                module: None,
                also_make: false,
            })
            .await;
        assert_eq!(result.status, MavenRunStatus::Success, "{result:#?}");

        for dump in [
            jenv_root.path().join("child-environment"),
            project.path().join("child-environment"),
        ] {
            let dump = fs::read_to_string(dump).unwrap();
            let has = |name: &str| dump.lines().any(|line| line == name);
            assert!(has("PATH"), "PATH is missing");
            assert_eq!(has("CARGO_MANIFEST_DIR"), inherited);
        }
    }
}

#[tokio::test]
async fn reports_jenv_resolution_failure_without_starting_maven() {
    let jenv_root = TempDir::new().unwrap();
    write_executable(&jenv_root.path().join("bin/jenv"), "#!/bin/sh\nexit 1\n");
    let marker = jenv_root.path().join("maven-started");
    let wrapper = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    let (project, mut config) = wrapper_project(&wrapper);
    fs::write(project.path().join(".java-version"), "missing\n").unwrap();
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("verify .java-version"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn reports_missing_jenv_without_starting_maven() {
    let jenv_root = TempDir::new().unwrap();
    let marker = jenv_root.path().join("maven-started");
    let wrapper = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    let (_project, mut config) = wrapper_project(&wrapper);
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("jenv executable is missing"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn rejects_a_jenv_home_without_executable_java() {
    let jenv_root = TempDir::new().unwrap();
    let invalid_java_home = jenv_root.path().join("invalid-java");
    fs::create_dir(&invalid_java_home).unwrap();
    write_executable(
        &jenv_root.path().join("bin/jenv"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' '{}'\n",
            invalid_java_home.display()
        ),
    );
    let marker = jenv_root.path().join("maven-started");
    let wrapper = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    let (_project, mut config) = wrapper_project(&wrapper);
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("executable bin/java"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn returns_structured_errors_for_unknown_modules() {
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: Some("../outside".to_owned()),
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("unknown reactor module"));
}

#[tokio::test]
async fn enforces_timeout_and_output_limits() {
    let (_root, mut timeout_config) = wrapper_project("#!/bin/sh\nsleep 5\n");
    timeout_config.timeout = Duration::from_millis(50);
    let timeout_runner = MavenRunner::discover(&timeout_config).unwrap();
    let timed_out = timeout_runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Verify,
            module: None,
            also_make: false,
        })
        .await;
    assert_eq!(
        timed_out.status,
        MavenRunStatus::Timeout,
        "unexpected Maven result: {timed_out:#?}"
    );
    assert!(timed_out.timed_out);

    let (_root, mut output_config) = wrapper_project(
        "#!/bin/sh\nprintf 'abcdefghijklmnopqr\\nstuvwxyz'\nprintf 'ABCDEFGHIJKLMNOPQR\\nSTUVWXYZ' >&2\nexit 1\n",
    );
    output_config.max_output_bytes = 8;
    let output_runner = MavenRunner::discover(&output_config).unwrap();
    let limited = output_runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;
    assert_eq!(limited.status, MavenRunStatus::BuildFailure);
    assert_eq!(limited.exit_code, Some(1));
    assert_eq!(limited.stdout.len(), 8);
    assert_eq!(limited.stderr.len(), 8);
    assert_eq!(limited.stdout, "stuvwxyz");
    assert_eq!(limited.stderr, "STUVWXYZ");
    assert!(limited.stdout_truncated);
    assert!(limited.stderr_truncated);
}

#[tokio::test]
async fn a_pipe_holder_outside_the_process_group_does_not_discard_the_captured_output() {
    let (root, config) = wrapper_project(
        "#!/bin/sh\necho to-stdout\necho to-stderr >&2\nsetsid sleep 30 &\nprintf '%s' \"$!\" > escaped.pid\nexit 3\n",
    );
    let runner = MavenRunner::discover(&config).unwrap();

    let result = runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    let escaped = std::fs::read_to_string(root.path().join("escaped.pid")).unwrap();
    let _ = nix::sys::signal::kill(Pid::from_raw(escaped.parse().unwrap()), Signal::SIGKILL);
    assert_eq!(result.status, MavenRunStatus::BuildFailure, "{result:#?}");
    assert_eq!(result.exit_code, Some(3));
    assert!(!result.timed_out);
    assert!(result.output_cut_short);
    assert_eq!(result.stdout, "to-stdout\n");
    assert_eq!(result.stderr, "to-stderr\n");
}

#[tokio::test]
async fn the_default_tail_of_a_successful_run_beyond_the_capture_limit_is_the_end_of_the_stream() {
    let (_root, mut config) = wrapper_project(
        "#!/bin/sh\nprintf 'abcdefghijklmnopqr\\nstuvwxyz'\nprintf 'ABCDEFGHIJKLMNOPQRSTUVWXYZ-fi\\nnal-line' >&2\nexit 0\n",
    );
    config.max_output_bytes = 8;
    let runner = MavenRunner::discover(&config).unwrap();
    let invocation = MavenInvocation {
        phase: LifecyclePhase::Compile,
        module: None,
        also_make: false,
    };

    let mut full = runner.run(&invocation).await;
    assert_eq!(full.status, MavenRunStatus::Success);
    assert_eq!(full.stdout, "abcdefgh", "the captured prefix");
    assert!(full.stdout_truncated && full.stderr_truncated);
    let mut tail = full.clone();
    full.apply_output(MavenOutputMode::Full);
    assert_eq!(full.stdout, "abcdefgh");

    tail.apply_output(MavenOutputMode::default());
    assert_eq!(tail.stdout, "stuvwxyz", "the end of the captured stream");
    assert_eq!(tail.stderr, "nal-line", "the end of the captured stream");
    assert!(tail.stdout_truncated && tail.stderr_truncated);
}

#[tokio::test]
async fn classifies_compile_and_verify_test_failures_from_real_child_processes() {
    let (_root, compile_config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\n' '[ERROR] COMPILATION ERROR' '[ERROR] src/Foo.java:[1,1] missing symbol' >&2\nexit 1\n",
    );
    let compile = MavenBuildResult::from_run(
        MavenRunner::discover(&compile_config)
            .unwrap()
            .run(&MavenInvocation {
                phase: LifecyclePhase::Compile,
                module: None,
                also_make: false,
            })
            .await,
    );
    assert_eq!(compile.outcome, MavenBuildOutcome::CompilationError);
    assert_eq!(compile.compiler_diagnostics.len(), 2);

    let (_root, verify_config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\n' '[ERROR] There are test failures' 'Tests run: 2, Failures: 1, Errors: 0' >&2\nexit 1\n",
    );
    let verify = MavenBuildResult::from_run(
        MavenRunner::discover(&verify_config)
            .unwrap()
            .run(&MavenInvocation {
                phase: LifecyclePhase::Verify,
                module: Some("core".to_owned()),
                also_make: true,
            })
            .await,
    );
    assert_eq!(verify.outcome, MavenBuildOutcome::TestFailure);
}

#[test]
fn explains_offline_artifact_resolution_without_misclassifying_other_runs() {
    let offline_failure = MavenBuildResult::from_run(MavenRunResult {
            status: MavenRunStatus::BuildFailure,
            exit_code: Some(1),
            duration_ms: 1,
            timed_out: false,
            output_cut_short: false,
            stdout: "[ERROR] Cannot access central in offline mode and the artifact org.example:demo:jar:1.0 has not been downloaded from it before."
                .to_owned(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            redaction_count: 0,
            stream_tails: StreamTails::default(),
        });
    let notice = offline_failure
        .policy_notice
        .expect("offline repository resolution should explain the server policy");
    assert!(notice.contains("MAVEN_EXECUTION_NETWORK=true"));
    assert!(notice.contains("intentional security policy"));
    assert!(notice.contains("not necessarily a project error"));

    let unrelated_failure = MavenBuildResult::from_run(MavenRunResult {
        status: MavenRunStatus::BuildFailure,
        exit_code: Some(1),
        duration_ms: 1,
        timed_out: false,
        output_cut_short: false,
        stdout: "[ERROR] Failed to execute goal: invalid configuration".to_owned(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        redaction_count: 0,
        stream_tails: StreamTails::default(),
    });
    assert_eq!(unrelated_failure.policy_notice, None);

    let successful_run = MavenBuildResult::from_run(MavenRunResult {
        status: MavenRunStatus::Success,
        exit_code: Some(0),
        duration_ms: 1,
        timed_out: false,
        output_cut_short: false,
        stdout: "Cannot access central in offline mode".to_owned(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        redaction_count: 0,
        stream_tails: StreamTails::default(),
    });
    assert_eq!(successful_run.policy_notice, None);
}

const JUPITER_TEST: &str = "org.junit.jupiter.api.Test";
const NESTED: &str = "org.junit.jupiter.api.Nested";

fn listed(runner: &MavenRunner, module: Option<&str>) -> (Vec<String>, TestClassSource) {
    let list = runner.test_classes(module, None, None).unwrap();
    assert!(!list.truncated);
    assert_eq!(list.skipped_entries, 0);
    (list.results, list.source)
}

#[test]
fn compiled_test_classes_list_nested_tests_and_leave_out_helpers() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let classes = root.path().join("core/target/test-classes");
    let method_test: &[&str] = &[JUPITER_TEST];
    // Sources of a compiled module are not listed on their own.
    write_source(root.path(), "core/src/test/java/org/example/StaleTest.java");
    for class in [
        TestClassFile {
            name: "org/example/Outer",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest$Inner",
            annotations: &[NESTED],
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest$Helper",
            ..Default::default()
        },
        // Jupiter does not run a nested class without `@Nested`.
        TestClassFile {
            name: "org/example/OuterTest$Static",
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest$Enclosed",
            method_annotations: &["org.junit.Test"],
            ..Default::default()
        },
        // A Kotlin test class is listed under its declared name, not under its file name.
        TestClassFile {
            name: "org/example/KotlinDeclaredTests",
            method_annotations: &["org.junit.jupiter.params.ParameterizedTest"],
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestNgTestCase",
            annotations: &["org.testng.annotations.Test"],
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestSuite",
            annotations: &["org.junit.runner.RunWith"],
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestData",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestFailure",
            super_name: "java/lang/RuntimeException",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/AbstractBaseTest",
            access_flags: ABSTRACT,
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/InheritingTest",
            super_name: "org/example/AbstractBaseTest",
            ..Default::default()
        },
        // An unknown superclass of a dependency is no evidence of a test.
        TestClassFile {
            name: "org/example/ExternalBaseTest",
            super_name: "org/library/LibraryTestCase",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestDatabaseContainer",
            super_name: "org/testcontainers/containers/GenericContainer",
            ..Default::default()
        },
        // JUnit 3 tests carry no annotation, also behind a reactor base class.
        TestClassFile {
            name: "org/example/LegacyBase",
            super_name: "junit/framework/TestCase",
            access_flags: ABSTRACT,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/LegacyTest",
            super_name: "org/example/LegacyBase",
            ..Default::default()
        },
        // The `@Nested` tests of a base class that does not match the includes are inherited.
        TestClassFile {
            name: "org/example/AbstractContract",
            access_flags: ABSTRACT,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/AbstractContract$WhenEmpty",
            annotations: &[NESTED],
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OrderTest",
            super_name: "org/example/AbstractContract",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/ScenarioSpec",
            method_annotations: method_test,
            ..Default::default()
        },
    ] {
        class.write(&classes);
    }
    // A base class in the main classes of another module holds no test.
    TestClassFile {
        name: "org/shared/Base",
        ..Default::default()
    }
    .write(&root.path().join("apps/web/target/classes"));
    TestClassFile {
        name: "org/example/SharedBaseTest",
        super_name: "org/shared/Base",
        ..Default::default()
    }
    .write(&classes);
    fs::write(classes.join("org/example/BrokenTest.class"), b"not a class").unwrap();

    let runner = MavenRunner::discover(&config).unwrap();

    assert_eq!(
        listed(&runner, None),
        (
            [
                "org.example.BrokenTest",
                "org.example.InheritingTest",
                "org.example.KotlinDeclaredTests",
                "org.example.LegacyTest",
                "org.example.OrderTest",
                "org.example.OuterTest",
                "org.example.OuterTest$Enclosed",
                "org.example.OuterTest$Inner",
                "org.example.TestNgTestCase",
                "org.example.TestSuite",
            ]
            .map(str::to_owned)
            .to_vec(),
            TestClassSource::Classes
        )
    );
}

#[test]
fn test_class_list_filters_by_module_query_and_limit() {
    let (root, mut config) = wrapper_project("#!/bin/sh\nexit 0\n");
    config.max_results = 3;
    for name in ["org/example/FirstTest", "org/example/SecondTest"] {
        TestClassFile {
            name,
            method_annotations: &[JUPITER_TEST],
            ..Default::default()
        }
        .write(&root.path().join("core/target/test-classes"));
    }
    write_source(
        root.path(),
        "apps/web/src/test/kotlin/org/example/WebTest.kt",
    );
    write_source(
        root.path(),
        "apps/web/src/test/java/org/example/PageTest.java",
    );
    write_source(root.path(), "src/test/java/org/example/RootTest.java");
    // A test-classes directory without classfiles does not count as compiled.
    write_source(root.path(), "apps/web/target/test-classes/fixture.txt");
    let runner = MavenRunner::discover(&config).unwrap();

    let all = runner.test_classes(None, None, None).unwrap();
    assert_eq!(
        all.results,
        [
            "org.example.FirstTest",
            "org.example.PageTest",
            "org.example.RootTest"
        ]
    );
    assert_eq!(all.source, TestClassSource::Mixed);
    assert!(all.truncated);
    // MAX_RESULTS caps a larger limit.
    let capped = runner.test_classes(None, None, Some(50)).unwrap();
    assert_eq!(capped, all);
    let one = runner.test_classes(None, None, Some(1)).unwrap();
    assert_eq!(one.results, ["org.example.FirstTest"]);
    assert!(one.truncated);

    let queried = runner.test_classes(None, Some("SECOND"), None).unwrap();
    assert_eq!(queried.results, ["org.example.SecondTest"]);
    assert!(!queried.truncated);

    assert_eq!(
        listed(&runner, Some("core")),
        (
            vec![
                "org.example.FirstTest".to_owned(),
                "org.example.SecondTest".to_owned()
            ],
            TestClassSource::Classes
        )
    );
    assert_eq!(
        listed(&runner, Some("apps/web")),
        (
            vec![
                "org.example.PageTest".to_owned(),
                "org.example.WebTest".to_owned()
            ],
            TestClassSource::Files
        )
    );
    // A module lists its own tests, not those of its child modules.
    assert_eq!(
        listed(&runner, Some("apps")),
        (Vec::new(), TestClassSource::Files)
    );
    let unknown = runner.test_classes(Some("missing"), None, None);
    assert!(
        unknown
            .unwrap_err()
            .to_string()
            .contains("unknown reactor module: missing")
    );
}

#[test]
fn unreadable_entries_are_skipped_and_counted() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    write_source(root.path(), "core/src/test/java/org/example/FooTest.java");
    let locked = root.path().join("core/src/test/java/locked");
    write_source(root.path(), "core/src/test/java/locked/LockedTest.java");
    let runner = MavenRunner::discover(&config).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged user reads the directory despite its mode.
    let denied = fs::read_dir(&locked).is_err();

    let list = runner.test_classes(None, None, None);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    let list = list.unwrap();
    assert_eq!(list.source, TestClassSource::Files);
    assert!(list.results.contains(&"org.example.FooTest".to_owned()));
    assert_eq!(list.skipped_entries, usize::from(denied));
}

#[test]
fn unreadable_directories_count_once_and_only_where_classes_may_be_missing() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    TestClassFile {
        name: "org/example/CompiledTest",
        method_annotations: &[JUPITER_TEST],
        ..Default::default()
    }
    .write(&root.path().join("core/target/test-classes"));
    let locked = [
        // Below compiled test classes.
        "core/target/test-classes/locked",
        // Hides whether the module has compiled test classes.
        "apps/web/target",
        // Holds no test class that would be listed.
        "unrelated",
        "core/src/test/java/locked",
    ]
    .map(|directory| root.path().join(directory));
    for directory in &locked {
        fs::create_dir_all(directory).unwrap();
    }
    let runner = MavenRunner::discover(&config).unwrap();
    let set_mode = |mode| {
        for directory in &locked {
            fs::set_permissions(directory, fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    set_mode(0o000);
    // A privileged user reads the directories despite their mode.
    let denied = fs::read_dir(&locked[0]).is_err();

    let list = runner.test_classes(None, None, None);
    set_mode(0o755);

    let list = list.unwrap();
    assert_eq!(list.results, ["org.example.CompiledTest"]);
    assert_eq!(list.skipped_entries, if denied { 2 } else { 0 });
}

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

#[tokio::test]
async fn resolves_effective_pom_into_structured_metadata() {
    let effective = r#"<project>
            <groupId>org.example</groupId><artifactId>demo</artifactId><version>1.0</version>
            <packaging>jar</packaging>
            <parent><groupId>org.parent</groupId><artifactId>parent</artifactId><version>2</version></parent>
            <properties><java.version>21</java.version></properties>
            <dependencyManagement><dependencies><dependency><groupId>org.libs</groupId><artifactId>managed</artifactId><version>9</version></dependency></dependencies></dependencyManagement>
            <dependencies><dependency><groupId>org.libs</groupId><artifactId>lib</artifactId><version>3</version><scope>runtime</scope><exclusions><exclusion><groupId>org.bad</groupId><artifactId>legacy</artifactId></exclusion></exclusions></dependency></dependencies>
            <build><plugins><plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-compiler-plugin</artifactId><version>4</version></plugin></plugins></build>
        </project>"#;
    let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in -Doutput=*) output=${{arg#-Doutput=}} ;; esac; done\nprintf '%s' '{}' > \"$output\"\n",
        effective.replace('\'', "'\\''")
    );
    let (_root, config) = wrapper_project(&script);
    let runner = MavenRunner::discover(&config).unwrap();

    let result = runner.effective_pom(None).await;
    assert_eq!(result.status, DiagnosticStatus::Available);
    assert_eq!(result.projects.len(), 1);
    assert_eq!(result.projects[0].coordinate.artifact_id, "demo");
    assert_eq!(result.projects[0].properties["java.version"], "21");
    assert_eq!(
        result.projects[0].dependencies[0].scope.as_deref(),
        Some("runtime")
    );
    assert_eq!(
        result.projects[0].dependencies[0].exclusions[0].artifact_id,
        "legacy"
    );
    assert_eq!(
        result.projects[0].dependency_management[0].artifact_id,
        "managed"
    );
    assert_eq!(
        result.projects[0].plugins[0].artifact_id,
        "maven-compiler-plugin"
    );
    assert!(
        !config
            .project_root
            .join("target/maven-mcp/effective-pom.xml")
            .exists()
    );
}

#[tokio::test]
async fn effective_pom_clears_stale_outputs_and_cleans_every_result() {
    for (body, expected) in [
        ("exit 1", DiagnosticStatus::Missing),
        (
            "printf '%s' '<project>' > \"$output\"; exit 1",
            DiagnosticStatus::Invalid,
        ),
        (
            "printf '%s' '<project><artifactId>fresh</artifactId></project>' > \"$output\"",
            DiagnosticStatus::Available,
        ),
    ] {
        let script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in -Doutput=*) output=${{arg#-Doutput=}} ;; esac; done\n{body}\n"
        );
        let (_root, config) = wrapper_project(&script);
        let output = config
            .project_root
            .join("target/maven-mcp/effective-pom.xml");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::write(&output, "<project><artifactId>stale</artifactId></project>").unwrap();
        let runner = MavenRunner::discover(&config).unwrap();
        let result = runner.effective_pom(None).await;
        assert_eq!(result.status, expected);
        if result.status == DiagnosticStatus::Available {
            assert_eq!(result.projects[0].coordinate.artifact_id, "fresh");
        }
        assert!(!output.exists(), "output survived {expected:?}");
        assert_eq!(runner.permit.available_permits(), 1);
    }
}

#[tokio::test]
async fn cancelling_effective_pom_removes_partial_output_and_releases_the_permit() {
    let (root, config) = wrapper_project(
        r#"#!/bin/sh
for arg in "$@"; do case "$arg" in -Doutput=*) output=${arg#-Doutput=} ;; esac; done
printf '%s' '<project>' > "$output"
touch started
while [ ! -e release ]; do sleep 0.01; done
"#,
    );
    let runner = MavenRunner::discover(&config).unwrap();
    let worker = runner.clone();
    let task = tokio::spawn(async move { worker.effective_pom(None).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(
        !root
            .path()
            .join("target/maven-mcp/effective-pom.xml")
            .exists()
    );
    assert_eq!(runner.permit.available_permits(), 1);
    write_executable(&root.path().join("mvnw"), "#!/bin/sh\necho recovered\n");
    let result = runner.run_arguments(&[]).await.unwrap();
    assert_eq!(result.status, MavenRunStatus::Success);
}

/// Moves the project to `outside` and leaves a symlink to it at its old path, so that every
/// file of the project is still there and only the resolved path differs.
fn replace_with_outward_symlink(project: &Path, outside: &Path) -> PathBuf {
    let moved = outside.join("project");
    fs::rename(project, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, project).unwrap();
    moved
}

#[tokio::test]
async fn a_project_replaced_by_a_symlink_while_waiting_for_the_permit_is_not_run() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    let (root, config) = wrapper_project("#!/bin/sh\n: > child-started\n");
    let outside = TempDir::new().unwrap();
    let runner = MavenRunner::discover(&config).unwrap();
    let permit = runner.permit.acquire().await.unwrap();
    let call = runner.run_arguments(&[]);
    tokio::pin!(call);
    assert!(matches!(
        call.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));
    let moved = replace_with_outward_symlink(root.path(), outside.path());
    drop(permit);

    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(result.status, MavenRunStatus::RunnerError, "{result:#?}");
    assert_eq!(result.stderr, UNTRUSTED_PROJECT);
    assert!(!moved.join("child-started").exists());
    assert_eq!(runner.permit.available_permits(), 1);
}

#[tokio::test]
async fn a_project_replaced_by_a_symlink_during_jenv_resolution_is_not_run() {
    let jenv_root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let java_home = jenv_root.path().join("jdks/selected");
    write_executable(&java_home.join("bin/java"), "#!/bin/sh\nexit 0\n");
    let (project, mut config) = wrapper_project("#!/bin/sh\n: > child-started\n");
    let moved = outside.path().join("project");
    write_executable(
        &jenv_root.path().join("bin/jenv"),
        &format!(
            "#!/bin/sh\nmv '{project}' '{moved}' && ln -s '{moved}' '{project}'\nprintf '%s\\n' '{java_home}'\n",
            project = project.path().canonicalize().unwrap().display(),
            moved = moved.display(),
            java_home = java_home.display(),
        ),
    );
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run_arguments(&[])
        .await
        .unwrap();

    assert_eq!(result.status, MavenRunStatus::RunnerError, "{result:#?}");
    assert_eq!(result.stderr, UNTRUSTED_PROJECT);
    assert!(moved.join("pom.xml").is_file(), "jenv moved the project");
    assert!(!moved.join("child-started").exists());
}

#[tokio::test]
async fn effective_pom_writes_nothing_into_a_project_replaced_while_it_waited() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    let (root, config) = wrapper_project("#!/bin/sh\n: > child-started\n");
    let outside = TempDir::new().unwrap();
    let runner = MavenRunner::discover(&config).unwrap();
    let permit = runner.permit.acquire().await.unwrap();
    let call = runner.effective_pom(None);
    tokio::pin!(call);
    assert!(matches!(
        call.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));
    assert!(!root.path().join("target").exists());
    let moved = replace_with_outward_symlink(root.path(), outside.path());
    drop(permit);

    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap();

    assert_eq!(result.status, DiagnosticStatus::Invalid);
    assert_eq!(result.build.run.status, MavenRunStatus::RunnerError);
    assert!(!moved.join("target").exists());
    assert!(!moved.join("child-started").exists());
}

#[tokio::test]
async fn effective_pom_creates_nothing_through_an_outward_target_symlink() {
    for link in ["target", "target/maven-mcp"] {
        let (root, config) = wrapper_project("#!/bin/sh\n: > child-started\n");
        let outside = TempDir::new().unwrap();
        let link = root.path().join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let runner = MavenRunner::discover(&config).unwrap();

        let result = runner.effective_pom(None).await;

        assert_eq!(result.status, DiagnosticStatus::Invalid, "{link:?}");
        assert_eq!(
            result.error.as_deref(),
            Some("effective POM output escaped project root")
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(!root.path().join("child-started").exists());
    }
}

#[tokio::test]
async fn a_symlinked_wrapper_is_started_by_its_canonical_path() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let target = root.path().join("scripts/mvnw");
    write_executable(&target, "#!/bin/sh\nprintf '%s' \"$0\" > started-as\n");
    fs::remove_file(root.path().join("mvnw")).unwrap();
    std::os::unix::fs::symlink(&target, root.path().join("mvnw")).unwrap();

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run_arguments(&[])
        .await
        .unwrap();

    assert_eq!(result.status, MavenRunStatus::Success, "{result:#?}");
    assert_eq!(
        fs::read_to_string(root.path().join("started-as")).unwrap(),
        target.canonicalize().unwrap().to_str().unwrap()
    );
}

#[test]
fn a_trusted_root_replaced_by_an_outward_symlink_is_refused_without_describing_it() {
    let (root, _config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let outside = TempDir::new().unwrap();
    let trusted = root.path().canonicalize().unwrap();
    assert_eq!(recheck_project_root(trusted.clone()).unwrap(), trusted);

    let moved = replace_with_outward_symlink(&trusted, outside.path());
    let without_pom = outside.path().join("empty");
    fs::create_dir(&without_pom).unwrap();
    let file = outside.path().join("file");
    fs::write(&file, "").unwrap();

    for target in [moved, without_pom, file] {
        fs::remove_file(&trusted).unwrap();
        std::os::unix::fs::symlink(&target, &trusted).unwrap();

        let error = recheck_project_root(trusted.clone()).unwrap_err();

        assert_eq!(error.to_string(), UNTRUSTED_PROJECT, "{target:?}");
    }
}

#[tokio::test]
async fn a_project_replaced_while_a_busy_wrapper_is_retried_is_not_run() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    let (root, config) = wrapper_project("#!/bin/sh\n: > child-started\n");
    let outside = TempDir::new().unwrap();
    let runner = MavenRunner::discover(&config).unwrap();
    // An open write descriptor makes starting the wrapper fail with ETXTBSY.
    let writer = fs::OpenOptions::new()
        .write(true)
        .open(root.path().join("mvnw"))
        .unwrap();
    let call = runner.run_arguments(&[]);
    tokio::pin!(call);
    // The first attempt failed and the call waits to retry. This runtime has one thread, so
    // the retry cannot run before the project is replaced.
    assert!(matches!(
        call.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));
    let moved = replace_with_outward_symlink(root.path(), outside.path());
    drop(writer);

    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(result.status, MavenRunStatus::RunnerError, "{result:#?}");
    assert_eq!(result.stderr, UNTRUSTED_PROJECT);
    assert!(!moved.join("child-started").exists());
}

const OUTSIDE_POM: &str = "<project><artifactId>outside</artifactId></project>";

/// The shell commands that replace `path` of a project with a symlink to `target`.
fn replace_script(path: &Path, target: &Path) -> String {
    format!(
        "rm -rf '{path}' && ln -s '{target}' '{path}'",
        path = path.display(),
        target = target.display()
    )
}

#[tokio::test]
async fn effective_pom_leaves_an_outside_output_alone_when_replaced_during_jenv_resolution() {
    // The replaced project path, its new target and the outside file that it then leads to.
    for (replaced, target, sentinel, message) in [
        (
            "",
            "project",
            "project/target/maven-mcp/effective-pom.xml",
            UNTRUSTED_PROJECT,
        ),
        (
            "target",
            "target",
            "target/maven-mcp/effective-pom.xml",
            "effective POM output escaped project root",
        ),
        (
            "target/maven-mcp/effective-pom.xml",
            "effective-pom.xml",
            "effective-pom.xml",
            "effective POM output escaped project root",
        ),
    ] {
        let jenv_root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let java_home = jenv_root.path().join("jdks/selected");
        write_executable(&java_home.join("bin/java"), "#!/bin/sh\nexit 0\n");
        let marker = outside.path().join("child-started");
        let (project, mut config) = wrapper_project(&format!(
            "#!/bin/sh\n: > '{}'\nfor arg in \"$@\"; do case \"$arg\" in -Doutput=*) printf changed > \"${{arg#-Doutput=}}\" ;; esac; done\n",
            marker.display()
        ));
        let sentinel = outside.path().join(sentinel);
        fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
        fs::write(&sentinel, OUTSIDE_POM).unwrap();
        let replaced = project.path().canonicalize().unwrap().join(replaced);
        // Joining an empty path would leave a trailing separator, which `ln` cannot create.
        let replaced: PathBuf = replaced.components().collect();
        write_executable(
            &jenv_root.path().join("bin/jenv"),
            &format!(
                "#!/bin/sh\n{}\nprintf '%s\\n' '{}'\n",
                replace_script(&replaced, &outside.path().join(target)),
                java_home.display(),
            ),
        );
        config.java_environment = JavaEnvironment::Jenv {
            root: jenv_root.path().to_owned(),
        };

        let result = MavenRunner::discover(&config)
            .unwrap()
            .effective_pom(None)
            .await;

        assert!(replaced.is_symlink(), "jenv replaced {replaced:?}");
        assert_eq!(result.build.run.status, MavenRunStatus::RunnerError);
        assert_eq!(result.build.run.stderr, message, "{replaced:?}");
        assert_eq!(result.status, DiagnosticStatus::Missing);
        assert!(result.projects.is_empty(), "{replaced:?}");
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), OUTSIDE_POM);
        assert!(!marker.exists(), "{replaced:?}");
    }
}

#[tokio::test]
async fn effective_pom_neither_reads_nor_deletes_an_output_replaced_during_the_run() {
    let outside = TempDir::new().unwrap();
    let sentinel = outside.path().join("maven-mcp/effective-pom.xml");
    fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
    fs::write(&sentinel, OUTSIDE_POM).unwrap();
    let (project, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let target = project.path().canonicalize().unwrap().join("target");
    write_executable(
        &project.path().join("mvnw"),
        &format!("#!/bin/sh\n{}\n", replace_script(&target, outside.path())),
    );

    let result = MavenRunner::discover(&config)
        .unwrap()
        .effective_pom(None)
        .await;

    assert_eq!(result.build.run.status, MavenRunStatus::Success);
    assert_eq!(result.status, DiagnosticStatus::Invalid);
    assert_eq!(
        result.error.as_deref(),
        Some("effective POM output escaped project root")
    );
    assert!(result.projects.is_empty());
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), OUTSIDE_POM);
}

#[tokio::test]
async fn parses_dependency_tree_and_normalizes_classpath_coordinates() {
    // Captured with Apache Maven 3.9.9 and maven-dependency-plugin 3.8.1:
    // mvn -s settings.xml -B -ntp -Dmaven.repo.local=<fixture-repository>
    //   org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree -DoutputType=text
    // settings.xml is <settings/>; the fixture repository contains synthetic JARs/POMs.
    // Expected nodes below are handwritten from the captured output. The ignored
    // tests/real_maven_smoke.rs regenerates the capture with the pinned Maven.
    let tree_script = format!(
        "#!/bin/sh\ncat <<'TREE'\n{}TREE\n",
        include_str!("../fixtures/dependency_tree.txt")
    );
    let (_root, config) = wrapper_project(&tree_script);
    let runner = MavenRunner::discover(&config).unwrap();
    let tree = runner
        .dependency_tree(None, Some(DependencyScope::Runtime), Some("org.libs:*"))
        .await;
    assert_eq!(tree.dependencies.len(), 4);
    assert_eq!(
        tree.dependencies
            .iter()
            .map(|node| (node.coordinate.as_str(), node.scope.as_deref(), node.depth))
            .collect::<Vec<_>>(),
        vec![
            ("org.libs:helper:2.0", Some("compile"), 1),
            ("org.example:lib:1.2.3", Some("compile"), 1),
            ("org.libs:transitive:2.0", Some("runtime"), 2),
            ("org.libs:native:3.0:linux", Some("runtime"), 1),
        ]
    );
    assert!(!tree.incomplete);

    let repository = config.execution_repository.as_ref().unwrap();
    let classpath_script = format!(
        "#!/bin/sh\nprintf 'Dependencies classpath:\\n\\nDependencies classpath:\\n{}/org/libs/first/2.0/first-2.0.jar:{}/org/libs/native/3.0/native-3.0-linux.jar\\nDependencies classpath:\\n\\n'\n",
        repository.display(),
        repository.display()
    );
    write_executable(&config.project_root.join("mvnw"), &classpath_script);
    let classpath_runner = MavenRunner::discover(&config).unwrap();
    let classpath = classpath_runner
        .build_classpath(None, ClasspathKind::Test)
        .await;
    assert_eq!(
        classpath.artifacts,
        vec!["org.libs:first:2.0", "org.libs:native:3.0:linux"],
        "unexpected Maven result: {:#?}",
        classpath.build.run
    );
    assert!(!classpath.incomplete);
    assert!(
        !classpath
            .build
            .run
            .stdout
            .contains(repository.to_string_lossy().as_ref())
    );
}

#[test]
fn dependency_tree_rejects_roots_missing_scopes_and_coordinate_shaped_noise() {
    // Adversarial additions to the Maven 3.9.9 / dependency-plugin 3.8.1 capture.
    let output = format!(
        "{}{}",
        include_str!("../fixtures/dependency_tree.txt"),
        r"[INFO] cache:entry:state:ready:retry
[INFO] cache:entry:state:classifier:ready:retry
[INFO] root:project:jar:1.0:compile
[INFO] +- cache:entry:state:ready:retry
[INFO] +- cache:entry:state:classifier:ready:retry
[INFO] +- org.example:missing:jar:1.0
[INFO] +- org.example:missing:jar:linux:1.0
[INFO] +- org.example:missing:jar:linux:extra:1.0
[INFO] diagnostic +- org.example:noise:jar:1.0:compile
[ERROR] +- org.example:noise:jar:1.0:compile
[INFO] +- :empty:jar:1.0:compile
[INFO] +- org.example::jar:1.0:compile
[INFO] +- org.example:empty::1.0:compile
[INFO] +- org.example:empty:jar::compile
[INFO] +- org.example:empty:jar::1.0:compile
[INFO] +- org.example:empty:jar:1.0:
"
    );
    let nodes = parse_dependency_tree(&output);
    assert_eq!(nodes.len(), 4);
    assert_eq!(
        nodes
            .iter()
            .map(|node| (node.coordinate.as_str(), node.scope.as_deref(), node.depth))
            .collect::<Vec<_>>(),
        vec![
            ("org.libs:helper:2.0", Some("compile"), 1),
            ("org.example:lib:1.2.3", Some("compile"), 1),
            ("org.libs:transitive:2.0", Some("runtime"), 2),
            ("org.libs:native:3.0:linux", Some("runtime"), 1),
        ]
    );
    assert_eq!(parse_dependency_tree(&output), nodes);
    for scope in ["compile", "provided", "runtime", "test", "system", "import"] {
        let nodes = parse_dependency_tree(&format!("[INFO] \\- org.example:lib:jar:1.2.3:{scope}"));
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].coordinate, "org.example:lib:1.2.3");
        assert_eq!(nodes[0].scope.as_deref(), Some(scope));
        assert_eq!(nodes[0].depth, 1);
    }
}

#[tokio::test]
async fn dependency_diagnostics_preserve_transitive_depth_and_report_failures_and_truncation() {
    // Synthetic failure/truncation variant of the captured Maven 3.9.9 / plugin 3.8.1 format.
    let script = "#!/bin/sh\nprintf '[INFO] +- org.libs:first:jar:1:compile\\n[INFO] |  \\- org.libs:transitive:jar:2:runtime\\n[ERROR] dependency resolution failed with a deliberately long diagnostic line\\n'\nexit 1\n";
    let (_root, mut config) = wrapper_project(script);
    config.max_output_bytes = 110;
    let runner = MavenRunner::discover(&config).unwrap();
    let tree = runner
        .dependency_tree(Some("core"), Some(DependencyScope::Runtime), None)
        .await;
    assert!(
        tree.incomplete,
        "unexpected Maven result: {:#?}",
        tree.build.run
    );
    assert_eq!(tree.build.outcome, MavenBuildOutcome::BuildFailure);
    assert_eq!(tree.dependencies[0].depth, 1);
    assert!(tree.dependencies.iter().any(|node| node.depth >= 2));

    let missing = runner.effective_pom(Some("core")).await;
    assert_eq!(missing.status, DiagnosticStatus::Missing);
    assert_eq!(missing.build.outcome, MavenBuildOutcome::BuildFailure);
}

#[test]
fn explains_conflicts_management_duplicates_exclusions_and_multiple_module_paths() {
    // Synthetic, not a Maven capture: hand-written `-Dverbose` annotations; the header uses
    // the older `maven-dependency-plugin:3.8.1:tree` form instead of Maven 3.9's
    // `dependency:3.8.1:tree`. The expectations below are written by hand.
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let project = MavenRunner::discover(&config).unwrap().project().clone();
    let output = r#"
[INFO] --- maven-dependency-plugin:3.8.1:tree (default-cli) @ core ---
[INFO] org.example:core:jar:1.0
[INFO] +- org.direct:lib:jar:3.0:compile
[INFO] |  +- org.shared:thing:jar:2.0:compile
[INFO] |  \- (org.shared:thing:jar:1.0:compile - omitted for conflict with 2.0)
[INFO] +- org.managed:item:jar:5.0:compile (version managed from 4.0)
[INFO] +- org.dupe:item:jar:1.0:compile
[INFO] |  \- (org.dupe:item:jar:1.0:compile - omitted for duplicate)
[INFO] \- org.legacy:old:jar:1.0:compile (excluded by declared exclusion)
[INFO] --- maven-dependency-plugin:3.8.1:tree (default-cli) @ web ---
[INFO] org.example:web:war:1.0
[INFO] \- org.web:bridge:jar:1.0:runtime
[INFO]    \- org.shared:thing:jar:2.0:runtime
"#;

    let parsed = parse_dependency_resolution(output, &project);
    assert!(!parsed.malformed);
    let shared = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.shared:thing:jar")
        .unwrap();
    assert_eq!(shared.selected_version.as_deref(), Some("2.0"));
    assert_eq!(shared.requested_versions, vec!["1.0", "2.0"]);
    assert_eq!(shared.paths.len(), 3);
    assert_eq!(shared.paths[0].module, "core");
    assert_eq!(shared.paths[0].nodes.len(), 3);
    assert_eq!(shared.paths[2].module, "apps/web");
    assert!(
        shared
            .selection_reasons
            .contains(&DependencySelectionReason::NearestDefinition)
    );
    assert_eq!(
        shared.paths[1].status,
        DependencyPathStatus::ConflictOmitted
    );

    let managed = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.managed:item:jar")
        .unwrap();
    assert_eq!(managed.selected_version.as_deref(), Some("5.0"));
    assert_eq!(managed.requested_versions, vec!["4.0"]);
    assert!(
        managed
            .selection_reasons
            .contains(&DependencySelectionReason::DependencyManagement)
    );
    let duplicate = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.dupe:item:jar")
        .unwrap();
    assert!(
        duplicate
            .paths
            .iter()
            .any(|path| path.status == DependencyPathStatus::DuplicateOmitted)
    );
    let excluded = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.legacy:old:jar")
        .unwrap();
    assert_eq!(excluded.paths[0].status, DependencyPathStatus::Excluded);
    assert!(excluded.paths[0].annotations[0].contains("declared exclusion"));
}

#[tokio::test]
async fn dependency_explanation_uses_owned_verbose_arguments_and_rust_filtering() {
    let script = r#"#!/bin/sh
printf '%s\n' "$@"
printf '%s\n' '[INFO] org.example:core:jar:1.0' '[INFO] +- org.keep:first:jar:2.0:compile' '[INFO] \- org.skip:second:jar:3.0:runtime'
"#;
    let (_root, config) = wrapper_project(script);
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .explain_dependency_resolution(
            Some("core"),
            Some(DependencyScope::Runtime),
            Some("org.keep:*"),
        )
        .await;

    assert_eq!(
        result.status,
        DependencyResolutionStatus::Available,
        "unexpected Maven result: {:#?}",
        result.build.run
    );
    assert_eq!(result.explanations.len(), 1);
    assert_eq!(result.explanations[0].artifact, "org.keep:first:jar");
    assert!(result.build.run.stdout.contains("-Dverbose"));
    assert!(result.build.run.stdout.contains("-Dscope=runtime"));
    assert!(!result.build.run.stdout.contains("-Dincludes="));
}

#[tokio::test]
async fn classpath_kinds_pass_the_dependency_plugin_include_scope_user_property() {
    let (_root, config) = wrapper_project("#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
    let runner = MavenRunner::discover(&config).unwrap();
    for (kind, expected) in [
        (ClasspathKind::Build, "-DincludeScope=compile"),
        (ClasspathKind::Test, "-DincludeScope=test"),
    ] {
        let classpath = runner.build_classpath(None, kind).await;
        let arguments = classpath.build.run.stdout.lines().collect::<Vec<_>>();
        let goal = arguments
            .iter()
            .position(|argument| *argument == "dependency:build-classpath")
            .unwrap_or_else(|| panic!("missing goal in {arguments:?}"));
        assert_eq!(arguments.get(goal + 1), Some(&expected), "{arguments:?}");
        assert!(
            !arguments
                .iter()
                .any(|argument| argument.contains("includeScope") && *argument != expected),
            "{arguments:?}"
        );
    }
}

#[tokio::test]
async fn dependency_explanation_reports_empty_failure_truncation_and_invalid_output() {
    let (_root, empty_config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let empty = MavenRunner::discover(&empty_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(empty.status, DependencyResolutionStatus::Empty);

    let (_root, failure_config) = wrapper_project(
        "#!/bin/sh\nprintf '[ERROR] Could not resolve dependencies\\n' >&2\nexit 1\n",
    );
    let failure = MavenRunner::discover(&failure_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(failure.status, DependencyResolutionStatus::ResolutionFailed);
    assert_eq!(failure.build.outcome, MavenBuildOutcome::BuildFailure);

    let (_root, mut truncated_config) = wrapper_project(
        "#!/bin/sh\nprintf '[INFO] org.example:core:jar:1.0\\n[INFO] +- org.libs:first:jar:2.0:compile\\n[INFO] deliberately long trailing output\\n'\n",
    );
    truncated_config.max_output_bytes = 85;
    let truncated = MavenRunner::discover(&truncated_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(truncated.status, DependencyResolutionStatus::Incomplete);
    assert!(truncated.incomplete);
    assert!(!truncated.explanations.is_empty());

    let (_root, invalid_config) = wrapper_project(
        "#!/bin/sh\nprintf '[INFO] org.example:core:jar:1.0\\n[INFO] +- definitely-not-a-coordinate\\n'\n",
    );
    let invalid = MavenRunner::discover(&invalid_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(invalid.status, DependencyResolutionStatus::Invalid);
    assert!(invalid.incomplete);
    assert!(invalid.error.is_some());

    let unsafe_filter = MavenRunner::discover(&empty_config)
        .unwrap()
        .explain_dependency_resolution(None, None, Some("g:a;touch"))
        .await;
    assert_eq!(unsafe_filter.status, DependencyResolutionStatus::Invalid);
    assert_eq!(unsafe_filter.build.outcome, MavenBuildOutcome::RunnerError);
}

#[test]
fn reads_multimodule_jacoco_coverage_and_ranks_gaps() {
    // Synthetic minimal JaCoCo XML with only the counters the parser reads.
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let core_report = root.path().join("core/target/site/jacoco/jacoco.xml");
    let web_report = root.path().join("apps/web/target/site/jacoco/jacoco.xml");
    fs::create_dir_all(core_report.parent().unwrap()).unwrap();
    fs::create_dir_all(web_report.parent().unwrap()).unwrap();
    fs::write(
            &core_report,
            r#"<report><package name="org/example"><class name="org/example/Weak"><counter type="INSTRUCTION" missed="90" covered="10"/><counter type="LINE" missed="9" covered="1"/></class></package><counter type="INSTRUCTION" missed="90" covered="10"/><counter type="BRANCH" missed="4" covered="1"/><counter type="LINE" missed="9" covered="1"/><counter type="METHOD" missed="2" covered="1"/><counter type="CLASS" missed="1" covered="1"/></report>"#,
        )
        .unwrap();
    fs::write(
            &web_report,
            r#"<report><package name="org/example"><class name="org/example/Strong"><counter type="INSTRUCTION" missed="1" covered="9"/><counter type="LINE" missed="1" covered="9"/></class></package><counter type="INSTRUCTION" missed="1" covered="9"/><counter type="LINE" missed="1" covered="9"/></report>"#,
        )
        .unwrap();
    let runner = MavenRunner::discover(&config).unwrap();

    let summary = runner.jacoco_coverage();
    assert_eq!(summary.status, CoverageStatus::Available);
    assert_eq!(summary.reports.len(), 2);
    assert!(summary.missing_modules.is_empty());
    assert_eq!(summary.project_metrics.lines.as_ref().unwrap().covered, 10);
    let core = summary
        .reports
        .iter()
        .find(|report| report.module == "core")
        .unwrap();
    let web = summary
        .reports
        .iter()
        .find(|report| report.module == "apps/web")
        .unwrap();
    assert_eq!(core.metrics.branches.as_ref().unwrap().covered, 1);
    assert!(web.metrics.branches.is_none());

    let gaps = runner.jacoco_coverage_gaps(Some(1));
    assert_eq!(gaps.status, CoverageStatus::Available);
    assert_eq!(gaps.gaps.len(), 1);
    assert_eq!(gaps.gaps[0].class_name, "org.example.Weak");
    assert!(gaps.gaps[0].branch.is_none());
    assert!(gaps.incomplete);
}

#[test]
fn reports_missing_stale_and_invalid_jacoco_data_explicitly() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let missing = runner.jacoco_coverage();
    assert_eq!(missing.status, CoverageStatus::Missing);
    assert_eq!(missing.missing_modules, vec!["apps/web", "core"]);

    let report = root.path().join("core/target/site/jacoco/jacoco.xml");
    fs::create_dir_all(report.parent().unwrap()).unwrap();
    fs::write(
        &report,
        r#"<report><counter type="LINE" missed="1" covered="1"/></report>"#,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let class = root.path().join("core/target/classes/Foo.class");
    fs::create_dir_all(class.parent().unwrap()).unwrap();
    fs::write(class, b"compiled later").unwrap();
    let stale = runner.jacoco_coverage();
    assert_eq!(stale.status, CoverageStatus::Stale);
    assert_eq!(stale.missing_modules, vec!["apps/web"]);

    fs::write(&report, "<report><broken></report>").unwrap();
    let invalid = runner.jacoco_coverage();
    assert_eq!(invalid.status, CoverageStatus::Invalid);
    assert!(invalid.error.unwrap().contains("invalid JaCoCo XML"));
}

#[test]
fn invalid_effective_pom_and_coordinate_filters_are_rejected() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("effective.xml");
    fs::write(&path, "<project><broken></project>").unwrap();
    assert!(parse_effective_pom(&path).is_err());
    assert!(validate_coordinate_filter("g:a:*").is_ok());
    assert!(validate_coordinate_filter("g:a;touch /tmp/x").is_err());
}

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

#[test]
fn effective_pom_root_is_detected_from_xml_events() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("effective.xml");
    let module = |artifact: &str| {
        format!(
            "<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version></project>"
        )
    };
    let multi = format!(
        "<?xml version=\"1.0\"?>\n<!-- generated -->\n  <projects xmlns=\"http://maven.apache.org/POM/4.0.0\">{}{}</projects>",
        module("a"),
        module("b")
    );
    fs::write(&path, multi).unwrap();
    let ids: Vec<_> = parse_effective_pom(&path)
        .unwrap()
        .into_iter()
        .map(|project| project.coordinate.artifact_id)
        .collect();
    assert_eq!(ids, ["a", "b"]);

    let single = format!(
        "<?xml version=\"1.0\"?><!-- c -->{}",
        module("solo").replace(
            "<project>",
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">"
        )
    );
    fs::write(&path, single).unwrap();
    assert_eq!(parse_effective_pom(&path).unwrap().len(), 1);

    for bad in [
        "<?xml version=\"1.0\"?><other/>",
        "<!-- only comment -->",
        "<projects><project><artifactId>a</artifactId>",
        "<project/><other>",
        "<project><artifactId>a</artifactId></project><other>",
        "<projects><project><artifactId>a</artifactId></project></projects><project/>",
        "<project/>",
        "<project><artifactId> </artifactId></project>",
        "text<project><artifactId>a</artifactId></project>",
        "<project><artifactId>a</artifactId></project>text",
        "<project><artifactId>a</artifactId></project><![CDATA[text]]>",
        "<project><artifactId>a</artifactId></project>&amp;",
    ] {
        fs::write(&path, bad).unwrap();
        assert!(parse_effective_pom(&path).is_err(), "{bad}");
    }
}

#[test]
fn rediscovery_rereads_the_reactor_and_keeps_the_last_focused_test_state() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let before = runner.fingerprint_paths();
    write_pom(&root.path().join("extra/pom.xml"), "extra", "jar", &[]);
    write_pom(
        &root.path().join("pom.xml"),
        "root",
        "pom",
        &["core", "apps", "extra"],
    );

    let refreshed = runner
        .rediscover(
            &MavenExecutionConfig {
                trusted_project_directories: Vec::new(),
                maven_executable: config.maven_executable.clone(),
                execution_repository: config.execution_repository.clone(),
                timeout: config.timeout,
                max_output_bytes: config.max_output_bytes,
                max_results: config.max_results,
                network_enabled: config.network_enabled,
                allow_arbitrary_execution: config.allow_arbitrary_execution,
                java_environment: config.java_environment.clone(),
                child_environment: config.child_environment.clone(),
            },
            Arc::new(Semaphore::new(1)),
        )
        .unwrap();

    assert!(
        refreshed
            .project()
            .modules
            .iter()
            .any(|module| module.selector == "extra")
    );
    assert!(Arc::ptr_eq(
        &runner.last_test_result,
        &refreshed.last_test_result
    ));
    let after = refreshed.fingerprint_paths();
    assert!(!before.contains(&refreshed.root.join("extra/pom.xml")));
    assert!(after.contains(&refreshed.root.join("extra/pom.xml")));
    for expected in [
        "pom.xml",
        "mvnw",
        ".mvn/wrapper/maven-wrapper.properties",
        "apps/web/pom.xml",
    ] {
        assert!(after.contains(&refreshed.root.join(expected)), "{expected}");
    }
}

const SECRET_MARKER: &str = "synthetic-secret-marker";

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

fn run_with_output(status: MavenRunStatus, stdout: &str, stderr: &str) -> MavenRunResult {
    MavenRunResult {
        status,
        exit_code: Some(0),
        duration_ms: 1,
        timed_out: false,
        output_cut_short: false,
        stdout_truncated: false,
        stderr_truncated: false,
        redaction_count: 0,
        stream_tails: StreamTails::default(),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

#[test]
fn the_default_output_keeps_the_whole_lines_at_the_end_of_a_successful_run() {
    let long = format!("start\n{}end", "őőő\n".repeat(MAVEN_OUTPUT_TAIL_BYTES));
    let mut run = run_with_output(MavenRunStatus::Success, &long, "short");

    run.apply_output(MavenOutputMode::default());

    assert!(run.stdout.len() <= MAVEN_OUTPUT_TAIL_BYTES);
    assert!(run.stdout.len() > MAVEN_OUTPUT_TAIL_BYTES - "őőő\n".len());
    assert!(run.stdout.starts_with("őőő\n"), "starts a line");
    assert!(run.stdout.ends_with("end"));
    assert!(long.ends_with(&run.stdout));
    assert!(run.stdout_truncated, "a shortened stream is reported");
    assert_eq!(run.stderr, "short");
    assert!(!run.stderr_truncated);
}

#[test]
fn failures_keep_the_full_bounded_output_unless_none_is_requested() {
    let long = "x".repeat(MAVEN_OUTPUT_TAIL_BYTES * 3);
    for status in [
        MavenRunStatus::BuildFailure,
        MavenRunStatus::Timeout,
        MavenRunStatus::RunnerError,
    ] {
        let mut tail = run_with_output(status.clone(), &long, &long);
        tail.apply_output(MavenOutputMode::Tail);
        assert_eq!(tail.stdout, long);
        assert_eq!(tail.stderr, long);
        assert!(!tail.stdout_truncated && !tail.stderr_truncated);

        let mut none = run_with_output(status, &long, &long);
        none.apply_output(MavenOutputMode::Omit);
        assert!(none.stdout.is_empty() && none.stderr.is_empty());
        assert!(none.stdout_truncated && none.stderr_truncated);
    }
}

#[test]
fn full_keeps_everything_and_none_leaves_empty_streams_accurate() {
    let long = "x".repeat(MAVEN_OUTPUT_TAIL_BYTES * 2);
    let mut full = run_with_output(MavenRunStatus::Success, &long, &long);
    full.apply_output(MavenOutputMode::Full);
    assert_eq!(full.stdout, long);
    assert!(!full.stdout_truncated);

    let mut none = run_with_output(MavenRunStatus::Success, &long, "");
    none.apply_output(MavenOutputMode::Omit);
    assert!(none.stdout.is_empty());
    assert!(none.stdout_truncated);
    assert!(!none.stderr_truncated, "an empty stream lost nothing");
}

#[test]
fn an_already_truncated_stream_stays_truncated_after_the_selector() {
    let mut run = run_with_output(MavenRunStatus::Success, "short", "");
    run.stdout_truncated = true;

    run.apply_output(MavenOutputMode::Tail);

    assert!(run.stdout_truncated);
}

#[test]
fn the_selector_keeps_the_classification_derived_from_the_full_output() {
    let stdout = format!(
        "[ERROR] Foo.java:[1,1] COMPILATION ERROR{}",
        "x".repeat(10_000)
    );
    let mut build =
        MavenBuildResult::from_run(run_with_output(MavenRunStatus::BuildFailure, &stdout, ""));
    let outcome = build.outcome.clone();
    let diagnostics = build.compiler_diagnostics.clone();

    build.apply_output(MavenOutputMode::Omit);

    assert_eq!(build.outcome, outcome);
    assert_eq!(build.compiler_diagnostics, diagnostics);
    assert!(build.run.stdout.is_empty());
}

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

fn recorded_arguments(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("arguments"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn lifecycle(phase: LifecyclePhase) -> MavenInvocation {
    MavenInvocation {
        phase,
        module: None,
        also_make: false,
    }
}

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

fn write_source(root: &Path, relative: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "").unwrap();
}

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

// Captured with Apache Maven 3.9.9 from a copy of tests/fixtures/real_maven, with temporary
// paths replaced by /work and stack frame lines removed: a `compile` of a source that calls a
// missing method (the colored one with -Dstyle.color=always), a `test` run with ten failing
// tests, and a colored `-pl core dependency:tree dependency:build-classpath`.
const COMPILER_ERROR: &str = include_str!("../fixtures/maven_output/compiler_error.txt");
const COLORED_COMPILER_ERROR: &str =
    include_str!("../fixtures/maven_output/colored_compiler_error.txt");
const COLORED_TREE_AND_CLASSPATH: &str =
    include_str!("../fixtures/maven_output/colored_dependency_tree_classpath.txt");
const TEN_TEST_FAILURES: &str = include_str!("../fixtures/maven_output/ten_test_failures.txt");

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

/// A wrapper that runs `body` with a `write <artifactId> <classpath>` function, which logs the
/// goal as Maven does and writes the file that the output file property names for the module.
fn classpath_writing_wrapper(body: &str) -> String {
    format!(
        r#"#!/bin/sh
for argument in "$@"; do
  case "$argument" in -Dmdep.outputFile=*) template=${{argument#-Dmdep.outputFile=}} ;; esac
done
prefix=${{template%'${{project.groupId}}-${{project.artifactId}}.txt'}}
goal() {{ echo "[INFO] --- dependency:3.8.1:build-classpath (default-cli) @ $1 ---"; }}
write() {{ goal "$1"; printf '%s' "$2" > "${{prefix}}org.example-$1.txt"; }}
{body}
"#
    )
}

async fn classpath_of(body: &str) -> (TempDir, MavenClasspathPaths) {
    let (root, config) = wrapper_project(&classpath_writing_wrapper(body));
    let classpath = MavenRunner::discover(&config)
        .unwrap()
        .build_classpath_paths(None, ClasspathKind::Test)
        .await;
    (root, classpath)
}

fn classpath_files(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root.join("target/maven-mcp"))
        .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn a_classpath_larger_than_the_output_limit_is_read_from_the_module_files() {
    // 40 modules with 250 JARs each are far more than the 4096 bytes of captured stdout.
    let (root, classpath) = classpath_of(
        r#"repository="$PWD/execution-repository"
jars=
i=0
while [ $i -lt 250 ]; do
  jars="$jars${jars:+:}$repository/org/big/lib$i/1.0/lib$i-1.0.jar"
  i=$((i + 1))
done
module=0
while [ $module -lt 40 ]; do
  write "module$module" "$jars"
  module=$((module + 1))
done"#,
    )
    .await;

    assert_eq!(classpath.build.outcome, MavenBuildOutcome::Success);
    assert!(!classpath.build.run.stdout_truncated);
    assert!(!classpath.incomplete && !classpath.paths_incomplete);
    assert_eq!(classpath.paths.len(), 250);
    assert_eq!(classpath.artifacts.len(), 250);
    assert!(
        classpath
            .artifacts
            .contains(&"org.big:lib249:1.0".to_owned())
    );
    assert_eq!(classpath_files(root.path()), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn a_missing_or_unreadable_classpath_file_makes_the_classpath_incomplete() {
    const JAR: &str = "$PWD/execution-repository/org/libs/a/1/a-1.jar";
    for (case, body, incomplete) in [
        (
            "complete",
            format!("write core \"{JAR}\"; write web ''"),
            false,
        ),
        (
            "skipped module",
            format!("write core \"{JAR}\"; goal web; echo '[INFO] Skipping plugin execution'"),
            false,
        ),
        (
            "missing file",
            format!("write core \"{JAR}\"; goal web"),
            true,
        ),
        (
            "linked file",
            format!(
                "write core \"{JAR}\"; goal web; ln -s \"$PWD/pom.xml\" \"${{prefix}}org.example-web.txt\""
            ),
            true,
        ),
        (
            "no text",
            format!("write core \"{JAR}\"; write web \"$(printf '\\377')\""),
            true,
        ),
        ("relative entry", "write core lib/a.jar".to_owned(), true),
        ("nothing written", "goal core".to_owned(), true),
        // Such as with `-q`: nothing tells how many modules ran the goal.
        (
            "no goal lines",
            format!("printf '%s' \"{JAR}\" > \"${{prefix}}org.example-core.txt\""),
            true,
        ),
    ] {
        let (root, classpath) = classpath_of(&body).await;
        assert_eq!(classpath.paths_incomplete, incomplete, "{case}");
        assert_eq!(classpath.incomplete, incomplete, "{case}");
        assert_eq!(
            classpath_files(root.path()),
            Vec::<PathBuf>::new(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn classpath_runs_read_and_delete_only_their_own_files() {
    let (root, config) = wrapper_project(&classpath_writing_wrapper("write core ''"));
    // Such as the file of a run that another server process has in progress.
    let other = root
        .path()
        .join("target/maven-mcp/classpath-1-1-org.example-web.txt");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, "/elsewhere/other.jar").unwrap();

    let classpath = MavenRunner::discover(&config)
        .unwrap()
        .build_classpath_paths(None, ClasspathKind::Test)
        .await;

    assert!(!classpath.paths_incomplete);
    assert!(classpath.paths.is_empty());
    assert_eq!(
        classpath_files(root.path()),
        [other.canonicalize().unwrap()]
    );
}

#[tokio::test]
async fn an_unwritable_classpath_directory_leaves_the_classpath_on_stdout() {
    let (root, config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > arguments\nprintf '%s\\n' 'Dependencies classpath:' /repository/a.jar\n",
    );
    let directory = root.path().join("target/maven-mcp");
    fs::create_dir_all(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    // A privileged user writes into the directory despite its mode.
    let denied = fs::File::create_new(directory.join("writable")).is_err();

    let classpath = MavenRunner::discover(&config)
        .unwrap()
        .build_classpath_paths(None, ClasspathKind::Test)
        .await;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!classpath.paths_incomplete);
    assert_eq!(classpath.paths, [PathBuf::from("/repository/a.jar")]);
    let names_output_file = recorded_arguments(root.path())
        .iter()
        .any(|argument| argument.starts_with("-Dmdep.outputFile="));
    assert_eq!(names_output_file, !denied);
}

#[tokio::test]
async fn classpath_files_are_never_used_outside_the_project() {
    // `target` leads outside before the run: nothing is written there and stdout is read.
    let outside = TempDir::new().unwrap();
    let (root, config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > arguments\nprintf '%s\\n' 'Dependencies classpath:' /repository/a.jar\n",
    );
    std::os::unix::fs::symlink(outside.path(), root.path().join("target")).unwrap();
    let classpath = MavenRunner::discover(&config)
        .unwrap()
        .build_classpath_paths(None, ClasspathKind::Test)
        .await;
    assert!(!classpath.paths_incomplete);
    assert_eq!(classpath.paths, [PathBuf::from("/repository/a.jar")]);
    assert!(
        !recorded_arguments(root.path())
            .iter()
            .any(|argument| argument.starts_with("-Dmdep.outputFile="))
    );
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);

    // `target` is replaced during the run: the outside files are neither read nor deleted.
    let outside = TempDir::new().unwrap();
    let body = format!(
        "write core /repository/a.jar\ncp -r target/maven-mcp '{0}/'\nrm -rf target\nln -s '{0}' target",
        outside.path().display()
    );
    let (_root, classpath) = classpath_of(&body).await;
    assert_eq!(classpath.build.run.status, MavenRunStatus::Success);
    assert!(classpath.paths_incomplete);
    assert!(classpath.paths.is_empty());
    assert_eq!(
        fs::read_dir(outside.path().join("maven-mcp"))
            .unwrap()
            .count(),
        1
    );
}
