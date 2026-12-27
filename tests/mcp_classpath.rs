//! Classpath resolution and the scope of the project index over STDIO: local repository
//! layouts, reactor modules and outputs, and classpath failures.

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{
    Client, arguments, assert_no_secret_or_host_path, call, call_error, structured,
};
use support::project::{
    LONG_MAVEN, assert_contains_all, class_list, class_names, controlled_project, names,
    project_client, repository_jar, run_maven_with,
};

#[tokio::test]
async fn class_search_finds_project_classpath_classes_without_repository_leaks() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let classes = call(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "Foo" }),
    )
    .await?;
    assert_eq!(classes["results"][0]["class_name"], "org.example.Foo");
    assert_eq!(
        classes["results"][0]["jar"]["coordinate"],
        "org.libs:helper:2.0"
    );
    let leaked = call(
        &client,
        "search_jars",
        json!({ "project_path": project_path, "query": "demo" }),
    )
    .await?;
    assert_eq!(leaked["results"], json!([]));

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn scoped_index_accepts_a_valid_classpath_when_maven_warns_on_stderr() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap();
    let wrapper = project_path.join("mvnw");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
printf '%s\n' '[WARNING] benign wrapper warning' >&2
printf '%s\n' 'Dependencies classpath:' "$PWD/execution-repository/org/libs/helper/2.0/helper-2.0.jar"
"#,
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;

    let client = server.connect().await?;
    let classes = structured(
        client
            .call_tool(
                CallToolRequestParams::new("search_classes").with_arguments(arguments(json!({
                    "project_path": project_path.display().to_string(),
                    "query": "Foo"
                }))),
            )
            .await?,
    );
    assert_eq!(classes["results"][0]["class_name"], "org.example.Foo");

    client.cancel().await?;
    Ok(())
}

/// Two copies of the fixture `helper` JAR below `root`, under different top-level groups so
/// that no group prefix is shared; returns the classpath entries Maven would print.
fn write_alternate_repository(project: &Path, root: &Path) -> Result<Vec<PathBuf>> {
    let helper = project.join("execution-repository/org/libs/helper/2.0/helper-2.0.jar");
    let entries = [
        root.join("org/libs/helper/2.0/helper-2.0.jar"),
        root.join("net/other/copy/1.0/copy-1.0.jar"),
    ];
    for entry in &entries {
        std::fs::create_dir_all(entry.parent().unwrap())?;
        std::fs::copy(&helper, entry)?;
    }
    Ok(entries.to_vec())
}

fn write_classpath_wrapper(project: &Path, entries: &[PathBuf]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let classpath = entries
        .iter()
        .map(|entry| entry.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    let wrapper = project.join("mvnw");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nprintf '%s\\n' 'Dependencies classpath:' '{classpath}'\n"),
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;
    Ok(())
}

async fn indexed_jar_coordinates(client: &Client, project: &Path) -> Result<BTreeSet<String>> {
    let classes = call(
        client,
        "search_classes",
        json!({ "project_path": project.display().to_string(), "query": "Foo" }),
    )
    .await?;
    Ok(classes["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["jar"]["coordinate"].as_str().unwrap().to_owned())
        .collect())
}

async fn assert_alternate_repository_indexes(
    root_below: &Path,
    link_to: Option<&str>,
) -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let base = project.join(root_below);
    let entries = match link_to {
        Some(target) => {
            let real = project.join(target);
            let entries = write_alternate_repository(project, &real)?;
            std::fs::create_dir_all(base.parent().unwrap())?;
            std::os::unix::fs::symlink(&real, &base)?;
            entries
                .iter()
                .map(|entry| base.join(entry.strip_prefix(&real).unwrap()))
                .collect()
        }
        None => write_alternate_repository(project, &base)?,
    };
    write_classpath_wrapper(project, &entries)?;

    let client = server.connect().await?;
    let coordinates = indexed_jar_coordinates(&client, project).await?;
    assert_eq!(
        coordinates,
        BTreeSet::from([
            "net.other:copy:1.0".to_owned(),
            "org.libs:helper:2.0".to_owned()
        ])
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn scoped_index_follows_a_symlinked_local_repository() -> Result<()> {
    assert_alternate_repository_indexes(Path::new("links/m2"), Some("store")).await
}

#[tokio::test]
async fn scoped_index_accepts_a_local_repository_not_named_repository() -> Result<()> {
    assert_alternate_repository_indexes(Path::new("m2repo"), None).await
}

#[tokio::test]
async fn scoped_index_ignores_a_repository_directory_above_the_local_repository() -> Result<()> {
    assert_alternate_repository_indexes(Path::new("repository/m2/repository"), None).await
}

#[tokio::test]
async fn scoped_index_fails_explicitly_when_the_classpath_mixes_two_local_repositories()
-> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let first = project.join("one/repository");
    let second = project.join("two/repository");
    let mut entries = write_alternate_repository(project, &first)?;
    entries.truncate(1);
    entries.extend(
        write_alternate_repository(project, &second)?
            .into_iter()
            .take(1),
    );
    write_classpath_wrapper(project, &entries)?;

    let client = server.connect().await?;
    let message = call_error(
        &client,
        "search_classes",
        json!({ "project_path": project.display().to_string(), "query": "Foo" }),
    )
    .await;
    assert_contains_all(
        &message,
        &[
            "-32603",
            "more than one local repository",
            "Category: mixed_repositories.",
            "Set MAVEN_EXECUTION_REPO_PATH",
        ],
    );
    assert_no_secret_or_host_path(&Value::String(message.clone()), project);
    assert_no_secret_or_host_path(&Value::String(message), &project.canonicalize()?);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn exact_artifact_lookups_work_when_reactor_classpath_fails() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap();
    let wrapper = project_path.join("mvnw");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nprintf '%s\\n' '[ERROR] missing reactor sibling'\nexit 1\n",
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;

    let client = server.connect().await?;
    let project_path_buf = project_path.to_path_buf();
    let project_path = project_path.display().to_string();
    let pom = structured(
        client
            .call_tool(
                CallToolRequestParams::new("get_artifact_pom").with_arguments(arguments(json!({
                    "project_path": project_path,
                    "coordinate": "org.libs:helper:2.0"
                }))),
            )
            .await?,
    );
    assert_eq!(pom["found"], true);
    assert_eq!(pom["descriptor"]["packaging"], "jar");

    let health = structured(
        client
            .call_tool(
                CallToolRequestParams::new("diagnose_artifact").with_arguments(arguments(json!({
                    "project_path": project_path,
                    "coordinate": "org.libs:helper:2.0"
                }))),
            )
            .await?,
    );
    assert_eq!(health["found"], true);
    assert!(
        health["files"]
            .as_array()
            .is_some_and(|files| !files.is_empty())
    );

    let missing = structured(
        client
            .call_tool(
                CallToolRequestParams::new("diagnose_artifact").with_arguments(arguments(json!({
                    "project_path": project_path,
                    "coordinate": "org.libs:absent:2.0"
                }))),
            )
            .await?,
    );
    assert_eq!(missing["found"], false);

    let missing_pom = structured(
        client
            .call_tool(
                CallToolRequestParams::new("get_artifact_pom").with_arguments(arguments(json!({
                    "project_path": project_path,
                    "coordinate": "org.libs:absent:2.0"
                }))),
            )
            .await?,
    );
    assert_eq!(missing_pom["found"], false);

    for tool in ["get_artifact_pom", "diagnose_artifact"] {
        client
            .call_tool(
                CallToolRequestParams::new(tool).with_arguments(arguments(json!({
                    "project_path": project_path,
                    "coordinate": "org.libs:../helper:2.0"
                }))),
            )
            .await
            .expect_err("invalid coordinate must be rejected");
    }

    let outside = tempfile::TempDir::new()?;
    let outside_marker = "outside-marker-secret";
    std::fs::create_dir_all(outside.path().join("demo/1.0"))?;
    std::fs::write(
        outside.path().join("demo/1.0/demo-1.0.pom"),
        format!("<project><description>{outside_marker}</description></project>"),
    )?;
    let absolute_group = outside.path().display().to_string().replace('/', ".");
    for tool in ["get_artifact_pom", "diagnose_artifact"] {
        for coordinate in [
            format!("{absolute_group}:demo:1.0"),
            ".org.libs:helper:2.0".to_owned(),
            "org.libs.:helper:2.0".to_owned(),
            "org..libs:helper:2.0".to_owned(),
            "org/libs:helper:2.0".to_owned(),
            "org\\libs:helper:2.0".to_owned(),
            "org.libs:helper:2.0:../sources".to_owned(),
        ] {
            let error = client
                .call_tool(
                    CallToolRequestParams::new(tool).with_arguments(arguments(json!({
                        "project_path": project_path,
                        "coordinate": coordinate
                    }))),
                )
                .await
                .expect_err("traversal coordinate must be rejected");
            let message = error.to_string();
            assert!(
                message.contains("exact groupId:artifactId:version"),
                "{message}"
            );
            assert!(!message.contains(outside_marker));
            assert!(!message.contains(outside.path().to_str().unwrap()));
        }
    }

    let repository = project_path_buf.join("execution-repository");
    std::os::unix::fs::symlink(outside.path(), repository.join("org/escape"))?;
    let linked_artifact = repository.join("org/libs/linked/1.0");
    std::fs::create_dir_all(&linked_artifact)?;
    std::os::unix::fs::symlink(
        outside.path().join("demo/1.0/demo-1.0.pom"),
        linked_artifact.join("linked-1.0.pom"),
    )?;
    for tool in ["get_artifact_pom", "diagnose_artifact"] {
        for coordinate in ["org.escape:demo:1.0", "org.escape:missing:1.0"] {
            let error = client
                .call_tool(
                    CallToolRequestParams::new(tool).with_arguments(arguments(json!({
                        "project_path": project_path,
                        "coordinate": coordinate
                    }))),
                )
                .await
                .expect_err("outward symlink must be rejected");
            let message = error.to_string();
            assert!(
                message.contains("outside the configured Maven repository"),
                "{message}"
            );
            assert!(!message.contains(outside_marker));
            assert!(!message.contains(outside.path().to_str().unwrap()));
        }
    }
    let error = client
        .call_tool(
            CallToolRequestParams::new("get_artifact_pom").with_arguments(arguments(json!({
                "project_path": project_path,
                "coordinate": "org.libs:linked:1.0"
            }))),
        )
        .await
        .expect_err("outward POM symlink must be rejected");
    assert!(!error.to_string().contains(outside_marker));
    let linked_health = structured(
        client
            .call_tool(
                CallToolRequestParams::new("diagnose_artifact").with_arguments(arguments(json!({
                    "project_path": project_path,
                    "coordinate": "org.libs:linked:1.0"
                }))),
            )
            .await?,
    );
    assert_eq!(linked_health["files"], json!([]));

    std::os::unix::fs::symlink(
        outside.path().join("missing"),
        repository.join("org/dangling"),
    )?;
    let dangling_artifact = repository.join("org/libs/dangling/1.0");
    std::fs::create_dir_all(&dangling_artifact)?;
    std::os::unix::fs::symlink(
        outside.path().join("demo/missing.pom"),
        dangling_artifact.join("dangling-1.0.pom"),
    )?;
    for (tool, coordinate) in [
        ("get_artifact_pom", "org.dangling:demo:1.0"),
        ("diagnose_artifact", "org.dangling:demo:1.0"),
        ("get_artifact_pom", "org.libs:dangling:1.0"),
    ] {
        let error = client
            .call_tool(
                CallToolRequestParams::new(tool).with_arguments(arguments(json!({
                    "project_path": project_path,
                    "coordinate": coordinate
                }))),
            )
            .await
            .expect_err("dangling outward symlink must be rejected");
        let message = error.to_string();
        assert!(
            message.contains("outside the configured Maven repository"),
            "{message}"
        );
        assert!(!message.contains(outside.path().to_str().unwrap()));
    }

    let untrusted_project = tempfile::TempDir::new()?;
    std::fs::write(untrusted_project.path().join("pom.xml"), "<project/>")?;
    for tool in ["get_artifact_pom", "diagnose_artifact"] {
        let error = client
            .call_tool(
                CallToolRequestParams::new(tool).with_arguments(arguments(json!({
                    "project_path": untrusted_project.path().display().to_string(),
                    "coordinate": "org.libs:helper:2.0"
                }))),
            )
            .await
            .expect_err("untrusted project must be rejected");
        assert!(
            error
                .to_string()
                .contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES")
        );
    }

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn scoped_index_aggregates_classpaths_from_later_reactor_modules() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap();
    let wrapper = project_path.join("mvnw");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
printf '%s\n' \
  '[INFO] Building empty-parent [pom]' \
  'Dependencies classpath:' \
  '' \
  '[INFO] Building dependency-bearing-module [jar]' \
  'Dependencies classpath:' \
  "$PWD/execution-repository/org/libs/helper/2.0/helper-2.0.jar" \
  '[INFO] Building empty-aggregator [pom]' \
  'Dependencies classpath:' \
  ''
"#,
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;

    let client = server.connect().await?;
    let versions = structured(
        client
            .call_tool(
                CallToolRequestParams::new("list_artifact_versions").with_arguments(arguments(
                    json!({
                        "project_path": project_path.display().to_string(),
                        "group_id": "org.libs",
                        "artifact_id": "helper"
                    }),
                )),
            )
            .await?,
    );
    assert_eq!(versions["org.libs:helper"], json!(["2.0"]));

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn scoped_index_reports_bounded_stdout_only_maven_failures() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap();
    let wrapper = project_path.join("mvnw");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
printf '%s\n' '[ERROR] Could not resolve sibling reactor artifact' '[ERROR] Install or package the required sibling modules first'
i=0
while [ "$i" -lt 100 ]; do
  printf '[ERROR] diagnostic-padding-%04d-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n' "$i"
  i=$((i + 1))
done
exit 1
"#,
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;

    let client = server.connect().await?;
    let error = client
        .call_tool(
            CallToolRequestParams::new("search_classes").with_arguments(arguments(json!({
                "project_path": project_path.display().to_string(),
                "query": "Foo"
            }))),
        )
        .await
        .expect_err("a failed Maven classpath build must be an MCP error");
    let message = error.to_string();
    assert!(
        message.contains("Could not resolve sibling reactor artifact"),
        "{message}"
    );
    assert!(message.contains("…\nCategory: maven_error. "), "{message}");
    assert!(message.chars().count() <= 2_500, "{message}");

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn scoped_index_reports_unknown_dependency_after_truncated_stdout() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap();
    std::fs::write(
        project_path.join("pom.xml"),
        r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.example</groupId>
  <artifactId>fixture-project</artifactId>
  <version>1.0</version>
  <dependencies>
    <dependency>
      <groupId>invalid.example</groupId>
      <artifactId>missing-library</artifactId>
      <version>99.0-does-not-exist</version>
    </dependency>
  </dependencies>
</project>"#,
    )?;
    let wrapper = project_path.join("mvnw");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
grep -q '<artifactId>missing-library</artifactId>' pom.xml || exit 90
i=0
while [ "$i" -lt 400 ]; do
  printf '[INFO] reactor-output-before-resolution-%04d-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n' "$i"
  i=$((i + 1))
done
printf '%s\n' \
  '[ERROR] Failed to execute goal on project fixture-project: Could not resolve dependencies' \
  '[ERROR] dependency: invalid.example:missing-library:jar:99.0-does-not-exist (compile)' \
  '[ERROR] Could not find artifact invalid.example:missing-library:jar:99.0-does-not-exist'
exit 1
"#,
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;

    let client = server.connect().await?;
    let error = client
        .call_tool(
            CallToolRequestParams::new("search_classes").with_arguments(arguments(json!({
                "project_path": project_path.display().to_string(),
                "query": "Foo"
            }))),
        )
        .await
        .expect_err("an unknown Maven dependency must prevent project indexing");
    let message = error.to_string();
    assert!(
        message.contains("invalid.example:missing-library:jar:99.0-does-not-exist"),
        "missing dependency diagnostic was lost: {message}"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn offline_resolution_failure_returns_a_policy_notice() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap();
    let wrapper = project_path.join("mvnw");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nprintf '%s\\n' '[ERROR] Cannot access central in offline mode and the artifact org.example:demo:jar:1.0 has not been downloaded from it before.'\nexit 1\n",
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;

    let client = server.connect().await?;
    let result = structured(
        client
            .call_tool(
                CallToolRequestParams::new("run_maven_lifecycle").with_arguments(arguments(
                    json!({
                        "project_path": project_path.display().to_string(),
                        "phase": "compile"
                    }),
                )),
            )
            .await?,
    );

    assert_eq!(result["outcome"], "build_failure");
    assert!(
        result["policy_notice"]
            .as_str()
            .is_some_and(|notice| notice.contains("MAVEN_EXECUTION_NETWORK=true"))
    );

    client.cancel().await?;
    Ok(())
}

/// Fails one index build with `script` as the Maven Wrapper and returns the MCP error text,
/// which must be a server-side error without host paths.
async fn classpath_failure(
    server: &TestServer,
    script: &str,
    limits: &[(&str, &str)],
) -> Result<String> {
    let project = server.project_path().unwrap();
    std::fs::write(project.join("mvnw"), script)?;
    let (client, _) = server.connect_with_limits(limits).await?;
    let message = call_error(
        &client,
        "search_classes",
        json!({ "project_path": project.display().to_string(), "query": "Foo" }),
    )
    .await;
    client.cancel().await?;
    assert!(message.contains("-32603"), "{message}");
    assert_no_secret_or_host_path(&Value::String(message.clone()), project);
    Ok(message)
}

#[tokio::test]
async fn offline_classpath_failure_names_the_network_setting_and_go_offline() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    for script in [
        "#!/bin/sh\nprintf '%s\\n' \"[ERROR] Cannot access central in offline mode and the artifact org.example:demo:jar:1.0 has not been downloaded from it before. $PWD\"\nexit 1\n",
        "#!/bin/sh\nprintf '%s\\n' \"[ERROR] No plugin found for prefix 'dependency' in the current project $PWD\"\nexit 1\n",
    ] {
        let message = classpath_failure(&server, script, &[]).await?;
        assert_contains_all(
            &message,
            &[
                "Category: offline_artifact_missing.",
                "MAVEN_EXECUTION_NETWORK=true",
                "dependency:go-offline",
            ],
        );
    }
    Ok(())
}

/// A reactor whose module `app` depends on its sibling `core`.
fn write_sibling_reactor(project: &Path, version: &str) -> Result<()> {
    std::fs::write(
        project.join("pom.xml"),
        format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>{version}</version><packaging>pom</packaging><modules><module>app</module><module>core</module></modules></project>"
        ),
    )?;
    for module in ["app", "core"] {
        std::fs::create_dir_all(project.join(module))?;
        std::fs::write(
            project.join(module).join("pom.xml"),
            format!(
                "<project><parent><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>{version}</version></parent><artifactId>{module}</artifactId></project>"
            ),
        )?;
    }
    Ok(())
}

#[tokio::test]
async fn unbuilt_sibling_classpath_failure_suggests_installing_it() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    write_sibling_reactor(server.project_path().unwrap(), "1.0-SNAPSHOT")?;
    let message = classpath_failure(
        &server,
        "#!/bin/sh\nprintf '%s\\n' '[ERROR] Failed to execute goal on project app: Could not resolve dependencies for project org.example:app:jar:1.0-SNAPSHOT: The following artifacts could not be resolved: org.example:core:jar:1.0-SNAPSHOT (absent): Could not find artifact org.example:core:jar:1.0-SNAPSHOT'\nexit 1\n",
        &[],
    )
    .await?;
    assert_contains_all(
        &message,
        &[
            "Category: unresolved_reactor_sibling.",
            "run_maven with arguments [\"install\",\"-DskipTests\"]",
        ],
    );

    let other_version = "#!/bin/sh\nprintf '%s\\n' '[ERROR] Could not find artifact org.example:core:jar:2.0'\nexit 1\n";
    let message = classpath_failure(&server, other_version, &[]).await?;
    assert_contains_all(&message, &["Category: maven_error."]);

    // A version only Maven can evaluate does not rule the sibling out.
    write_sibling_reactor(server.project_path().unwrap(), "${revision}")?;
    let message = classpath_failure(&server, other_version, &[]).await?;
    assert_contains_all(&message, &["Category: unresolved_reactor_sibling."]);
    Ok(())
}

/// A Maven Wrapper of `write_sibling_reactor`: the plain classpath goal cannot resolve the
/// unbuilt `core`, the goal behind `test-compile` prints `classpath.txt`, and `compile` builds
/// `core` from the `core-built` directory. Every run appends its arguments to `maven-runs`.
const UNBUILT_SIBLING_WRAPPER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$PWD/maven-runs"
case " $* " in
  *" test-compile dependency:build-classpath "*)
    if [ -f "$PWD/fail-fallback" ]; then
      printf '%s\n' '[ERROR] the fallback failed on purpose'
      exit 1
    fi
    printf '%s\n' 'Dependencies classpath:' "$(cat "$PWD/classpath.txt")" ;;
  *" dependency:build-classpath "*)
    printf '%s\n' '[ERROR] Could not find artifact org.example:core:jar:1.0-SNAPSHOT'
    exit 1 ;;
  *" compile "*)
    mkdir -p "$PWD/core/target"
    cp -R "$PWD/core-built" "$PWD/core/target/classes"
    printf '%s\n' '[INFO] BUILD SUCCESS' ;;
  *) printf '%s\n' '[INFO] BUILD SUCCESS' ;;
esac
"#;

/// The controlled project as a reactor whose `core` is not built. Its classpath holds the
/// repository JAR `alpha` and both class directories of `core`.
async fn unbuilt_sibling_project() -> Result<(TestServer, PathBuf)> {
    let (server, project) = controlled_project().await?;
    write_sibling_reactor(&project, "1.0-SNAPSHOT")?;
    std::fs::write(project.join("mvnw"), UNBUILT_SIBLING_WRAPPER)?;
    support::write_class_directory(
        &project.join("core-built"),
        &class_list(&["org/core/CoreOne"]),
    )?;
    support::set_controlled_classpath(
        &project,
        &[
            repository_jar(&project, "alpha"),
            project.join("core/target/classes"),
            project.join("core/target/test-classes"),
        ],
    )?;
    Ok((server, project))
}

/// The arguments of every Maven run of `UNBUILT_SIBLING_WRAPPER`.
fn maven_runs(project: &Path) -> Vec<String> {
    std::fs::read_to_string(project.join("maven-runs"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn an_unbuilt_sibling_is_left_out_and_named_by_every_index_response() -> Result<()> {
    let (server, project) = unbuilt_sibling_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    let project_path = project.display().to_string();

    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );
    let runs = maven_runs(&project);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(!runs[0].contains("test-compile"), "{runs:?}");
    for argument in [
        " --offline ",
        " test-compile dependency:build-classpath -DincludeScope=test ",
        " -Dmaven.main.skip=true ",
        " -Dmaven.test.skip=true ",
        " -Dmaven.resources.skip=true",
    ] {
        assert!(runs[1].contains(argument), "{argument:?}: {runs:?}");
    }
    // Neither run gets a classpath file inside the project.
    assert!(!project.join("target/maven-mcp").exists());

    let class = json!({ "class_name": "org.t.AlphaOne" });
    let jar = "org.t:alpha:1.0";
    for (tool, request) in [
        ("index_stats", json!({})),
        ("search_classes", json!({ "query": "CoreOne" })),
        ("search_jars", json!({ "query": "core" })),
        ("search_jar_entries", json!({ "query": "CoreOne" })),
        ("list_jar_classes", json!({ "jar": jar })),
        ("get_class_source", class.clone()),
        (
            "get_jar_entry",
            json!({ "jar": jar, "entry": "org/t/AlphaOne.class" }),
        ),
        ("describe_class", class.clone()),
        ("search_class_members", json!({ "query": "missing" })),
        ("search_jar_content", json!({ "query": "missing" })),
        (
            "search_type_hierarchy",
            json!({ "type_name": "org.t.AlphaOne" }),
        ),
        ("search_source", json!({ "query": "missing" })),
        ("get_declaration_source", class.clone()),
        ("get_declaration_doc", class.clone()),
        (
            "search_class_references",
            json!({ "class_name": "org.t.AlphaOne", "direction": "inbound" }),
        ),
        ("search_providers", json!({})),
        ("list_artifact_versions", json!({ "artifact_id": "alpha" })),
        ("refresh_maven_project", json!({})),
    ] {
        let mut request = request;
        request["project_path"] = json!(project_path);
        let response = call(&client, tool, request).await?;
        assert_eq!(
            response["unbuilt_modules"],
            json!(["core"]),
            "{tool}: {response}"
        );
        if matches!(tool, "search_jar_content" | "search_source") {
            assert_eq!(response["incomplete"], true, "{tool}: {response}");
        }
    }

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_sibling_built_later_is_indexed_by_the_next_request() -> Result<()> {
    let (server, project) = unbuilt_sibling_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    let project_path = project.display().to_string();
    let search = json!({ "project_path": project_path, "query": "One" });
    let both = names(&["org.core.CoreOne", "org.t.AlphaOne"]);

    // Without a `test-jar` dependency Maven lists no `test-classes` directory.
    support::set_controlled_classpath(
        &project,
        &[
            repository_jar(&project, "alpha"),
            project.join("core/target/classes"),
        ],
    )?;

    let partial = call(&client, "search_classes", search.clone()).await?;
    assert_eq!(partial["unbuilt_modules"], json!(["core"]));
    // The index with an unbuilt module is cached like any other.
    call(&client, "search_classes", search.clone()).await?;
    assert_eq!(maven_runs(&project).len(), 2);

    // Built outside the server.
    let classes = project.join("core/target/classes");
    support::write_class_directory(&classes, &class_list(&["org/core/CoreOne"]))?;
    let complete = call(&client, "search_classes", search.clone()).await?;
    assert_eq!(complete.get("unbuilt_modules"), None, "{complete}");
    assert_eq!(class_names(&client, &project, "One").await?, both);

    // Removed again, then built by the server.
    std::fs::remove_dir_all(project.join("core/target"))?;
    let partial = call(&client, "search_classes", search.clone()).await?;
    assert_eq!(partial["unbuilt_modules"], json!(["core"]));
    call(
        &client,
        "run_maven_lifecycle",
        json!({ "project_path": project_path, "phase": "compile" }),
    )
    .await?;
    let complete = call(&client, "search_classes", search).await?;
    assert_eq!(complete.get("unbuilt_modules"), None, "{complete}");
    assert_eq!(class_names(&client, &project, "One").await?, both);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_fallback_reports_the_first_classpath_failure() -> Result<()> {
    let (server, project) = unbuilt_sibling_project().await?;
    std::fs::write(project.join("fail-fallback"), "")?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;

    let message = call_error(
        &client,
        "search_classes",
        json!({ "project_path": project.display().to_string(), "query": "One" }),
    )
    .await;

    assert_contains_all(
        &message,
        &[
            "Could not find artifact org.example:core:jar:1.0-SNAPSHOT",
            "Category: unresolved_reactor_sibling.",
        ],
    );
    assert!(!message.contains("on purpose"), "{message}");
    assert_eq!(maven_runs(&project).len(), 2);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn the_fallback_still_fails_on_every_other_unindexable_entry() -> Result<()> {
    let (server, project) = unbuilt_sibling_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    for missing in [
        repository_jar(&project, "missing"),
        project.join("core/target/core-1.0-SNAPSHOT.jar"),
        project.join("core/target/generated/classes"),
        project.join("unknown/target/classes/nested"),
    ] {
        support::set_controlled_classpath(
            &project,
            &[
                repository_jar(&project, "alpha"),
                project.join("core/target/classes"),
                missing.clone(),
            ],
        )?;
        let message = call_error(
            &client,
            "search_classes",
            json!({ "project_path": project.display().to_string(), "query": "One" }),
        )
        .await;
        assert!(
            message.contains("1 selected classpath entries cannot be indexed (1 missing:"),
            "{missing:?}: {message}"
        );
    }

    client.cancel().await?;
    Ok(())
}

fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[tokio::test]
async fn a_missing_or_unusable_maven_executable_is_a_runner_error() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    std::fs::remove_file(project.join("mvnw"))?;
    let installation = tempfile::tempdir()?;
    let maven = installation.path().join("mvn");
    std::fs::write(&maven, "#!/bin/sh\n")?;
    make_executable(&maven)?;
    let maven_path = maven.display().to_string();
    let configured = [("MAVEN_EXECUTABLE", maven_path.as_str())];
    for (limits, reason) in [
        (&[][..], "no Maven Wrapper is available"),
        // Startup accepted the executable, which disappeared afterwards.
        (&configured[..], "MAVEN_EXECUTABLE must exist"),
    ] {
        let (client, _) = server.connect_with_limits(limits).await?;
        if !limits.is_empty() {
            std::fs::remove_file(&maven)?;
        }
        let message = call_error(
            &client,
            "search_classes",
            json!({ "project_path": project.display().to_string(), "query": "Foo" }),
        )
        .await;
        client.cancel().await?;
        assert_contains_all(
            &message,
            &[
                "-32603",
                reason,
                "Category: runner_error.",
                "MAVEN_EXECUTABLE",
            ],
        );
        assert_no_secret_or_host_path(&Value::String(message), project);
    }
    Ok(())
}

#[tokio::test]
async fn a_wrapper_without_the_executable_bit_never_falls_back_to_the_configured_maven()
-> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let wrapper = project.join("mvnw");
    let set_mode = |mode| std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(mode));
    let installation = tempfile::tempdir()?;
    let maven = installation.path().join("mvn");
    std::fs::write(&maven, "#!/bin/sh\ntouch configured-started\n")?;
    make_executable(&maven)?;
    let maven_path = maven.display().to_string();
    let (client, _) = server
        .connect_with_limits(&[("MAVEN_EXECUTABLE", maven_path.as_str())])
        .await?;
    let inspect = json!({ "project_path": project.display().to_string() });

    let inspected = call(&client, "inspect_maven_project", inspect.clone()).await?;
    assert_eq!(inspected["maven_executable_kind"], "wrapper");
    assert_eq!(inspected["wrapper"], true);

    // The runner is cached by now, and a permission change keeps every file stamp.
    set_mode(0o644)?;
    let message = call_error(&client, "inspect_maven_project", inspect.clone()).await;
    assert_contains_all(&message, &["-32602", "`mvnw`", "chmod +x mvnw"]);
    assert_no_secret_or_host_path(&Value::String(message), project);
    let message = run_maven_with(&client, project, &["compile"])
        .await
        .expect_err("a wrapper that cannot be executed must fail the run")
        .to_string();
    assert_contains_all(&message, &["chmod +x mvnw"]);
    assert!(!project.join("configured-started").exists());

    set_mode(0o755)?;
    let inspected = call(&client, "inspect_maven_project", inspect.clone()).await?;
    assert_eq!(inspected["maven_executable_kind"], "wrapper");

    std::fs::remove_file(&wrapper)?;
    let inspected = call(&client, "inspect_maven_project", inspect).await?;
    assert_eq!(inspected["maven_executable_kind"], "configured");
    assert_eq!(inspected["wrapper"], false);
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn truncated_classpath_output_names_the_output_limit() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let message = classpath_failure(
        &server,
        "#!/bin/sh\nprintf '%s\\n' 'Dependencies classpath:' \"$PWD/execution-repository/org/libs/helper/2.0/helper-2.0.jar\"\n",
        &[("MAX_MAVEN_OUTPUT_BYTES", "32")],
    )
    .await?;
    assert_contains_all(
        &message,
        &["Category: output_truncated.", "MAX_MAVEN_OUTPUT_BYTES"],
    );
    Ok(())
}

#[tokio::test]
async fn other_classpath_failures_state_a_category_and_a_next_step() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    for (script, limits, expected) in [
        (
            "#!/bin/sh\nexec sleep 30\n",
            &[("MAVEN_TIMEOUT_SECONDS", "1")][..],
            ["Category: timeout.", "MAVEN_TIMEOUT_SECONDS"],
        ),
        (
            "#!/bin/sh\necho '[ERROR] invalid configuration' >&2\nexit 1\n",
            &[][..],
            [
                "Category: maven_error.",
                "run_maven with arguments [\"dependency:build-classpath\"] to see",
            ],
        ),
        (
            "#!/bin/sh\nprintf '%s\\n' 'Dependencies classpath:' /nonexistent/absent.jar\n",
            &[][..],
            ["Category: no_indexable_entries.", "Next step: "],
        ),
        (
            "#!/bin/sh\nprintf '%s\\n' 'Dependencies classpath:' \"$PWD/execution-repository/org/libs/absent/1.0/absent-1.0.jar\"\n",
            &[][..],
            [
                "Category: unindexable_entries.",
                "[\"install\",\"-DskipTests\"]",
            ],
        ),
    ] {
        let message = classpath_failure(&server, script, limits).await?;
        assert_contains_all(&message, &expected);
    }
    Ok(())
}

#[tokio::test]
async fn a_rejected_project_path_stays_an_invalid_params_error() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let other = TestServer::start_with_project().await?;
    let client = server.connect().await?;
    for path in [Path::new("relative"), other.project_path().unwrap()] {
        let message = call_error(
            &client,
            "search_classes",
            json!({ "project_path": path, "query": "Foo" }),
        )
        .await;
        assert!(message.contains("-32602"), "{message}");
    }
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn unknown_reactor_module_lists_the_available_selectors() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let project_path = project.display().to_string();
    let unknown = json!({
        "project_path": project_path,
        "phase": "compile",
        "module": "missing"
    });
    let client = server.connect().await?;
    let result = call(&client, "run_maven_lifecycle", unknown.clone()).await?;
    assert_contains_all(
        result["run"]["stderr"].as_str().unwrap(),
        &["unknown reactor module: missing", "no reactor modules"],
    );

    write_sibling_reactor(project, "1.0-SNAPSHOT")?;
    let result = call(&client, "run_maven_lifecycle", unknown.clone()).await?;
    assert_eq!(result["outcome"], "runner_error");
    assert_contains_all(
        result["run"]["stderr"].as_str().unwrap(),
        &["available module selectors: app, core"],
    );
    client.cancel().await?;

    let (client, _) = server.connect_with_limits(&[("MAX_RESULTS", "1")]).await?;
    let result = call(&client, "run_maven_lifecycle", unknown).await?;
    assert_contains_all(
        result["run"]["stderr"].as_str().unwrap(),
        &["available module selectors: app and 1 more"],
    );
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn incomplete_classpath_output_is_an_error_and_never_cached_as_complete() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    let project_path = project.display().to_string();
    std::fs::write(project.join("classpath.txt"), "relative/alpha-1.0.jar")?;

    let message = call_error(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "One" }),
    )
    .await;
    assert!(message.contains("Category: malformed_output."), "{message}");
    let message = call_error(
        &client,
        "index_stats",
        json!({ "project_path": project_path }),
    )
    .await;
    assert!(message.contains("Category: malformed_output."), "{message}");
    assert_eq!(
        support::controlled_classpath_runs(&project),
        2,
        "nothing was cached"
    );

    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha")])?;
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );

    client.cancel().await?;
    Ok(())
}

/// Turns the controlled project into a CI-friendly reactor: the root POM declares
/// `${revision}` and the modules `core` and `api`, which inherit it.
fn write_revision_reactor(project: &Path) -> Result<()> {
    std::fs::write(
        project.join("pom.xml"),
        "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>${revision}</version><packaging>pom</packaging><properties><revision>1.0</revision></properties><modules><module>core</module><module>api</module></modules></project>",
    )?;
    for module in ["core", "api"] {
        std::fs::create_dir_all(project.join(module))?;
        std::fs::write(
            project.join(module).join("pom.xml"),
            format!(
                "<project><parent><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>${{revision}}</version></parent><artifactId>{module}</artifactId></project>"
            ),
        )?;
    }
    Ok(())
}

#[tokio::test]
async fn reactor_outputs_are_indexed_and_unselected_artifacts_are_not() -> Result<()> {
    let (server, project) = controlled_project().await?;
    write_revision_reactor(&project)?;
    let reactor_jar = project.join("core/target/core-1.0.jar");
    support::write_class_jar(&reactor_jar, &class_list(&["org/example/CoreOne"]))?;
    // A custom finalName archive and a compiled but unpackaged module are outputs too.
    let final_name = project.join("core/target/core-app.jar");
    support::write_class_jar(&final_name, &class_list(&["org/example/RenamedOne"]))?;
    let api_classes = project.join("api/target/classes");
    support::write_class_directory(&api_classes, &class_list(&["org/example/ApiOne"]))?;
    support::write_class_jar(
        &repository_jar(&project, "unselected"),
        &class_list(&["org/t/UnselectedOne"]),
    )?;
    support::set_controlled_classpath(
        &project,
        &[
            repository_jar(&project, "alpha"),
            reactor_jar,
            final_name,
            api_classes.clone(),
        ],
    )?;
    let client = server.connect().await?;

    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&[
            "org.example.ApiOne",
            "org.example.CoreOne",
            "org.example.RenamedOne",
            "org.t.AlphaOne"
        ])
    );
    let jars = call(
        &client,
        "search_jars",
        json!({ "project_path": project.display().to_string(), "query": "org.example" }),
    )
    .await?;
    let mut outputs = jars["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|jar| {
            (
                jar["path"].as_str().unwrap().to_owned(),
                jar["coordinate"].as_str().unwrap().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    outputs.sort();
    assert_eq!(
        outputs,
        [
            ("api/target/classes", "org.example:api:1.0"),
            ("core/target/core-1.0.jar", "org.example:core:1.0"),
            ("core/target/core-app.jar", "org.example:core:1.0"),
        ]
        .map(|(path, coordinate)| (path.to_owned(), coordinate.to_owned()))
    );
    let runs = support::controlled_classpath_runs(&project);

    // Editing a nested class file of an output directory invalidates the cached index.
    let nested = api_classes.join("org/example/ApiOne.class");
    let mut bytes = std::fs::read(&nested)?;
    bytes.extend_from_slice(b"changed");
    std::fs::write(&nested, bytes)?;
    class_names(&client, &project, "One").await?;
    assert_eq!(support::controlled_classpath_runs(&project), runs + 1);
    class_names(&client, &project, "One").await?;
    assert_eq!(support::controlled_classpath_runs(&project), runs + 1);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn outputs_of_an_external_pom_file_module_are_indexable_on_their_own() -> Result<()> {
    let (server, project) = controlled_project().await?;
    std::fs::write(
        project.join("pom.xml"),
        "<project><groupId>org.example</groupId><artifactId>fixture-project</artifactId>\
         <version>1.0</version><packaging>pom</packaging>\
         <modules><module>../shared/pom-x.xml</module></modules></project>",
    )?;
    let shared = project
        .parent()
        .expect("the project has a parent")
        .join("shared");
    std::fs::create_dir_all(&shared)?;
    std::fs::write(
        shared.join("pom-x.xml"),
        "<project><groupId>org.example</groupId><artifactId>shared</artifactId>\
         <version>1.0</version></project>",
    )?;
    let classes = shared.join("target/classes");
    support::write_class_directory(&classes, &class_list(&["org/example/SharedOne"]))?;
    support::set_controlled_classpath(&project, &[classes])?;
    let client = server.connect().await?;

    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.example.SharedOne"])
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn api_comparison_reads_exact_local_versions_outside_the_classpath() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let demo_jar = |version: &str| {
        project.join(format!(
            "execution-repository/org/t/demo/{version}/demo-{version}.jar"
        ))
    };
    support::write_class_jar(
        &demo_jar("1.0"),
        &class_list(&["org/t/DemoOld", "org/t/DemoShared"]),
    )?;
    support::write_class_jar(
        &demo_jar("2.0"),
        &class_list(&["org/t/DemoNew", "org/t/DemoShared"]),
    )?;
    // Only demo 1.0 is on the classpath; demo 2.0 and `beta` are local but unselected.
    support::set_controlled_classpath(
        &project,
        &[repository_jar(&project, "alpha"), demo_jar("1.0")],
    )?;
    let repository = project.join("execution-repository");
    let before = tree_snapshot(&repository)?;
    let client = server.connect().await?;
    let project_path = project.display().to_string();
    let comparison = |previous: &str, current: &str| {
        json!({
            "project_path": project_path,
            "group_id": "org.t",
            "artifact_id": "demo",
            "previous_version": previous,
            "current_version": current
        })
    };

    // The comparison needs no classpath resolution, so no Maven process runs for it.
    let diff = call(&client, "compare_artifact_api", comparison("1.0", "2.0")).await?;
    assert_eq!(diff["added_classes"], json!(["org.t.DemoNew"]));
    assert_eq!(diff["removed_classes"], json!(["org.t.DemoOld"]));
    assert_eq!(diff["changed_classes"], json!([]));
    let reversed = call(&client, "compare_artifact_api", comparison("2.0", "1.0")).await?;
    assert_eq!(reversed["added_classes"], json!(["org.t.DemoOld"]));
    assert_eq!(reversed["removed_classes"], json!(["org.t.DemoNew"]));
    assert_eq!(support::controlled_classpath_runs(&project), 0);

    // The normal project search still sees only the classpath, before and after the diff.
    assert_eq!(
        class_names(&client, &project, "Demo").await?,
        names(&["org.t.DemoOld", "org.t.DemoShared"])
    );
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );
    let jars = call(
        &client,
        "search_jars",
        json!({ "project_path": project_path, "query": "org.t" }),
    )
    .await?;
    let coordinates = jars["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|jar| jar["coordinate"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(coordinates, names(&["org.t:alpha:1.0", "org.t:demo:1.0"]));

    // The same version is an empty diff; a missing version is a deterministic argument error.
    let same = call(&client, "compare_artifact_api", comparison("2.0", "2.0")).await?;
    assert_eq!(
        [
            &same["added_classes"],
            &same["removed_classes"],
            &same["changed_classes"]
        ],
        [&json!([]), &json!([]), &json!([])]
    );
    for (previous, current) in [("1.0", "3.0"), ("3.0", "1.0"), ("3.0", "3.0")] {
        let error = call_error(
            &client,
            "compare_artifact_api",
            comparison(previous, current),
        )
        .await;
        assert!(
            error.contains("binary artifact version is not locally available: org.t:demo:3.0"),
            "{error}"
        );
    }
    let traversal = call_error(&client, "compare_artifact_api", comparison("1.0", "../2.0")).await;
    assert!(
        traversal.contains("exact groupId:artifactId:version"),
        "{traversal}"
    );

    // The project context and trust boundary still apply.
    let other = TestServer::start_with_project().await?;
    let untrusted = call_error(
        &client,
        "compare_artifact_api",
        json!({
            "project_path": other.project_path().unwrap().display().to_string(),
            "group_id": "org.t",
            "artifact_id": "demo",
            "previous_version": "1.0",
            "current_version": "2.0"
        }),
    )
    .await;
    assert!(
        untrusted.contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES"),
        "{untrusted}"
    );

    // A version directory that links outside the repository is rejected without leaking paths.
    let outside = tempfile::TempDir::new()?;
    support::write_class_jar(
        &outside.path().join("demo-9.0.jar"),
        &class_list(&["org/t/Outside"]),
    )?;
    std::os::unix::fs::symlink(outside.path(), repository.join("org/t/demo/9.0"))?;
    let escaped = call_error(&client, "compare_artifact_api", comparison("1.0", "9.0")).await;
    assert!(
        !escaped.contains(outside.path().to_str().unwrap()),
        "{escaped}"
    );
    std::fs::remove_file(repository.join("org/t/demo/9.0"))?;

    assert_eq!(tree_snapshot(&repository)?, before);
    client.cancel().await?;
    Ok(())
}

/// Every file and directory below `root` with the file contents, for before/after comparison.
fn tree_snapshot(root: &Path) -> Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
    walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .map(|entry| {
            let entry = entry?;
            let content = entry
                .file_type()
                .is_file()
                .then(|| std::fs::read(entry.path()))
                .transpose()?;
            Ok((entry.path().to_owned(), content))
        })
        .collect()
}

#[tokio::test]
async fn selected_entries_that_cannot_be_indexed_fail_without_caching() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    let project_path = project.display().to_string();
    let outside = tempfile::tempdir()?;
    let outside_jar = outside.path().join("system-lib.jar");
    support::write_class_jar(&outside_jar, &class_list(&["org/system/SystemOne"]))?;

    for (classpath, expected) in [
        (
            vec![
                repository_jar(&project, "alpha"),
                repository_jar(&project, "missing"),
            ],
            "1 missing: missing-1.0.jar",
        ),
        (
            vec![repository_jar(&project, "alpha"), outside_jar.clone()],
            "1 outside the local repository and the reactor build directories: system-lib.jar",
        ),
    ] {
        support::set_controlled_classpath(&project, &classpath)?;
        let runs = support::controlled_classpath_runs(&project);
        for tool in ["search_classes", "index_stats"] {
            let message = call_error(
                &client,
                tool,
                json!({ "project_path": project_path, "query": "One" }),
            )
            .await;
            assert!(message.contains(expected), "{message}");
            assert!(message.contains("would be incomplete"), "{message}");
            assert!(
                !message.contains(&outside.path().display().to_string()),
                "{message}"
            );
        }
        assert_eq!(
            support::controlled_classpath_runs(&project),
            runs + 2,
            "nothing was cached"
        );
    }

    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha")])?;
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );

    client.cancel().await?;
    Ok(())
}
