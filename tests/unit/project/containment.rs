//! Projects, wrappers and outputs replaced by symbolic links.

use super::*;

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
