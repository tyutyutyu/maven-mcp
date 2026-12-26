use std::fs;

use tempfile::TempDir;

use super::*;

#[path = "../support/annotated_class.rs"]
mod annotated_class;

use annotated_class::{ABSTRACT, TestClassFile};

#[path = "project/classpath_files.rs"]
mod classpath_files;
#[path = "project/console_output.rs"]
mod console_output;
#[path = "project/containment.rs"]
mod containment;
#[path = "project/coverage.rs"]
mod coverage;
#[path = "project/dependencies.rs"]
mod dependencies;
#[path = "project/effective_pom.rs"]
mod effective_pom;
#[path = "project/failure_details.rs"]
mod failure_details;
#[path = "project/focused_tests.rs"]
mod focused_tests;
#[path = "project/lifecycle_reports.rs"]
mod lifecycle_reports;
#[path = "project/output_selector.rs"]
mod output_selector;
#[path = "project/redaction.rs"]
mod redaction;
#[path = "project/reports.rs"]
mod reports;
#[path = "project/runner.rs"]
mod runner;
#[path = "project/test_classes.rs"]
mod test_classes;

/// Reactor sources that hold no file, for tests that only read reports.
fn no_sources() -> ReactorSources<'static> {
    ReactorSources::new(Path::new("/nonexistent"), [])
}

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

const SECRET_MARKER: &str = "synthetic-secret-marker";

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

fn write_source(root: &Path, relative: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "").unwrap();
}
