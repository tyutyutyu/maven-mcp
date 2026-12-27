//! Opt-in smoke test against a real Apache Maven; run it through
//! `scripts/real-maven-smoke.sh`, which pins Maven, checks the JDK, and prepares
//! the plugin repository. It is ignored by the deterministic gate.

mod support;

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rmcp::{
    RoleClient, ServiceExt,
    model::CallToolRequestParams,
    service::RunningService,
    transport::{ConfigureCommandExt, TokioChildProcess},
};
use serde_json::{Value, json};
use tempfile::TempDir;

const CAPTURED_TREE: &str = include_str!("fixtures/dependency_tree.txt");
/// The two-module JUnit 5 project that the smoke builds through Maven.
const COMPILED_PROJECT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/real_maven");
/// Every tool call and its result; the script removes it before a run and CI uploads it.
const REPORT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/target/mcp-test-report/real-maven-smoke.md"
);
/// Keeps results with the whole Maven output of a failed build below the response limit,
/// so that they are asserted and reported directly instead of as a deferred result.
const MAX_MCP_RESPONSE_BYTES: &str = "4194304";
const MAVEN_TIMEOUT_SECONDS: &str = "120";
const IGNORED_MAVEN_ENVIRONMENT: [&str; 3] = ["MAVEN_ARGS", "MAVEN_OPTS", "MAVEN_CONFIG"];

/// The dependency nodes of the captured tree, written by hand from the Maven output
/// and the fixture POMs below rather than produced by the parser under test.
const EXPECTED_TREE: [(&str, &str, u64); 4] = [
    ("org.libs:helper:2.0", "compile", 1),
    ("org.example:lib:1.2.3", "compile", 1),
    ("org.libs:transitive:2.0", "runtime", 2),
    ("org.libs:native:3.0:linux", "runtime", 1),
];

struct SmokeEnvironment {
    maven: PathBuf,
    plugin_repository: PathBuf,
    settings: PathBuf,
}

impl SmokeEnvironment {
    fn from_env() -> Result<Self> {
        let path = |name: &str| -> Result<PathBuf> {
            let value = std::env::var_os(name)
                .map(PathBuf::from)
                .with_context(|| format!("{name} is not set; run scripts/real-maven-smoke.sh"))?;
            ensure!(value.is_absolute(), "{name} must be absolute");
            Ok(value)
        };
        Ok(Self {
            maven: path("MAVEN_MCP_SMOKE_MAVEN_HOME")?.join("bin/mvn"),
            plugin_repository: path("MAVEN_MCP_SMOKE_PLUGIN_REPOSITORY")?,
            settings: path("MAVEN_MCP_SMOKE_SETTINGS")?,
        })
    }
}

/// A trusted project and a private local repository: a copy of the prepared plugin
/// repository plus the synthetic artifacts of `tests/fixtures/dependency_tree.txt` and
/// the test-scope artifact of `SCOPED_PROJECT_POM`.
struct SmokeProject {
    _root: TempDir,
    trusted_directory: PathBuf,
    project: PathBuf,
    repository: PathBuf,
}

impl SmokeProject {
    fn new(environment: &SmokeEnvironment) -> Result<Self> {
        Self::with_pom(environment, PROJECT_POM)
    }

    fn with_pom(environment: &SmokeEnvironment, pom: &str) -> Result<Self> {
        let smoke = Self::without_model(environment)?;
        std::fs::write(smoke.project.join("pom.xml"), pom)?;
        Ok(smoke)
    }

    /// A copy of `COMPILED_PROJECT`, with sources and nothing built.
    fn compiled(environment: &SmokeEnvironment) -> Result<Self> {
        let smoke = Self::without_model(environment)?;
        copy_tree(Path::new(COMPILED_PROJECT), &smoke.project)?;
        Ok(smoke)
    }

    /// The directories, the repository and the Maven configuration, without a POM.
    fn without_model(environment: &SmokeEnvironment) -> Result<Self> {
        let root = TempDir::new()?;
        let trusted_directory = root.path().join("trusted");
        let project = trusted_directory.join("fixture-project");
        let repository = root.path().join("repository");
        copy_tree(&environment.plugin_repository, &repository)?;
        write_artifacts(&repository)?;
        std::fs::create_dir_all(project.join(".mvn"))?;
        // Maven 3.9 reads one argument per line; the server's Maven runs must not
        // fall back to the user's settings.
        std::fs::write(
            project.join(".mvn/maven.config"),
            format!("-s\n{}\n", environment.settings.display()),
        )?;
        Ok(Self {
            _root: root,
            trusted_directory,
            project,
            repository,
        })
    }

    fn project_path(&self) -> String {
        self.project.display().to_string()
    }
}

const PROJECT_POM: &str = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.example</groupId>
  <artifactId>fixture-project</artifactId>
  <version>1.0</version>
  <dependencies>
    <dependency><groupId>org.libs</groupId><artifactId>helper</artifactId><version>2.0</version></dependency>
    <dependency><groupId>org.example</groupId><artifactId>lib</artifactId><version>1.2.3</version></dependency>
    <dependency><groupId>org.libs</groupId><artifactId>native</artifactId><version>3.0</version><classifier>linux</classifier><scope>runtime</scope></dependency>
  </dependencies>
  <build>
    <pluginManagement>
      <plugins>
        <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-dependency-plugin</artifactId><version>3.8.1</version></plugin>
        <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-help-plugin</artifactId><version>3.5.1</version></plugin>
      </plugins>
    </pluginManagement>
  </build>
</project>
"#;

/// One `compile` and one `test` scope dependency: the build classpath must contain only
/// the first, the test classpath both.
const SCOPED_PROJECT_POM: &str = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.example</groupId>
  <artifactId>scoped-project</artifactId>
  <version>1.0</version>
  <dependencies>
    <dependency><groupId>org.libs</groupId><artifactId>helper</artifactId><version>2.0</version><scope>compile</scope></dependency>
    <dependency><groupId>org.libs</groupId><artifactId>testkit</artifactId><version>1.0</version><scope>test</scope></dependency>
  </dependencies>
  <build>
    <pluginManagement>
      <plugins>
        <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-dependency-plugin</artifactId><version>3.8.1</version></plugin>
      </plugins>
    </pluginManagement>
  </build>
</project>
"#;

/// A two-module reactor in which `app` depends on the SNAPSHOT of `lib`. The group differs
/// from the synthetic `org.example:lib` artifact of the local repository. The resources and
/// compiler plugins have the versions of `COMPILED_PROJECT`, whose preparation resolves them.
const REACTOR_POM: &str = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.example.reactor</groupId>
  <artifactId>parent</artifactId>
  <version>1.0-SNAPSHOT</version>
  <packaging>pom</packaging>
  <modules>
    <module>lib</module>
    <module>app</module>
  </modules>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <build>
    <pluginManagement>
      <plugins>
        <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-resources-plugin</artifactId><version>3.5.0</version></plugin>
        <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-compiler-plugin</artifactId><version>3.15.0</version></plugin>
        <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-dependency-plugin</artifactId><version>3.8.1</version></plugin>
      </plugins>
    </pluginManagement>
  </build>
</project>
"#;

/// Adds the modules of `REACTOR_POM`, with a source in `lib` that nothing has compiled.
fn write_reactor_modules(project: &Path) -> Result<()> {
    for (module, dependencies) in [
        ("lib", ""),
        (
            "app",
            "<dependencies><dependency><groupId>org.example.reactor</groupId><artifactId>lib</artifactId><version>1.0-SNAPSHOT</version></dependency></dependencies>",
        ),
    ] {
        std::fs::create_dir_all(project.join(module))?;
        std::fs::write(
            project.join(module).join("pom.xml"),
            format!(
                "<project xmlns=\"http://maven.apache.org/POM/4.0.0\"><modelVersion>4.0.0</modelVersion><parent><groupId>org.example.reactor</groupId><artifactId>parent</artifactId><version>1.0-SNAPSHOT</version></parent><artifactId>{module}</artifactId>{dependencies}</project>\n"
            ),
        )?;
    }
    let sources = project.join("lib/src/main/java/org/example/reactor");
    std::fs::create_dir_all(&sources)?;
    std::fs::write(
        sources.join("Lib.java"),
        "package org.example.reactor;\n\npublic class Lib {}\n",
    )?;
    Ok(())
}

/// Writes the POM and a JAR of `classes` for one artifact; `jar_classifier` names the JAR
/// `<id>-<version>-<classifier>.jar`.
fn write_artifact(
    repository: &Path,
    coordinate: (&str, &str, &str),
    jar_classifier: Option<&str>,
    dependencies: &str,
    classes: &[&str],
) -> Result<()> {
    let (group, id, version) = coordinate;
    let directory = repository
        .join(group.replace('.', "/"))
        .join(id)
        .join(version);
    std::fs::create_dir_all(&directory)?;
    std::fs::write(
        directory.join(format!("{id}-{version}.pom")),
        format!(
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\"><modelVersion>4.0.0</modelVersion><groupId>{group}</groupId><artifactId>{id}</artifactId><version>{version}</version><dependencies>{dependencies}</dependencies></project>\n"
        ),
    )?;
    let jar_name = jar_classifier.map_or_else(
        || format!("{id}-{version}.jar"),
        |classifier| format!("{id}-{version}-{classifier}.jar"),
    );
    let classes = classes
        .iter()
        .map(|class| (*class).to_owned())
        .collect::<Vec<_>>();
    support::write_class_jar(&directory.join(jar_name), &classes)
}

fn write_artifacts(repository: &Path) -> Result<()> {
    write_artifact(
        repository,
        ("org.libs", "helper", "2.0"),
        None,
        "",
        &["org/example/Foo"],
    )?;
    write_artifact(
        repository,
        ("org.libs", "transitive", "2.0"),
        None,
        "",
        &["org/example/Transitive"],
    )?;
    write_artifact(
        repository,
        ("org.example", "lib", "1.2.3"),
        None,
        "<dependency><groupId>org.libs</groupId><artifactId>transitive</artifactId><version>2.0</version><scope>runtime</scope></dependency>",
        &["org/example/Lib"],
    )?;
    write_artifact(
        repository,
        ("org.libs", "native", "3.0"),
        Some("linux"),
        "",
        &["org/example/NativeBinding"],
    )?;
    write_artifact(
        repository,
        ("org.libs", "testkit", "1.0"),
        None,
        "",
        &["org/example/TestKit"],
    )
}

fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)?;
    let entries =
        std::fs::read_dir(source).with_context(|| format!("cannot read {}", source.display()))?;
    for entry in entries {
        let entry = entry?;
        let destination = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &destination)?;
        } else {
            std::fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

/// Drops the lines whose content depends on the time of the run. Maven ends an empty
/// `[INFO] ` line with a space that the versioned fixture does not keep.
fn without_timing(output: &str) -> Vec<&str> {
    output
        .lines()
        .map(str::trim_end)
        .filter(|line| {
            !line.starts_with("[INFO] Total time:") && !line.starts_with("[INFO] Finished at:")
        })
        .collect()
}

async fn connect(
    environment: &SmokeEnvironment,
    project: &SmokeProject,
) -> Result<RunningService<RoleClient, ()>> {
    let command =
        tokio::process::Command::new(env!("CARGO_BIN_EXE_maven-mcp")).configure(|command| {
            command
                .env(
                    "MAVEN_TRUSTED_PROJECT_DIRECTORIES",
                    &project.trusted_directory,
                )
                .env("MAVEN_EXECUTION_REPO_PATH", &project.repository)
                .env("MAVEN_EXECUTABLE", &environment.maven)
                .env("MAVEN_TIMEOUT_SECONDS", MAVEN_TIMEOUT_SECONDS)
                .env("MAVEN_SKIP_RC", "1")
                // The Maven child inherits only an allowlist, which `MAVEN_SKIP_RC` extends.
                .env("MAVEN_CHILD_ENVIRONMENT_ALLOWLIST", "MAVEN_SKIP_RC")
                .env_remove("MAVEN_MCP_CHILD_ENVIRONMENT")
                .env("MAVEN_EXECUTION_NETWORK", "false")
                .env("MAVEN_MCP_INDEX_CACHE", "false")
                .env("MAX_MCP_RESPONSE_BYTES", MAX_MCP_RESPONSE_BYTES)
                .env("RUST_LOG", "maven_mcp=warn");
            for name in IGNORED_MAVEN_ENVIRONMENT {
                command.env_remove(name);
            }
        });
    tokio::time::timeout(
        Duration::from_secs(60),
        ().serve(TokioChildProcess::new(command)?),
    )
    .await
    .context("STDIO MCP server startup timed out")?
    .context("STDIO MCP client initialization failed")
}

async fn call(
    client: &RunningService<RoleClient, ()>,
    tool: &str,
    arguments: Value,
) -> Result<Value> {
    let object = arguments
        .as_object()
        .context("tool arguments must be an object")?
        .clone();
    let result = client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(object))
        .await?;
    // A successful call is reported by its structured result, a failed one whole.
    match &result.structured_content {
        Some(content) if result.is_error == Some(false) => record(tool, &arguments, content)?,
        _ => record(tool, &arguments, &result)?,
    }
    if result.is_error != Some(false) {
        bail!("{tool} failed: {result:?}");
    }
    result
        .structured_content
        .with_context(|| format!("{tool} returned no structured content"))
}

/// Appends one tool call to `REPORT`.
fn record(tool: &str, arguments: &Value, result: &impl serde::Serialize) -> Result<()> {
    let report = Path::new(REPORT);
    std::fs::create_dir_all(report.parent().context("report directory")?)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(report)?;
    writeln!(
        file,
        "## `{tool}`\n\n```json\n{arguments:#}\n```\n\n```json\n{}\n```\n",
        serde_json::to_string_pretty(result)?
    )?;
    Ok(())
}

/// The sorted artifact coordinates of one `get_maven_classpath` call.
async fn classpath_artifacts(
    client: &RunningService<RoleClient, ()>,
    project_path: &str,
    kind: &str,
) -> Result<Vec<String>> {
    artifacts_of(
        client,
        json!({ "project_path": project_path, "kind": kind }),
    )
    .await
}

async fn artifacts_of(
    client: &RunningService<RoleClient, ()>,
    arguments: Value,
) -> Result<Vec<String>> {
    let kind = arguments["kind"].clone();
    let classpath = call(client, "get_maven_classpath", arguments).await?;
    ensure!(
        classpath["build"]["outcome"] == "success" && classpath["incomplete"] == false,
        "{kind} classpath failed: {classpath:#}"
    );
    let mut artifacts = classpath["artifacts"]
        .as_array()
        .context("classpath artifacts")?
        .iter()
        .map(|artifact| artifact.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .context("classpath artifacts must be strings")?;
    artifacts.sort_unstable();
    Ok(artifacts)
}

#[test]
#[ignore = "needs a pinned real Maven; run scripts/real-maven-smoke.sh"]
fn real_maven_reproduces_the_captured_dependency_tree_fixture() -> Result<()> {
    let environment = SmokeEnvironment::from_env()?;
    let project = SmokeProject::new(&environment)?;
    let mut command = Command::new(&environment.maven);
    command
        .current_dir(&project.project)
        .arg("-s")
        .arg(&environment.settings)
        .args(["-B", "-ntp", "--offline"])
        .arg(format!(
            "-Dmaven.repo.local={}",
            project.repository.display()
        ))
        .args([
            "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree",
            "-DoutputType=text",
        ])
        .env("MAVEN_SKIP_RC", "1");
    for name in IGNORED_MAVEN_ENVIRONMENT {
        command.env_remove(name);
    }
    let output = command.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    ensure!(output.status.success(), "real Maven failed:\n{stdout}");
    assert_eq!(without_timing(&stdout), without_timing(CAPTURED_TREE));
    Ok(())
}

#[tokio::test]
#[ignore = "needs a pinned real Maven; run scripts/real-maven-smoke.sh"]
async fn real_maven_drives_the_project_tools_through_stdio() -> Result<()> {
    let environment = SmokeEnvironment::from_env()?;
    let project = SmokeProject::new(&environment)?;
    let client = connect(&environment, &project).await?;
    let project_path = project.project_path();

    let inspected = call(
        &client,
        "inspect_maven_project",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(inspected["artifact_id"], "fixture-project");
    assert_eq!(inspected["wrapper"], false);

    let tree = call(
        &client,
        "get_dependency_tree",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(tree["build"]["outcome"], "success", "{tree:#}");
    let expected_tree = EXPECTED_TREE
        .iter()
        .map(|(coordinate, scope, depth)| {
            json!({ "coordinate": coordinate, "scope": scope, "depth": depth })
        })
        .collect::<Vec<_>>();
    assert_eq!(tree["dependencies"], json!(expected_tree));

    let mut expected_artifacts = EXPECTED_TREE.map(|(coordinate, _, _)| coordinate);
    expected_artifacts.sort_unstable();
    assert_eq!(
        classpath_artifacts(&client, &project_path, "test").await?,
        expected_artifacts
    );

    for (query, class_name, coordinate) in [
        ("Foo", "org.example.Foo", "org.libs:helper:2.0"),
        (
            "Transitive",
            "org.example.Transitive",
            "org.libs:transitive:2.0",
        ),
        (
            "NativeBinding",
            "org.example.NativeBinding",
            "org.libs:native:3.0:linux",
        ),
    ] {
        let found = call(
            &client,
            "search_classes",
            json!({ "project_path": project_path, "query": query }),
        )
        .await?;
        assert_eq!(found["results"][0]["class_name"], class_name, "{found:#}");
        assert_eq!(found["results"][0]["jar"]["coordinate"], coordinate);
    }

    let effective = call(
        &client,
        "get_effective_pom",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(effective["status"], "available", "{effective:#}");
    assert_eq!(
        effective["projects"][0]["coordinate"]["artifact_id"],
        "fixture-project"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs a pinned real Maven; run scripts/real-maven-smoke.sh"]
async fn real_maven_build_classpath_excludes_test_scope_dependencies() -> Result<()> {
    let environment = SmokeEnvironment::from_env()?;
    let project = SmokeProject::with_pom(&environment, SCOPED_PROJECT_POM)?;
    let client = connect(&environment, &project).await?;
    let project_path = project.project_path();

    assert_eq!(
        classpath_artifacts(&client, &project_path, "build").await?,
        ["org.libs:helper:2.0"]
    );
    assert_eq!(
        classpath_artifacts(&client, &project_path, "test").await?,
        ["org.libs:helper:2.0", "org.libs:testkit:1.0"]
    );

    client.cancel().await?;
    Ok(())
}

/// A fresh clone: nothing is built and no reactor artifact is installed. The classpath goal
/// without a lifecycle phase cannot resolve the sibling, so the index comes from the second
/// run, which skips compilation and resource processing.
#[tokio::test]
#[ignore = "needs a pinned real Maven; run scripts/real-maven-smoke.sh"]
async fn real_maven_indexes_a_reactor_with_an_unbuilt_sibling_offline() -> Result<()> {
    let environment = SmokeEnvironment::from_env()?;
    let project = SmokeProject::with_pom(&environment, REACTOR_POM)?;
    write_reactor_modules(&project.project)?;
    // The external dependency of the reactor, which must be searchable.
    let app_pom = project.project.join("app/pom.xml");
    let pom = std::fs::read_to_string(&app_pom)?.replace(
        "</dependencies>",
        "<dependency><groupId>org.libs</groupId><artifactId>helper</artifactId><version>2.0</version></dependency></dependencies>",
    );
    std::fs::write(app_pom, pom)?;
    let client = connect(&environment, &project).await?;

    let found = call(
        &client,
        "search_classes",
        json!({ "project_path": project.project_path(), "query": "Foo" }),
    )
    .await?;
    assert_eq!(
        found["results"][0]["jar"]["coordinate"], "org.libs:helper:2.0",
        "{found:#}"
    );
    assert_eq!(found["unbuilt_modules"], json!(["lib"]), "{found:#}");
    // Neither the server nor Maven removes a `target` directory, so none of them was written
    // into, not even for a moment.
    for directory in ["target", "lib/target", "app/target"] {
        assert!(!project.project.join(directory).exists(), "{directory}");
    }

    let built = call(
        &client,
        "run_maven_lifecycle",
        json!({ "project_path": project.project_path(), "phase": "compile" }),
    )
    .await?;
    assert_eq!(built["outcome"], "success", "{built:#}");
    let found = call(
        &client,
        "search_classes",
        json!({ "project_path": project.project_path(), "query": "reactor.Lib" }),
    )
    .await?;
    assert_eq!(
        found["results"][0]["jar"]["coordinate"], "org.example.reactor:lib:1.0-SNAPSHOT",
        "{found:#}"
    );
    assert_eq!(found.get("unbuilt_modules"), None, "{found:#}");

    client.cancel().await?;
    Ok(())
}

/// The large reactor: every module has every dependency, so Maven resolves a classpath of
/// `LARGE_MODULES` × `LARGE_DEPENDENCIES` entries.
const LARGE_MODULES: usize = 40;
const LARGE_DEPENDENCIES: usize = 250;
const LARGE_GROUP: &str = "org.example.synthetic.large.reactor.dependencies";

/// Writes the reactor and its artifacts; returns the bytes of the classpaths of all modules.
fn write_large_reactor(smoke: &SmokeProject) -> Result<usize> {
    let mut dependencies = String::new();
    let mut classpath_bytes = 0;
    for index in 0..LARGE_DEPENDENCIES {
        let id = format!("synthetic-dependency-{index:03}");
        write_artifact(
            &smoke.repository,
            (LARGE_GROUP, &id, "1.0.0"),
            None,
            "",
            &[&format!("org/example/large/Synthetic{index:03}")],
        )?;
        dependencies.push_str(&format!(
            "<dependency><groupId>{LARGE_GROUP}</groupId><artifactId>{id}</artifactId><version>1.0.0</version></dependency>"
        ));
        let jar = smoke
            .repository
            .join(LARGE_GROUP.replace('.', "/"))
            .join(&id)
            .join(format!("1.0.0/{id}-1.0.0.jar"));
        classpath_bytes += LARGE_MODULES * (jar.as_os_str().len() + 1);
    }
    let mut modules = String::new();
    for index in 0..LARGE_MODULES {
        let module = format!("module-{index:02}");
        modules.push_str(&format!("<module>{module}</module>"));
        std::fs::create_dir_all(smoke.project.join(&module))?;
        std::fs::write(
            smoke.project.join(&module).join("pom.xml"),
            format!(
                "<project xmlns=\"http://maven.apache.org/POM/4.0.0\"><modelVersion>4.0.0</modelVersion><parent><groupId>org.example.large</groupId><artifactId>parent</artifactId><version>1.0</version></parent><artifactId>{module}</artifactId></project>\n"
            ),
        )?;
    }
    std::fs::write(
        smoke.project.join("pom.xml"),
        format!(
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\"><modelVersion>4.0.0</modelVersion><groupId>org.example.large</groupId><artifactId>parent</artifactId><version>1.0</version><packaging>pom</packaging><modules>{modules}</modules><dependencies>{dependencies}</dependencies><build><pluginManagement><plugins><plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-dependency-plugin</artifactId><version>3.8.1</version></plugin></plugins></pluginManagement></build></project>\n"
        ),
    )?;
    Ok(classpath_bytes)
}

#[tokio::test]
#[ignore = "needs a pinned real Maven; run scripts/real-maven-smoke.sh"]
async fn real_maven_builds_the_classpath_of_a_large_reactor() -> Result<()> {
    let environment = SmokeEnvironment::from_env()?;
    let project = SmokeProject::without_model(&environment)?;
    let classpath_bytes = write_large_reactor(&project)?;
    // Larger than the default `MAX_MAVEN_OUTPUT_BYTES`, which the server runs with.
    assert!(classpath_bytes > 1 << 20, "{classpath_bytes}");
    // Forced colors must not reach the parsers.
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(project.project.join(".mvn/maven.config"))?;
    writeln!(config, "-Dstyle.color=always")?;
    drop(config);
    let client = connect(&environment, &project).await?;
    let project_path = project.project_path();

    let artifacts = classpath_artifacts(&client, &project_path, "test").await?;
    assert_eq!(artifacts.len(), LARGE_DEPENDENCIES);
    let found = call(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "Synthetic249" }),
    )
    .await?;
    assert_eq!(
        found["results"][0]["jar"]["coordinate"],
        format!("{LARGE_GROUP}:synthetic-dependency-249:1.0.0"),
        "{found:#}"
    );
    // Only `get_maven_classpath` writes its classpath files into the project.
    let left = std::fs::read_dir(project.project.join("target/maven-mcp"))?.count();
    assert_eq!(left, 0);

    client.cancel().await?;
    Ok(())
}

/// The counts and the one failure of `verify` and of a focused run of the failing test, written
/// by hand from the sources of `COMPILED_PROJECT`.
fn assert_counts_the_letters_failure(result: &Value, passed: u64) {
    assert_eq!(result["report_status"], "available", "{result:#}");
    assert_eq!(result["report_sources"], json!(["surefire"]), "{result:#}");
    assert_eq!(
        result["summary"],
        json!({ "passed": passed, "failed": 1, "errors": 0, "skipped": 0 }),
        "{result:#}"
    );
    assert_eq!(
        result["failures"].as_array().map(Vec::len),
        Some(1),
        "{result:#}"
    );
    let failure = &result["failures"][0];
    assert_eq!(
        failure["class_name"],
        "org.example.compiled.app.GreeterTest"
    );
    assert_eq!(failure["test_name"], "countsTheLetters");
    assert_eq!(failure["kind"], "failure");
    assert_eq!(failure["source"], "surefire");
    assert_eq!(
        failure["exception_type"],
        "org.opentest4j.AssertionFailedError"
    );
    assert_eq!(failure["message"], "expected: <4> but was: <5>");
    assert_eq!(failure["module"], "app");
    assert_eq!(
        failure["location"],
        json!({ "file": "app/src/test/java/org/example/compiled/app/GreeterTest.java", "line": 18 })
    );
}

/// `run_maven` with the arguments of a run that must succeed; returns its stdout.
async fn run_maven(
    client: &RunningService<RoleClient, ()>,
    project_path: &str,
    arguments: &[&str],
) -> Result<String> {
    let run = call(
        client,
        "run_maven",
        json!({ "project_path": project_path, "arguments": arguments }),
    )
    .await?;
    ensure!(
        run["status"] == "success" && run["exit_code"] == 0 && run["timed_out"] == false,
        "run_maven {arguments:?} failed: {run:#}"
    );
    Ok(run["stdout"]
        .as_str()
        .context("run_maven stdout")?
        .to_owned())
}

/// The `module`, covered and missed lines of every report of `get_jacoco_coverage`.
fn line_coverage(coverage: &Value) -> Vec<(&str, u64, u64)> {
    coverage["reports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|report| {
            let lines = &report["metrics"]["lines"];
            Some((
                report["module"].as_str()?,
                lines["covered"].as_u64()?,
                lines["missed"].as_u64()?,
            ))
        })
        .collect()
}

#[tokio::test]
#[ignore = "needs a pinned real Maven; run scripts/real-maven-smoke.sh"]
async fn real_maven_runs_the_build_test_and_coverage_tools_on_a_compiled_project() -> Result<()> {
    let environment = SmokeEnvironment::from_env()?;
    let project = SmokeProject::compiled(&environment)?;
    let client = connect(&environment, &project).await?;
    let project_path = project.project_path();

    let artifact_id = run_maven(
        &client,
        &project_path,
        &[
            "--non-recursive",
            "--quiet",
            "help:evaluate",
            "-Dexpression=project.artifactId",
            "-DforceStdout",
        ],
    )
    .await?;
    assert_eq!(artifact_id.trim(), "compiled-parent");

    // `core` has no reactor sibling, so its classpath resolves before anything is built.
    let classpath =
        |kind: &str| json!({ "project_path": project_path, "module": "core", "kind": kind });
    assert_eq!(
        artifacts_of(&client, classpath("build")).await?,
        ["org.jspecify:jspecify:1.0.0"]
    );
    let test_classpath = artifacts_of(&client, classpath("test")).await?;
    for artifact in [
        "org.jspecify:jspecify:1.0.0",
        "org.junit.jupiter:junit-jupiter-api:5.14.5",
        "org.junit.jupiter:junit-jupiter-params:5.14.5",
    ] {
        assert!(
            test_classpath.iter().any(|found| found == artifact),
            "{artifact} is missing from {test_classpath:?}"
        );
    }

    // `core` passes and is measured; the failing test of `app` ends the build before the
    // JaCoCo report of `app`.
    let verified = call(
        &client,
        "run_maven_lifecycle",
        json!({ "project_path": project_path, "phase": "verify" }),
    )
    .await?;
    assert_eq!(verified["outcome"], "test_failure", "{verified:#}");
    assert_eq!(verified["run"]["status"], "build_failure");
    assert_eq!(verified["run"]["exit_code"], 1);
    let reactor = verified["reactor_summary"]
        .as_array()
        .context("reactor summary")?
        .iter()
        .map(|module| {
            let name = module["module"].as_str().unwrap_or_default();
            (name.split(' ').next(), module["status"].as_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reactor,
        [
            (Some("compiled-parent"), Some("success")),
            (Some("core"), Some("success")),
            (Some("app"), Some("failure")),
        ],
        "{verified:#}"
    );
    // Five tests in `core`, two in `app`.
    assert_counts_the_letters_failure(&verified, 6);

    let coverage = call(
        &client,
        "get_jacoco_coverage",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(coverage["status"], "available", "{coverage:#}");
    assert_eq!(coverage["missing_modules"], json!(["app"]), "{coverage:#}");

    run_maven(
        &client,
        &project_path,
        &["--batch-mode", "-Dmaven.test.failure.ignore=true", "verify"],
    )
    .await?;
    let coverage = call(
        &client,
        "get_jacoco_coverage",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(coverage["status"], "available", "{coverage:#}");
    assert_eq!(coverage["missing_modules"], json!([]), "{coverage:#}");
    // JaCoCo counts the line of a default constructor: `Greeter` has 3 lines, `Calculator`
    // 6 and `Untested`, which no test calls, 2.
    assert_eq!(
        line_coverage(&coverage),
        [("app", 3, 0), ("core", 6, 2)],
        "{coverage:#}"
    );
    assert_eq!(coverage["project_metrics"]["lines"]["covered"], 9);
    assert_eq!(coverage["project_metrics"]["lines"]["missed"], 2);

    let gaps = call(
        &client,
        "get_jacoco_coverage_gaps",
        json!({ "project_path": project_path, "limit": 1 }),
    )
    .await?;
    assert_eq!(gaps["status"], "available", "{gaps:#}");
    assert_eq!(gaps["incomplete"], true, "{gaps:#}");
    let gap = &gaps["gaps"][0];
    assert_eq!(gap["module"], "core", "{gaps:#}");
    assert_eq!(gap["package_name"], "org.example.compiled.core");
    assert_eq!(gap["class_name"], "org.example.compiled.core.Untested");
    assert_eq!(gap["line"]["covered"], 0);
    assert_eq!(gap["line"]["missed"], 2);

    let classes = call(
        &client,
        "list_maven_test_classes",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(classes["source"], "classes", "{classes:#}");
    assert_eq!(classes["truncated"], false);
    assert_eq!(
        classes["results"],
        json!([
            "org.example.compiled.app.GreeterTest",
            "org.example.compiled.core.CalculatorTest",
            "org.example.compiled.core.CalculatorTest$Parsing",
        ])
    );

    // The plain, the three parameterized and the nested test.
    let passed = call(
        &client,
        "run_maven_test",
        json!({ "project_path": project_path, "test_class": "CalculatorTest", "module": "core" }),
    )
    .await?;
    assert_eq!(passed["report_status"], "available", "{passed:#}");
    assert_eq!(passed["tests_executed"], 5, "{passed:#}");
    assert_eq!(
        passed["summary"],
        json!({ "passed": 5, "failed": 0, "errors": 0, "skipped": 0 })
    );
    assert_eq!(passed["failures"], json!([]));
    assert_eq!(passed["build"]["outcome"], "success", "{passed:#}");

    // `app` needs its sibling, which `also_make` builds in the same run.
    let failed = call(
        &client,
        "run_maven_test",
        json!({
            "project_path": project_path,
            "test_class": "GreeterTest",
            "test_method": "countsTheLetters",
            "module": "app",
            "also_make": true,
        }),
    )
    .await?;
    assert_eq!(failed["build"]["outcome"], "test_failure", "{failed:#}");
    assert_eq!(failed["build"]["run"]["status"], "build_failure");
    assert_eq!(failed["tests_executed"], 1);
    assert_counts_the_letters_failure(&failed, 0);

    client.cancel().await?;
    Ok(())
}
