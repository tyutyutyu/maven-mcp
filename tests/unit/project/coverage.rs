//! JaCoCo coverage reports.

use super::*;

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
