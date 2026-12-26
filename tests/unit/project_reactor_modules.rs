use std::{fs, os::unix::fs::symlink, time::Duration};

use tempfile::TempDir;

use super::*;
use crate::{
    config::{ChildEnvironment, JavaEnvironment, MavenExecutionConfig},
    project::{FocusedTestInvocation, MavenRunner, TestKind},
};

/// A temporary directory with the project root `app` and room for modules next to it.
struct Workspace {
    directory: TempDir,
}

impl Workspace {
    fn new() -> Self {
        Self {
            directory: TempDir::new().unwrap(),
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        let workspace = self.directory.path().canonicalize().unwrap();
        workspace.join(relative)
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// A POM named `artifact_id`; `body` holds its `<modules>` and `<profiles>`.
    fn pom(&self, relative: &str, artifact_id: &str, body: &str) {
        self.write(
            relative,
            &format!(
                "<project><groupId>org.example</groupId><artifactId>{artifact_id}</artifactId><version>1</version>{body}</project>"
            ),
        );
    }

    /// The reactor of `app`, with the whole workspace as a trusted directory when `trusted`.
    fn discover(&self, trusted: bool) -> Reactor {
        let trusted = trusted.then(|| self.path(""));
        discover_project(&self.path("app"), false, trusted.as_slice()).unwrap()
    }
}

fn modules(names: &[&str]) -> String {
    let modules = names
        .iter()
        .map(|name| format!("<module>{name}</module>"))
        .collect::<String>();
    format!("<modules>{modules}</modules>")
}

fn profile(id: &str, names: &[&str]) -> String {
    format!("<profile><id>{id}</id>{}</profile>", modules(names))
}

fn selectors(reactor: &Reactor) -> Vec<(&str, &str, Option<&str>)> {
    let modules = reactor.project.modules.iter();
    modules
        .map(|module| {
            (
                module.selector.as_str(),
                module.artifact_id.as_str(),
                module.profile.as_deref(),
            )
        })
        .collect()
}

fn skipped(reactor: &Reactor) -> Vec<(&str, SkippedModuleReason)> {
    let skipped = reactor.project.skipped_modules.iter();
    skipped
        .map(|module| (module.path.as_str(), module.reason))
        .collect()
}

#[test]
fn a_module_outside_the_root_is_discovered_inside_a_trusted_directory() {
    let workspace = Workspace::new();
    workspace.pom("app/pom.xml", "app", &modules(&["../shared", "core"]));
    workspace.pom("app/core/pom.xml", "core", "");
    workspace.pom(
        "shared/pom.xml",
        "shared",
        &modules(&["child", "../app/core"]),
    );
    workspace.pom("shared/child/pom.xml", "child", "");

    let reactor = workspace.discover(true);

    assert_eq!(
        selectors(&reactor),
        [
            ("../shared", "shared", None),
            ("../shared/child", "child", None),
            ("core", "core", None),
        ]
    );
    assert!(skipped(&reactor).is_empty());
    // A module reached twice keeps one selector, which every aggregator lists.
    assert_eq!(
        reactor.project.modules[0].modules,
        ["../shared/child", "core"]
    );
    assert_eq!(
        reactor.locations["../shared"].directory,
        workspace.path("shared")
    );
    assert!(reactor.coordinates.contains_key("org.example:child"));
}

#[test]
fn a_module_outside_every_trusted_directory_is_skipped_without_being_looked_at() {
    let workspace = Workspace::new();
    workspace.pom("app/pom.xml", "app", &modules(&["../shared", "../absent"]));
    workspace.write("shared/pom.xml", "not a POM");

    let reactor = workspace.discover(false);

    assert!(reactor.project.modules.is_empty());
    assert_eq!(
        skipped(&reactor),
        [
            ("../absent", SkippedModuleReason::OutsideTrustedDirectory),
            ("../shared", SkippedModuleReason::OutsideTrustedDirectory),
        ]
    );
    assert!(reactor.missing_paths.is_empty());
}

#[test]
fn links_that_leave_the_trusted_directories_are_skipped_whether_their_target_exists() {
    let workspace = Workspace::new();
    let elsewhere = Workspace::new();
    elsewhere.pom("module/pom.xml", "elsewhere", "");
    workspace.pom(
        "app/pom.xml",
        "app",
        &modules(&["linked", "dangling", "linked-pom"]),
    );
    fs::create_dir(workspace.path("app/linked-pom")).unwrap();
    symlink(elsewhere.path("module"), workspace.path("app/linked")).unwrap();
    symlink(elsewhere.path("absent"), workspace.path("app/dangling")).unwrap();
    symlink(
        elsewhere.path("module/pom.xml"),
        workspace.path("app/linked-pom/pom.xml"),
    )
    .unwrap();

    let reactor = workspace.discover(true);

    assert!(reactor.project.modules.is_empty());
    assert_eq!(
        skipped(&reactor),
        [
            ("dangling", SkippedModuleReason::OutsideTrustedDirectory),
            ("linked", SkippedModuleReason::OutsideTrustedDirectory),
            ("linked-pom", SkippedModuleReason::OutsideTrustedDirectory),
        ]
    );
}

#[test]
fn a_module_may_name_its_pom_file() {
    let workspace = Workspace::new();
    workspace.pom(
        "app/pom.xml",
        "app",
        &modules(&["sub/pom-x.xml", "sub", "pom-y.xml"]),
    );
    workspace.pom("app/sub/pom-x.xml", "x", &modules(&["nested"]));
    workspace.pom("app/sub/pom.xml", "sub", "");
    workspace.pom("app/sub/nested/pom.xml", "nested", "");
    workspace.pom("app/pom-y.xml", "y", "");

    let reactor = workspace.discover(false);

    assert_eq!(
        selectors(&reactor),
        [
            ("pom-y.xml", "y", None),
            ("sub", "sub", None),
            ("sub/nested", "nested", None),
            ("sub/pom-x.xml", "x", None),
        ]
    );
    assert_eq!(
        reactor.locations["sub/pom-x.xml"].layout_path(),
        workspace.path("app/sub/pom-x.xml")
    );
    assert_eq!(
        reactor.locations["sub"].layout_path(),
        workspace.path("app/sub")
    );
}

#[test]
fn missing_modules_are_skipped_and_the_others_are_modelled() {
    let workspace = Workspace::new();
    workspace.pom(
        "app/pom.xml",
        "app",
        &modules(&[
            "absent",
            "empty",
            "absent.xml",
            "a-file",
            "core",
            "./absent",
        ]),
    );
    workspace.pom("app/core/pom.xml", "core", "");
    workspace.write("app/a-file", "");
    fs::create_dir(workspace.path("app/empty")).unwrap();

    let reactor = workspace.discover(false);

    assert_eq!(selectors(&reactor), [("core", "core", None)]);
    let missing = SkippedModuleReason::Missing;
    assert_eq!(
        skipped(&reactor),
        [
            ("a-file", missing),
            ("absent", missing),
            ("absent.xml", missing),
            ("empty", missing),
        ]
    );
    assert_eq!(
        reactor.missing_paths,
        [
            "app/a-file",
            "app/absent/pom.xml",
            "app/absent.xml",
            "app/empty/pom.xml",
        ]
        .map(|path| workspace.path(path))
    );
}

#[test]
fn profile_modules_carry_the_profile_that_declares_them() {
    let workspace = Workspace::new();
    let profiles = format!(
        "<profiles>{}{}<profile>{}</profile></profiles>",
        profile("it", &["integration", "core", "generated"]),
        profile("again", &["integration"]),
        modules(&["unnamed"]),
    );
    workspace.pom(
        "app/pom.xml",
        "app",
        &format!("{}{profiles}", modules(&["apps"])),
    );
    let nested = format!("<profiles>{}</profiles>", profile("inner", &["extra"]));
    workspace.pom("app/apps/pom.xml", "apps", &nested);
    workspace.pom("app/apps/extra/pom.xml", "extra", "");
    // `core` is declared by the profile only after `integration` declared it unconditionally.
    workspace.pom(
        "app/integration/pom.xml",
        "integration",
        &modules(&["child", "../core"]),
    );
    workspace.pom("app/integration/child/pom.xml", "child", "");
    workspace.pom("app/core/pom.xml", "core", "");
    workspace.pom("app/unnamed/pom.xml", "unnamed", "");

    let reactor = workspace.discover(false);

    assert_eq!(
        selectors(&reactor),
        [
            ("apps", "apps", None),
            ("apps/extra", "extra", Some("inner")),
            ("core", "core", Some("it")),
            ("integration", "integration", Some("it")),
            ("integration/child", "child", Some("it")),
            ("unnamed", "unnamed", Some("default")),
        ]
    );
    assert_eq!(
        skipped(&reactor),
        [("generated", SkippedModuleReason::Missing)]
    );
}

#[test]
fn a_module_that_needs_no_profile_has_none_even_when_a_profile_names_it_first() {
    let workspace = Workspace::new();
    let profiles = format!("<profiles>{}</profiles>", profile("p", &["core"]));
    workspace.pom(
        "app/pom.xml",
        "app",
        &format!("{profiles}{}", modules(&["apps"])),
    );
    workspace.pom("app/apps/pom.xml", "apps", &modules(&["../core"]));
    workspace.pom("app/core/pom.xml", "core", "");

    let reactor = workspace.discover(false);

    assert_eq!(
        selectors(&reactor),
        [("apps", "apps", None), ("core", "core", None)]
    );
}

#[test]
fn an_absolute_module_value_is_read_from_the_module_directory_as_maven_does() {
    let workspace = Workspace::new();
    workspace.pom("app/pom.xml", "app", &modules(&["/core", "..\\app\\web"]));
    workspace.pom("app/core/pom.xml", "core", "");
    workspace.pom("app/web/pom.xml", "web", "");

    let reactor = workspace.discover(false);

    assert_eq!(
        selectors(&reactor),
        [("core", "core", None), ("web", "web", None)]
    );
}

#[test]
fn many_declarations_of_a_long_profile_id_stay_within_the_limits() {
    let workspace = Workspace::new();
    workspace.pom("app/core/pom.xml", "core", "");
    let declare = |id: &str, count: usize| {
        let profiles = format!("<profiles>{}</profiles>", profile(id, &vec!["core"; count]));
        workspace.pom("app/pom.xml", "app", &profiles);
        discover_project(&workspace.path("app"), false, &[])
    };
    let longest = "p".repeat(MAX_PROFILE_ID_BYTES);

    let reactor = declare(&longest, MAX_PENDING_MODULES).unwrap();
    assert_eq!(
        selectors(&reactor),
        [("core", "core", Some(longest.as_str()))]
    );

    let error = declare(&longest, MAX_PENDING_MODULES + 1).unwrap_err();
    assert!(error.to_string().contains("pending modules"), "{error:#}");
    // Copied for every declaration, this id would take about ten gigabytes.
    let error = declare(&"p".repeat(1 << 20), 10_000).unwrap_err();
    assert!(error.to_string().contains("profile id"), "{error:#}");
}

#[test]
fn an_unparsable_module_pom_still_fails_discovery() {
    let workspace = Workspace::new();
    workspace.pom("app/pom.xml", "app", &modules(&["core"]));
    workspace.write("app/core/pom.xml", "<project><modules></project>");

    let error = discover_project(&workspace.path("app"), false, &[]).unwrap_err();

    assert!(format!("{error:#}").contains("core"), "{error:#}");
}

/// A runner of `app` whose trusted directory is the whole workspace and whose wrapper is
/// `script`.
fn runner(workspace: &Workspace, script: &str) -> MavenRunner {
    workspace.write("app/.mvn/wrapper/maven.zip", "");
    workspace.write(
        "app/.mvn/wrapper/maven-wrapper.properties",
        &format!(
            "distributionUrl=file://{}",
            workspace.path("app/.mvn/wrapper/maven.zip").display()
        ),
    );
    // Written by another process: an inherited write descriptor would fail with ETXTBSY.
    workspace.write("app/mvnw.staged", script);
    let installed = std::process::Command::new("install")
        .args(["-m", "0755"])
        .arg(workspace.path("app/mvnw.staged"))
        .arg(workspace.path("app/mvnw"))
        .status()
        .unwrap();
    assert!(installed.success());
    let config = MavenExecutionConfig {
        trusted_project_directories: vec![workspace.path("")],
        maven_executable: None,
        execution_repository: None,
        timeout: Duration::from_secs(10),
        max_output_bytes: 65_536,
        max_results: 100,
        network_enabled: false,
        allow_arbitrary_execution: false,
        java_environment: JavaEnvironment::Inherit,
        child_environment: ChildEnvironment::default(),
    };
    MavenRunner::discover_canonical(workspace.path("app"), &config).unwrap()
}

#[tokio::test]
async fn a_module_outside_the_root_is_run_listed_reported_and_redacted() {
    let workspace = Workspace::new();
    workspace.pom("app/pom.xml", "app", &modules(&["../shared"]));
    workspace.pom("shared/pom.xml", "shared", "");
    workspace.write("shared/src/test/java/org/example/SharedTest.java", "");
    workspace.write("shared/src/main/java/org/example/Shared.java", "");
    let shared = workspace.path("shared");
    let report = r#"<testsuite tests="1" failures="1"><testcase classname="org.example.SharedTest" name="runs"><failure type="java.lang.AssertionError" message="boom">java.lang.AssertionError: boom
	at org.example.Shared.run(Shared.java:3)</failure></testcase></testsuite>"#;
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\"\nprintf 'at %s\\n' '{shared}/src' >&2\nmkdir -p '{shared}/target/surefire-reports'\nprintf '%s' '{report}' > '{shared}/target/surefire-reports/TEST-org.example.SharedTest.xml'\nexit 1\n",
        shared = shared.display()
    );
    let runner = runner(&workspace, &script);

    let listed = runner.test_classes(None, None, None).unwrap();
    assert_eq!(listed.results, ["org.example.SharedTest"]);
    let selected = runner.test_classes(Some("../shared"), None, None).unwrap();
    assert_eq!(selected.results, ["org.example.SharedTest"]);

    let result = runner
        .run_focused_test(&FocusedTestInvocation {
            test_class: "org.example.SharedTest".to_owned(),
            test_method: None,
            module: Some("../shared".to_owned()),
            also_make: false,
            kind: TestKind::Unit,
        })
        .await;

    assert!(result.build.run.stdout.contains("--projects\n../shared\n"));
    assert_eq!(result.build.run.stderr, "at <PROJECT_ROOT>/../shared/src\n");
    let location = result.failures[0].location.as_ref().unwrap();
    assert_eq!(result.failures[0].module.as_deref(), Some("../shared"));
    assert_eq!(
        location.file,
        "../shared/src/main/java/org/example/Shared.java"
    );

    let coverage = runner.jacoco_coverage();
    assert_eq!(coverage.missing_modules, [".", "../shared"]);
}

#[test]
fn a_module_directory_replaced_by_a_link_is_no_longer_read() {
    let workspace = Workspace::new();
    let elsewhere = Workspace::new();
    elsewhere.write("module/src/test/java/org/example/EscapeTest.java", "");
    workspace.pom("app/pom.xml", "app", &modules(&["../shared"]));
    workspace.pom("shared/pom.xml", "shared", "");
    let runner = runner(&workspace, "#!/bin/sh\nexit 0\n");
    fs::remove_dir_all(workspace.path("shared")).unwrap();
    symlink(elsewhere.path("module"), workspace.path("shared")).unwrap();

    let listed = runner.test_classes(Some("../shared"), None, None);

    assert!(listed.is_err(), "{listed:?}");
    assert_eq!(runner.report_modules().len(), 1);
}

#[test]
fn a_missing_module_pom_is_fingerprinted_and_an_unbuilt_profile_module_has_no_coverage() {
    let workspace = Workspace::new();
    let profiles = format!("<profiles>{}</profiles>", profile("it", &["integration"]));
    workspace.pom(
        "app/pom.xml",
        "app",
        &format!(
            "<packaging>pom</packaging>{}{profiles}",
            modules(&["generated"])
        ),
    );
    workspace.pom("app/integration/pom.xml", "integration", "");
    let runner = runner(&workspace, "#!/bin/sh\nexit 0\n");

    let fingerprint = runner.fingerprint_paths();
    assert!(fingerprint.contains(&workspace.path("app/generated/pom.xml")));
    assert!(fingerprint.contains(&workspace.path("app/integration/pom.xml")));
    let reactor_poms = runner.reactor_poms();
    assert!(!reactor_poms.contains(&workspace.path("app/generated/pom.xml")));
    assert!(runner.jacoco_coverage().missing_modules.is_empty());

    workspace.write("app/integration/target/built", "");
    assert_eq!(runner.jacoco_coverage().missing_modules, ["integration"]);
}
