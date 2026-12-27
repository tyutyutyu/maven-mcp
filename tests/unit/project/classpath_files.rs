//! The per-module classpath files of one run.

use super::*;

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
async fn index_classpath_runs_write_nothing_into_the_project() {
    let (root, config) = wrapper_project(&classpath_writing_wrapper(
        "printf '%s\\n' \"$template\" >> templates\nwrite core /repository/a.jar",
    ));
    let runner = MavenRunner::discover(&config).unwrap();

    for classpath in [
        runner.build_index_classpath_paths().await,
        runner.build_unbuilt_reactor_classpath_paths().await,
    ] {
        assert!(!classpath.paths_incomplete);
        assert_eq!(classpath.paths, [PathBuf::from("/repository/a.jar")]);
    }

    assert!(!root.path().join("target").exists());
    let project = root.path().canonicalize().unwrap();
    let templates = fs::read_to_string(root.path().join("templates")).unwrap();
    let directories = templates
        .lines()
        .map(|template| Path::new(template).parent().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(directories.len(), 2, "{templates}");
    assert_ne!(directories[0], directories[1]);
    for directory in directories {
        assert!(!directory.starts_with(&project), "{directory:?}");
        assert!(!directory.exists(), "{directory:?}");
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
