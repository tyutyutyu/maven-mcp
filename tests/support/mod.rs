#![allow(dead_code)]

use std::{
    fs::File,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use rmcp::{
    ClientHandler, RoleClient, ServiceExt,
    service::RunningService,
    transport::{ConfigureCommandExt, TokioChildProcess},
};
use tempfile::TempDir;
use zip::{ZipWriter, write::SimpleFileOptions};

pub mod calls;
pub mod debug_log;
pub mod project;
pub mod requests;

pub struct TestServer {
    repository: TempDir,
    /// Private on-disk index cache shared by every process of this server; persistence is
    /// off unless a test enables it with [`PERSISTENT_INDEX_CACHE`].
    index_cache: TempDir,
    trusted_project_directory: Option<TempDir>,
    project_path: Option<PathBuf>,
    jenv_root: Option<TempDir>,
    inherited_java_home: Option<TempDir>,
}

impl TestServer {
    pub async fn start() -> Result<Self> {
        Ok(Self {
            repository: fixture_repository()?,
            trusted_project_directory: None,
            project_path: None,
            jenv_root: None,
            inherited_java_home: None,
            index_cache: TempDir::new()?,
        })
    }

    #[allow(dead_code)]
    pub async fn start_with_project() -> Result<Self> {
        Self::start_with_project_fixture(false).await
    }

    pub async fn start_with_repository_inspection_project() -> Result<Self> {
        Self::start_with_project_fixture(true).await
    }

    async fn start_with_project_fixture(include_inspection_fixtures: bool) -> Result<Self> {
        let repository = fixture_repository()?;
        let trusted_project_directory = TempDir::new()?;
        let project_path = trusted_project_directory
            .path()
            .join("nested/projects/fixture-project");
        fixture_project(&project_path, include_inspection_fixtures)?;
        let execution_repository = project_path.join("execution-repository");
        std::fs::create_dir(&execution_repository)?;
        fixture_execution_repository(&execution_repository, include_inspection_fixtures)?;
        Ok(Self {
            repository,
            trusted_project_directory: Some(trusted_project_directory),
            project_path: Some(project_path),
            jenv_root: None,
            inherited_java_home: None,
            index_cache: TempDir::new()?,
        })
    }

    /// Adds JARs whose classfile variants differ by Java version: `multi-release:1.0`
    /// (flagged, base plus 11 and 17), `multi-release:2.0` (base only) and
    /// `plain-release:1.0` (same layout as 1.0 but without the manifest flag).
    pub async fn start_with_multi_release_project() -> Result<Self> {
        let server = Self::start_with_project().await?;
        let project_path = server
            .project_path
            .as_ref()
            .context("test server has no project")?;
        std::fs::write(project_path.join(".multi-release-fixture"), "enabled\n")?;
        fixture_multi_release_jars(&project_path.join("execution-repository"))?;
        Ok(server)
    }

    /// The repository inspection project with version 1 of the corpus API on the classpath and
    /// both versions in the repository (see [`install_api_corpus`]).
    #[allow(dead_code)]
    pub async fn start_with_api_corpus_project() -> Result<Self> {
        let server = Self::start_with_repository_inspection_project().await?;
        let project_path = server
            .project_path
            .as_ref()
            .context("test server has no project")?;
        install_api_corpus(&project_path.join("execution-repository"))?;
        std::fs::write(project_path.join(".api-corpus-fixture"), "enabled\n")?;
        Ok(server)
    }

    /// A project whose classpath is the checked-in `javac` and `kotlinc` corpus, installed by
    /// [`install_classfile_corpus`].
    pub async fn start_with_classfile_corpus_project() -> Result<Self> {
        Self::start_with_installed_classpath(install_classfile_corpus).await
    }

    /// A project whose only classpath JAR holds one intact and one corrupt classfile, installed
    /// by [`install_corrupt_classfile_jar`].
    pub async fn start_with_corrupt_classfile_project() -> Result<Self> {
        Self::start_with_installed_classpath(|repository| {
            Ok(vec![install_corrupt_classfile_jar(repository)?])
        })
        .await
    }

    async fn start_with_installed_classpath(
        install: impl FnOnce(&Path) -> Result<Vec<PathBuf>>,
    ) -> Result<Self> {
        let server = Self::start_with_project().await?;
        let project_path = server
            .project_path
            .as_ref()
            .context("test server has no project")?;
        let classpath = install(&project_path.join("execution-repository"))?;
        install_controlled_wrapper(project_path, &classpath)?;
        Ok(server)
    }

    pub async fn start_with_jenv_project() -> Result<Self> {
        let mut server = Self::start_with_project().await?;
        server.jenv_root = Some(fixture_jenv_root()?);
        let project_path = server
            .project_path
            .as_ref()
            .context("test server has no project")?
            .clone();
        server.set_jenv_version(&project_path, "one")?;
        Ok(server)
    }

    pub async fn start_with_inherited_java_project() -> Result<Self> {
        let mut server = Self::start_with_project().await?;
        let java_home = TempDir::new()?;
        let project_path = server
            .project_path
            .as_ref()
            .context("test server has no project")?;
        write_java_asserting_wrapper(project_path, java_home.path())?;
        server.inherited_java_home = Some(java_home);
        Ok(server)
    }

    pub async fn connect(&self) -> Result<RunningService<RoleClient, ()>> {
        self.connect_with_pid().await.map(|(client, _)| client)
    }

    pub async fn connect_with_pid(&self) -> Result<(RunningService<RoleClient, ()>, u32)> {
        self.connect_with_limits(&[]).await
    }

    pub async fn connect_with_limits(
        &self,
        limits: &[(&str, &str)],
    ) -> Result<(RunningService<RoleClient, ()>, u32)> {
        let transport = TokioChildProcess::new(self.server_command(limits))?;
        Self::serve(transport).await
    }

    /// Connects a client whose server replaces every tool result larger than
    /// `response_bytes` with a pageable `deferred_result` marker; `limits` set further
    /// variables, and a later entry wins over an earlier one.
    pub async fn connect_with_response_limit(
        &self,
        response_bytes: usize,
        limits: &[(&str, &str)],
    ) -> Result<RunningService<RoleClient, ()>> {
        let response_bytes = response_bytes.to_string();
        let mut variables = vec![("MAX_MCP_RESPONSE_BYTES", response_bytes.as_str())];
        variables.extend_from_slice(limits);
        self.connect_with_limits(&variables)
            .await
            .map(|(client, _)| client)
    }

    /// Like [`Self::connect_with_limits`], but the server's stderr diagnostics stay readable;
    /// the caller must drain them, or a full pipe blocks the server.
    pub async fn connect_with_stderr(
        &self,
        limits: &[(&str, &str)],
    ) -> Result<(
        RunningService<RoleClient, ()>,
        u32,
        tokio::process::ChildStderr,
    )> {
        let (transport, stderr) = TokioChildProcess::builder(self.server_command(limits))
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let stderr = stderr.context("missing STDIO server stderr")?;
        let (client, process_id) = Self::serve(transport).await?;
        Ok((client, process_id, stderr))
    }

    /// Like [`Self::connect_with_limits`], but `handler` receives what the server sends.
    pub async fn connect_with_handler<H: ClientHandler>(
        &self,
        handler: H,
        limits: &[(&str, &str)],
    ) -> Result<RunningService<RoleClient, H>> {
        let transport = TokioChildProcess::new(self.server_command(limits))?;
        tokio::time::timeout(Duration::from_secs(300), handler.serve(transport))
            .await
            .context("STDIO MCP server startup timed out")?
            .context("STDIO MCP client initialization failed")
    }

    async fn serve(transport: TokioChildProcess) -> Result<(RunningService<RoleClient, ()>, u32)> {
        let process_id = transport.id().context("missing STDIO server process id")?;
        let client = tokio::time::timeout(Duration::from_secs(300), ().serve(transport))
            .await
            .context("STDIO MCP server startup timed out")?
            .context("STDIO MCP client initialization failed")?;
        Ok((client, process_id))
    }

    /// The server process of this fixture, for a test that speaks to it without a client.
    pub fn server_command(&self, limits: &[(&str, &str)]) -> tokio::process::Command {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_maven-mcp")).configure(|command| {
            command
                .env("MAX_RESULTS", "50")
                .env("MAX_SOURCE_BYTES", "1024")
                .env("RUST_LOG", "maven_mcp=warn")
                .env("MAVEN_MCP_CACHE_DIR", self.index_cache.path())
                .env("MAVEN_MCP_INDEX_CACHE", "false")
                .env_remove("MAVEN_EXECUTABLE")
                .env_remove("MAVEN_EXECUTION_NETWORK")
                .env_remove("MAVEN_ALLOW_ARBITRARY_EXECUTION")
                .env_remove("MAVEN_MCP_CHILD_ENVIRONMENT")
                .env_remove("MAVEN_CHILD_ENVIRONMENT_ALLOWLIST")
                .env_remove("MVNW_REPOURL");
            if let (Some(trusted_directory), Some(project_path)) =
                (&self.trusted_project_directory, &self.project_path)
            {
                command
                    .env(
                        "MAVEN_TRUSTED_PROJECT_DIRECTORIES",
                        trusted_directory.path(),
                    )
                    .env(
                        "MAVEN_EXECUTION_REPO_PATH",
                        project_path.join("execution-repository"),
                    )
                    .env("MAVEN_TIMEOUT_SECONDS", "2")
                    .env("MAX_MAVEN_OUTPUT_BYTES", "16384");
            }
            for (name, value) in limits {
                command.env(name, value);
            }
            if let Some(jenv_root) = &self.jenv_root {
                command
                    .arg("--jenv")
                    .env("JENV_ROOT", jenv_root.path())
                    .env("JENV_VERSION", "must-not-override-project")
                    .env("JENV_DIR", "/must-not-override-project")
                    .env_remove("JAVA_HOME")
                    .env("PATH", "/usr/bin:/bin");
            }
            if let Some(java_home) = &self.inherited_java_home {
                command.env("JAVA_HOME", java_home.path()).env(
                    "PATH",
                    format!("{}/bin:/usr/bin:/bin", java_home.path().display()),
                );
            }
        })
    }

    #[allow(dead_code)]
    pub fn repository_path(&self) -> &Path {
        self.repository.path()
    }

    /// The SQLite database of this server's on-disk index cache.
    pub fn index_cache_database(&self) -> PathBuf {
        self.index_cache.path().join("index-v11.sqlite3")
    }

    /// Replaces the source entries of the project-scoped `org.libs:helper:2.0` artifact.
    #[allow(dead_code)]
    pub fn replace_helper_sources(&self, entries: &[(&str, &[u8])]) -> Result<()> {
        let project_path = self
            .project_path
            .as_deref()
            .context("a project fixture is required")?;
        write_jar(
            &project_path.join("execution-repository/org/libs/helper/2.0/helper-2.0-sources.jar"),
            entries,
        )
    }

    /// Replaces the class entries of the project-scoped `org.libs:helper:2.0` artifact.
    pub fn replace_helper_classes(&self, entries: &[(&str, &[u8])]) -> Result<()> {
        let project_path = self
            .project_path
            .as_deref()
            .context("a project fixture is required")?;
        write_jar(
            &project_path.join("execution-repository/org/libs/helper/2.0/helper-2.0.jar"),
            entries,
        )
    }

    pub fn project_path(&self) -> Option<&Path> {
        self.project_path.as_deref()
    }

    pub fn trusted_project_directory(&self) -> Option<&Path> {
        self.trusted_project_directory.as_ref().map(TempDir::path)
    }

    pub fn add_trusted_project(&self, name: &str) -> Result<PathBuf> {
        let trusted_directory = self
            .trusted_project_directory
            .as_ref()
            .context("test server has no trusted project directory")?;
        let project_path = trusted_directory.path().join("additional").join(name);
        fixture_project(&project_path, false)?;
        std::fs::create_dir(project_path.join("execution-repository"))?;
        fixture_execution_repository(&project_path.join("execution-repository"), false)?;
        Ok(project_path)
    }

    /// The variable names, one per line, of the environment the fake jenv was last started with.
    pub fn jenv_child_environment(&self) -> Result<String> {
        let jenv_root = self
            .jenv_root
            .as_ref()
            .context("test server has no jenv root")?;
        Ok(std::fs::read_to_string(
            jenv_root.path().join("child-environment"),
        )?)
    }

    pub fn set_jenv_version(&self, project_path: &Path, version: &str) -> Result<()> {
        let jenv_root = self
            .jenv_root
            .as_ref()
            .context("test server has no jenv root")?;
        std::fs::write(project_path.join(".java-version"), format!("{version}\n"))?;
        write_java_asserting_wrapper(
            project_path,
            &jenv_root.path().join("versions").join(version),
        )
    }
}

fn fixture_jenv_root() -> Result<TempDir> {
    let root = TempDir::new()?;
    for version in ["one", "two"] {
        write_executable(
            &root.path().join("versions").join(version).join("bin/java"),
            "#!/bin/sh\nexit 0\n",
        )?;
    }
    write_executable(
        &root.path().join("bin/jenv"),
        r#"#!/bin/sh
awk 'BEGIN { for (name in ENVIRON) print name }' > "$JENV_ROOT/child-environment"
[ -z "${JENV_VERSION:-}" ] || exit 21
[ -z "${JENV_DIR:-}" ] || exit 22
version=$(sed -n '1p' .java-version)
prefix="$JENV_ROOT/versions/$version"
[ -d "$prefix" ] || exit 23
printf '%s\n' "$prefix"
"#,
    )?;
    Ok(root)
}

fn write_java_asserting_wrapper(project_path: &Path, java_home: &Path) -> Result<()> {
    write_executable(
        &project_path.join("mvnw"),
        &format!(
            "#!/bin/sh\n[ \"$JAVA_HOME\" = '{}' ] || exit 31\ncase \"$PATH\" in \"$JAVA_HOME/bin:\"*) printf '%s\\n' '[INFO] BUILD SUCCESS' ;; *) exit 32 ;; esac\n",
            java_home.display()
        ),
    )
}

/// Replaces the wrapper with one that writes the names of its environment variables, never
/// their values, to `child-environment`.
pub fn install_environment_dumping_wrapper(project: &Path) -> Result<()> {
    write_executable(
        &project.join("mvnw"),
        "#!/bin/sh\nawk 'BEGIN { for (name in ENVIRON) print name }' > child-environment\n",
    )
}

/// Moves `project/relative` into `outside` and leaves a symlink to it at its old path, so that
/// only a guard against the link keeps the content from being used.
pub fn move_behind_outward_symlink(project: &Path, relative: &str, outside: &Path) -> Result<()> {
    let path = project.join(relative);
    let target = outside.join(path.file_name().context("linked entry name")?);
    std::fs::rename(&path, &target)?;
    std::os::unix::fs::symlink(target, path)?;
    Ok(())
}

/// Names a local file as the wrapper's distribution, so that the wrapper needs no download.
fn write_wrapper_properties(root: &Path) -> Result<()> {
    let distribution = root.join(".mvn/wrapper/maven.zip");
    std::fs::write(&distribution, "")?;
    std::fs::write(
        root.join(".mvn/wrapper/maven-wrapper.properties"),
        format!("distributionUrl=file://{}", distribution.display()),
    )?;
    Ok(())
}

fn write_executable(path: &Path, contents: &str) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("executable parent")?)?;
    std::fs::write(path, contents)?;
    let mut permissions = path.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

/// Holds the first Maven child until the test has issued its competing request.
/// Poll intervals only observe markers; elapsed time never releases the child.
/// Server limits that enable the on-disk index cache of a [`TestServer`].
pub const PERSISTENT_INDEX_CACHE: (&str, &str) = ("MAVEN_MCP_INDEX_CACHE", "true");

/// Moves the modification time of every entry below `root` that changed during the last
/// minute an hour into the past, so the on-disk cache treats the fixture as settled (see
/// `maven_mcp::index::SETTLED_AGE`). Entries settled earlier keep their stamp, and every newly
/// settled entry gets a stamp no earlier entry had.
pub fn settle_tree(root: &Path) -> Result<()> {
    let now = std::time::SystemTime::now();
    let recent = now - Duration::from_secs(60);
    let past = now - Duration::from_secs(3600);
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .contents_first(true)
    {
        let entry = entry?;
        if entry.path_is_symlink() || entry.metadata()?.modified()? < recent {
            continue;
        }
        File::open(entry.path())?.set_modified(past)?;
    }
    Ok(())
}

pub struct MavenReportGate {
    directory: PathBuf,
}

impl MavenReportGate {
    pub fn new(project: &Path, body: &str) -> Result<Self> {
        let directory = project.join(".report-gate");
        std::fs::create_dir(&directory)?;
        write_executable(
            &project.join("mvnw"),
            &format!(
                "#!/bin/sh\nset -eu\ntouch .report-gate/started\nwhile [ ! -e .report-gate/release ]; do sleep 0.01; done\n{body}\n"
            ),
        )?;
        Ok(Self { directory })
    }

    pub async fn wait_started(&self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.directory.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("report-producing Maven child did not reach the marker")
    }

    pub fn release(&self) -> Result<()> {
        std::fs::write(self.directory.join("release"), "release")?;
        Ok(())
    }
}

#[allow(dead_code)]
fn fixture_project(root: &Path, include_inspection_fixtures: bool) -> Result<()> {
    std::fs::create_dir_all(root)?;
    std::fs::write(
        root.join("pom.xml"),
        "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>1.0</version><packaging>jar</packaging></project>",
    )?;
    std::fs::create_dir_all(root.join(".mvn/wrapper"))?;
    write_wrapper_properties(root)?;
    // Helper-only projection of tests/fixtures/dependency_tree.txt (other branches pruned).
    // Captured using Apache Maven 3.9.9, maven-dependency-plugin 3.8.1:
    // mvn -s settings.xml -B -ntp -Dmaven.repo.local=<fixture-repository>
    //   org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree -DoutputType=text
    // The other wrapper outputs (classpath, Surefire, effective POM) and the JaCoCo report
    // below are synthetic minimal documents, not Maven captures.
    let wrapper = root.join("mvnw");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    -Doutput=*) output=${arg#-Doutput=} ;;
    -Dtest=*)
      mkdir -p target/surefire-reports
      printf '%s' '<testsuite tests="1" failures="0" errors="0" skipped="0"><testcase classname="org.example.FooTest" name="passes"/></testsuite>' > target/surefire-reports/TEST-org.example.FooTest.xml
      ;;
  esac
done
case " $* " in
  *" help:effective-pom "*)
    if [ -f .effective-pom-fixture.xml ]; then
      cat .effective-pom-fixture.xml > "$output"
    else
      printf '%s' '<project><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>1.0</version><packaging>jar</packaging></project>' > "$output"
    fi
    ;;
  *" dependency:tree "*) printf '%s\n' '[INFO] --- dependency:3.8.1:tree (default-cli) @ fixture-project ---' '[INFO] org.example:fixture-project:jar:1.0' '[INFO] \- org.libs:helper:jar:2.0:compile' ;;
  *" dependency:build-classpath "*)
    classpath="$PWD/execution-repository/org/libs/helper/2.0/helper-2.0.jar"
    if [ -f .repository-inspection-fixture ]; then
      classpath="$classpath:$PWD/execution-repository/org/libs/api-fixture/1.0/api-fixture-1.0.jar:$PWD/execution-repository/org/libs/resource-fixture/1.0/resource-fixture-1.0.jar"
    fi
    if [ -f .api-corpus-fixture ]; then
      classpath="$classpath:$PWD/execution-repository/org/corpus/corpus-api/1/corpus-api-1.jar"
    fi
    if [ -f .multi-release-fixture ]; then
      for jar in multi-release/1.0/multi-release-1.0 multi-release/2.0/multi-release-2.0 plain-release/1.0/plain-release-1.0; do
        classpath="$classpath:$PWD/execution-repository/org/libs/$jar.jar"
      done
    fi
    printf '%s\n' 'Dependencies classpath:' "$classpath"
    ;;
  *) printf '%s\n' '[INFO] BUILD SUCCESS' ;;
esac
"#,
    )?;
    if include_inspection_fixtures {
        std::fs::write(root.join(".repository-inspection-fixture"), "enabled\n")?;
    }
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;
    let test = root.join("src/test/java/org/example/FooTest.java");
    std::fs::create_dir_all(test.parent().context("test source parent")?)?;
    std::fs::write(test, "package org.example; class FooTest {}")?;
    let report = root.join("target/site/jacoco/jacoco.xml");
    std::fs::create_dir_all(report.parent().context("coverage report parent")?)?;
    std::fs::write(
        report,
        r#"<report><package name="org/example"><class name="org/example/Foo"><counter type="LINE" missed="1" covered="9"/></class></package><counter type="LINE" missed="1" covered="9"/></report>"#,
    )?;
    Ok(())
}

fn fixture_repository() -> Result<TempDir> {
    let root = TempDir::new()?;
    let version_one = root.path().join("org/example/demo/1.0");
    let version_two = root.path().join("org/example/demo/2.0");
    let foo_v1 = minimal_class("org/example/Foo");
    let bar = minimal_class("org/example/Bar");
    write_jar(
        &version_one.join("demo-1.0.jar"),
        &[
            ("org/example/Foo.class", &foo_v1),
            ("org/example/Bar.class", &bar),
            ("META-INF/services/example.Service", b"org.example.Foo"),
            (
                "META-INF/spring/org.example.AutoConfiguration.imports",
                b"org.example.Foo",
            ),
            (
                "META-INF/spring.factories",
                b"example.Factory=org.example.Bar",
            ),
            ("native/image.bin", &[0, 159, 146, 150]),
        ],
    )?;
    write_jar(
        &version_one.join("demo-1.0-sources.jar"),
        &[
            (
                "org/example/Foo.java",
                b"package org.example; public class Foo {}",
            ),
            (
                "org/example/Bar.java",
                b"package org.example; public class Bar {}",
            ),
        ],
    )?;
    std::fs::write(
        version_one.join("demo-1.0.pom"),
        r#"<project>
            <modelVersion>4.0.0</modelVersion>
            <groupId>org.example</groupId><artifactId>demo</artifactId><version>1.0</version>
            <properties><java.version>21</java.version></properties>
            <dependencies><dependency>
                <groupId>org.example</groupId><artifactId>helper</artifactId>
                <version>${helper.version}</version><scope>runtime</scope>
            </dependency></dependencies>
        </project>"#,
    )?;
    std::fs::write(version_one.join("demo-1.0.jar.sha1"), "fixture-checksum")?;
    std::fs::write(
        version_one.join("_remote.repositories"),
        "demo-1.0.jar>central=\n",
    )?;
    let foo_v2 = minimal_class("org/example/Foo");
    let inspectable = minimal_class("org/example/Inspectable");
    write_jar(
        &version_two.join("demo-2.0.jar"),
        &[
            ("org/example/Foo.class", &foo_v2),
            ("org/example/Inspectable.class", &inspectable),
        ],
    )?;
    write_jar(
        &version_two.join("demo-2.0-sources.jar"),
        &[(
            "org/example/Foo.java",
            b"package org.example; public class Foo { int version = 2; }",
        )],
    )?;
    Ok(root)
}

fn fixture_execution_repository(root: &Path, include_inspection_fixtures: bool) -> Result<()> {
    let version = root.join("org/libs/helper/2.0");
    let fixture_class = minimal_class("org/example/Foo");
    let scoped_only = minimal_class("org/libs/ScopedOnly");
    write_jar(
        &version.join("helper-2.0.jar"),
        &[
            ("org/example/Foo.class", &fixture_class),
            ("org/libs/ScopedOnly.class", &scoped_only),
        ],
    )?;
    write_jar(
        &version.join("helper-2.0-sources.jar"),
        &[(
            "org/example/Foo.java",
            b"package org.example; public class Foo { int scoped = 2; }",
        )],
    )?;
    std::fs::write(
        version.join("helper-2.0.pom"),
        r#"<project>
            <modelVersion>4.0.0</modelVersion>
            <groupId>org.libs</groupId><artifactId>helper</artifactId><version>2.0</version>
        </project>"#,
    )?;
    if !include_inspection_fixtures {
        return Ok(());
    }

    let resource_version = root.join("org/libs/resource-fixture/1.0");
    write_jar(
        &resource_version.join("resource-fixture-1.0.jar"),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\nImplementation-Title: resource-fixture\n",
            ),
            (
                "META-INF/services/org.example.Service",
                b"org.example.Provider\n",
            ),
            (
                "config/inspection.properties",
                b"feature.provider=org.example.Provider\n",
            ),
        ],
    )?;
    std::fs::write(
        resource_version.join("resource-fixture-1.0.pom"),
        "<project><modelVersion>4.0.0</modelVersion><groupId>org.libs</groupId><artifactId>resource-fixture</artifactId><version>1.0</version><packaging>jar</packaging></project>",
    )?;
    std::fs::write(
        resource_version.join("resource-fixture-1.0.jar.sha1"),
        "fixture-checksum",
    )?;
    std::fs::write(
        resource_version.join("resource-fixture-1.0.jar.lastUpdated"),
        "lookup=fixture\n",
    )?;
    std::fs::write(
        resource_version.join("_remote.repositories"),
        "resource-fixture-1.0.jar>central=\n",
    )?;

    for (artifact_version, class_path, class_name) in [
        ("1.0", "org/example/api/LegacyApi.class", "LegacyApi"),
        ("2.0", "org/example/api/CurrentApi.class", "CurrentApi"),
    ] {
        let artifact_directory = root.join(format!("org/libs/api-fixture/{artifact_version}"));
        let class_file = minimal_class(&format!("org/example/api/{class_name}"));
        write_jar(
            &artifact_directory.join(format!("api-fixture-{artifact_version}.jar")),
            &[(class_path, &class_file)],
        )?;
        std::fs::write(
            artifact_directory.join(format!("api-fixture-{artifact_version}.pom")),
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>org.libs</groupId><artifactId>api-fixture</artifactId><version>{artifact_version}</version><packaging>jar</packaging></project>"
            ),
        )?;
    }
    Ok(())
}

/// The corpus JARs of `tests/fixtures/classfiles/jars/` as repository artifact, version and
/// file name; all of them belong to the group `org.corpus`.
const CORPUS_JARS: [(&str, &str, &str); 5] = [
    ("corpus-java", "8", "corpus-java8.jar"),
    ("corpus-java", "17", "corpus-java17.jar"),
    ("corpus-java", "21", "corpus-java21.jar"),
    ("corpus-java", "25", "corpus-java25.jar"),
    ("corpus-kotlin", "1.0", "corpus-kotlin.jar"),
];

fn classfile_corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/classfiles")
}

fn corpus_artifact(repository: &Path, artifact: &str, version: &str) -> Result<PathBuf> {
    let directory = repository.join(format!("org/corpus/{artifact}/{version}"));
    std::fs::create_dir_all(&directory)?;
    std::fs::write(
        directory.join(format!("{artifact}-{version}.pom")),
        format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>org.corpus</groupId><artifactId>{artifact}</artifactId><version>{version}</version></project>"
        ),
    )?;
    Ok(directory.join(format!("{artifact}-{version}.jar")))
}

/// Installs the compiled corpus into `repository` as `org.corpus:corpus-java:{8,17,21,25}` and
/// `org.corpus:corpus-kotlin:1.0` and returns the installed JARs.
pub fn install_classfile_corpus(repository: &Path) -> Result<Vec<PathBuf>> {
    CORPUS_JARS
        .iter()
        .map(|(artifact, version, file)| {
            let jar = corpus_artifact(repository, artifact, version)?;
            std::fs::copy(classfile_corpus().join("jars").join(file), &jar)
                .with_context(|| format!("cannot install the corpus JAR {file}"))?;
            Ok(jar)
        })
        .collect()
}

/// Installs the two versions of the corpus API as `org.corpus:corpus-api:{1,2}` and returns
/// the JAR of version 1.
fn install_api_corpus(repository: &Path) -> Result<PathBuf> {
    for version in ["1", "2"] {
        let jar = corpus_artifact(repository, "corpus-api", version)?;
        std::fs::copy(
            classfile_corpus().join(format!("jars/corpus-api-v{version}.jar")),
            jar,
        )
        .with_context(|| format!("cannot install version {version} of the corpus API"))?;
    }
    Ok(repository.join("org/corpus/corpus-api/1/corpus-api-1.jar"))
}

/// Installs `org.corpus:corpus-corrupt:1.0`: the corpus `Greeter` and, as `Box`, only the first
/// half of its classfile, which no parser accepts.
pub fn install_corrupt_classfile_jar(repository: &Path) -> Result<PathBuf> {
    let classes = classfile_corpus().join("compiled/java17/org/corpus");
    let intact = std::fs::read(classes.join("Greeter.class"))?;
    let truncated = std::fs::read(classes.join("Box.class"))?;
    let jar = corpus_artifact(repository, "corpus-corrupt", "1.0")?;
    write_jar(
        &jar,
        &[
            ("org/corpus/Box.class", &truncated[..truncated.len() / 2]),
            ("org/corpus/Greeter.class", &intact),
        ],
    )?;
    Ok(jar)
}

type JarEntries<'a> = Vec<(&'a str, &'a [u8])>;

fn fixture_multi_release_jars(root: &Path) -> Result<()> {
    let shape = |super_class, field| variant_class("org/mr/Shape", super_class, field);
    let base = shape("java/lang/Object", "baseval");
    let java11 = shape("java/lang/Number", "java11x");
    let java17 = shape("java/lang/Number", "java17x");
    let version_only = minimal_class("org/mr/VersionOnly");
    let manifest: (&str, &[u8]) = (
        "META-INF/MANIFEST.MF",
        b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n\r\n",
    );
    let java17_entry = ("META-INF/versions/17/org/mr/Shape.class", java17.as_slice());
    let layouts: [(&str, &str, JarEntries); 3] = [
        (
            "multi-release",
            "1.0",
            vec![
                manifest,
                ("org/mr/Shape.class", &base),
                ("META-INF/versions/11/org/mr/Shape.class", &java11),
                java17_entry,
                (
                    "META-INF/versions/17/org/mr/VersionOnly.class",
                    &version_only,
                ),
            ],
        ),
        ("multi-release", "2.0", vec![("org/mr/Shape.class", &base)]),
        (
            "plain-release",
            "1.0",
            vec![
                ("org/mr/Shape.class", &base),
                ("META-INF/versions/11/org/mr/Shape.class", &java11),
                java17_entry,
                (
                    "META-INF/versions/17/org/mr/VersionOnly.class",
                    &version_only,
                ),
            ],
        ),
    ];
    for (artifact, version, entries) in layouts {
        let directory = root.join(format!("org/libs/{artifact}/{version}"));
        write_jar(
            &directory.join(format!("{artifact}-{version}.jar")),
            &entries,
        )?;
        std::fs::write(
            directory.join(format!("{artifact}-{version}.pom")),
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>org.libs</groupId><artifactId>{artifact}</artifactId><version>{version}</version><packaging>jar</packaging></project>"
            ),
        )?;
    }
    Ok(())
}

/// Public class with the given `(name, descriptor)` fields and methods, without code.
pub fn member_class(
    class_name: &str,
    fields: &[(&str, &str)],
    methods: &[(&str, &str)],
) -> Vec<u8> {
    fn push_u16(bytes: &mut Vec<u8>, value: usize) {
        let value = u16::try_from(value).expect("test class values should fit in u16");
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    fn push_utf8(bytes: &mut Vec<u8>, value: &str) {
        bytes.push(1);
        push_u16(bytes, value.len());
        bytes.extend_from_slice(value.as_bytes());
    }

    let members = fields.iter().chain(methods).collect::<Vec<_>>();
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 5 + members.len() * 2);
    push_utf8(&mut bytes, class_name); // #1
    bytes.push(7); // #2 class #1
    push_u16(&mut bytes, 1);
    push_utf8(&mut bytes, "java/lang/Object"); // #3
    bytes.push(7); // #4 class #3
    push_u16(&mut bytes, 3);
    for (name, descriptor) in &members {
        push_utf8(&mut bytes, name);
        push_utf8(&mut bytes, descriptor);
    }
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, 0); // interfaces
    let mut member_index = 0;
    for count in [fields.len(), methods.len()] {
        push_u16(&mut bytes, count);
        for _ in 0..count {
            push_u16(&mut bytes, 0x0001);
            push_u16(&mut bytes, 5 + member_index * 2);
            push_u16(&mut bytes, 6 + member_index * 2);
            push_u16(&mut bytes, 0);
            member_index += 1;
        }
    }
    push_u16(&mut bytes, 0); // class attributes
    bytes
}

fn minimal_class(class_name: &str) -> Vec<u8> {
    variant_class(class_name, "java/lang/Object", "value")
}

/// Public class with one public `int` field; superclass and field name select the variant.
fn variant_class(class_name: &str, super_class: &str, field_name: &str) -> Vec<u8> {
    fn push_u16(bytes: &mut Vec<u8>, value: u16) {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    fn push_utf8(bytes: &mut Vec<u8>, value: &str) {
        bytes.push(1);
        push_u16(
            bytes,
            u16::try_from(value.len()).expect("test class name should fit in u16"),
        );
        bytes.extend_from_slice(value.as_bytes());
    }
    fn push_class(bytes: &mut Vec<u8>, name_index: u16) {
        bytes.push(7);
        push_u16(bytes, name_index);
    }

    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 7);
    push_utf8(&mut bytes, class_name);
    push_class(&mut bytes, 1);
    push_utf8(&mut bytes, super_class);
    push_class(&mut bytes, 3);
    push_utf8(&mut bytes, field_name);
    push_utf8(&mut bytes, "I");
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 0x0001);
    push_u16(&mut bytes, 5);
    push_u16(&mut bytes, 6);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    bytes
}

pub fn write_jar(path: &Path, entries: &[(&str, &[u8])]) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("JAR path must have a parent")?)?;
    let mut writer = ZipWriter::new(File::create(path)?);
    for (name, content) in entries {
        writer.start_file(*name, SimpleFileOptions::default())?;
        writer.write_all(content)?;
    }
    writer.finish()?;
    Ok(())
}

/// Wrapper whose `dependency:build-classpath` output and timing are driven by marker files in
/// the project: `classpath.txt` (the printed classpath; `classpath-<variant>.txt` when the
/// inherited `CLASSPATH_VARIANT` is set), `gate` (block until removed), `slow`
/// (sleep) and `fail-classpath` (fail the run, after the gate and the sleep so that a failing
/// build has the same window for concurrent requests as a successful one). Every classpath run
/// appends a line to
/// `classpath-runs` and creates `classpath-started`.
#[allow(dead_code)]
pub const CONTROLLED_WRAPPER: &str = r#"#!/bin/sh
case " $* " in
  *" dependency:build-classpath "*)
    echo run >> "$PWD/classpath-runs"
    classpath=$(cat "$PWD/classpath${CLASSPATH_VARIANT:+-$CLASSPATH_VARIANT}.txt")
    : > "$PWD/classpath-started"
    while [ -f "$PWD/gate" ]; do sleep 0.05; done
    if [ -f "$PWD/slow" ]; then sleep 0.5; fi
    if [ -f "$PWD/fail-classpath" ]; then
      printf '%s\n' '[ERROR] classpath resolution failed on purpose' >&2
      exit 1
    fi
    printf '%s\n' 'Dependencies classpath:' "$classpath"
    ;;
  *) printf '%s\n' '[INFO] BUILD SUCCESS' ;;
esac
"#;

#[allow(dead_code)]
pub fn install_controlled_wrapper(project: &Path, classpath: &[PathBuf]) -> Result<()> {
    write_executable(&project.join("mvnw"), CONTROLLED_WRAPPER)?;
    set_controlled_classpath(project, classpath)
}

#[allow(dead_code)]
pub fn set_controlled_classpath(project: &Path, classpath: &[PathBuf]) -> Result<()> {
    let classpath = classpath
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    std::fs::write(project.join("classpath.txt"), classpath)?;
    Ok(())
}

#[allow(dead_code)]
pub fn controlled_classpath_runs(project: &Path) -> usize {
    std::fs::read_to_string(project.join("classpath-runs")).map_or(0, |runs| runs.lines().count())
}

/// A classpath JAR that is a named pipe: indexing it blocks in `open` until [`Self::release`]
/// attaches a writer, which makes the blocking index work deterministically controllable.
#[allow(dead_code)]
pub struct BlockedJar {
    path: PathBuf,
    /// Where [`Self::replace_with_regular_jar`] moves the pipe; readers blocked on it stay
    /// blocked until they are released there.
    parked: PathBuf,
}

const BLOCKED_JAR_DEADLINE: Duration = Duration::from_secs(10);

#[allow(dead_code)]
impl BlockedJar {
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn fifo(&self) -> &Path {
        if self.parked.exists() {
            &self.parked
        } else {
            &self.path
        }
    }

    /// Lets the readers that wait in `open` continue; they then find an empty, malformed
    /// archive and skip it. Fails when no reader attaches before the deadline. The writer is
    /// opened without blocking, so no thread stays parked when nobody reads.
    pub async fn release(&self) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        let deadline = tokio::time::Instant::now() + BLOCKED_JAR_DEADLINE;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(self.fifo())
            {
                Ok(_writer) => return Ok(()),
                Err(error) if error.raw_os_error() == Some(nix::libc::ENXIO) => {
                    anyhow::ensure!(
                        tokio::time::Instant::now() < deadline,
                        "no reader was waiting for the blocked JAR"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Replaces the pipe with a regular, non-blocking JAR so later builds do not wait. Readers
    /// already blocked on the pipe stay blocked until [`Self::release`].
    pub fn replace_with_regular_jar(&self) -> Result<()> {
        std::fs::rename(&self.path, &self.parked)?;
        write_class_jar(&self.path, &["org/t/BlockedOne".to_owned()])
    }
}

/// Number of threads of process `pid` that wait in `open` for the writer of a named pipe.
///
/// The server cannot report that a thread is blocked, so this and [`wait_for_blocked_openers`]
/// read the kernel wait channel (`/proc/<pid>/task/*/wchan`). Its value is the name of a Linux
/// kernel function, `wait_for_partner` (`fs/pipe.c`) and `__break_lease` (`fs/locks.c`), not a
/// stable interface: a kernel that renames or inlines one of them, or that hides kernel symbols
/// (without `CONFIG_KALLSYMS`, `wchan` reads `0`), makes every such wait time out. That failure
/// means the channel name must be checked on that kernel, not that the server is wrong.
#[allow(dead_code)]
pub fn blocked_fifo_readers(pid: u32) -> Result<usize> {
    waiting_threads(pid, FIFO_OPEN_WAIT)
}

/// The kernel wait channel of a FIFO `open` without a partner.
const FIFO_OPEN_WAIT: &str = "wait_for_partner";

/// Number of threads of process `pid` that sleep in the kernel wait channel `channel`.
fn waiting_threads(pid: u32, channel: &str) -> Result<usize> {
    let mut waiting = 0;
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        if std::fs::read_to_string(task?.path().join("wchan"))
            .is_ok_and(|current| current.trim() == channel)
        {
            waiting += 1;
        }
    }
    Ok(waiting)
}

async fn wait_for_waiting_threads(pid: u32, channel: &str, count: usize) -> Result<()> {
    let deadline = tokio::time::Instant::now() + BLOCKED_JAR_DEADLINE;
    loop {
        let waiting = waiting_threads(pid, channel)?;
        if waiting >= count {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{waiting} of {count} server threads wait in {channel} (a Linux kernel function name; \
             see `blocked_fifo_readers` if the kernel changed)"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until `count` threads of process `pid` are blocked opening a [`BlockedJar`].
#[allow(dead_code)]
pub async fn wait_for_blocked_fifo_readers(pid: u32, count: usize) -> Result<()> {
    wait_for_waiting_threads(pid, FIFO_OPEN_WAIT, count).await
}

/// A write lease on a file: until it is dropped, every other process that opens the file
/// waits in `open`, while reading its metadata stays possible. The kernel breaks the lease
/// after `/proc/sys/fs/lease-break-time` seconds (45 by default).
#[allow(dead_code)]
pub struct BlockedOpens(#[allow(dead_code)] std::fs::File);

/// Takes a [`BlockedOpens`] lease on `path`, which no process may have open meanwhile.
#[allow(dead_code)]
pub async fn block_opens(path: &Path) -> Result<BlockedOpens> {
    use std::os::fd::AsRawFd;

    // A process that opens the leased file signals the holder with SIGIO, whose default
    // action would end the test process.
    // SAFETY: ignoring a signal installs no handler code.
    unsafe {
        nix::sys::signal::signal(
            nix::sys::signal::Signal::SIGIO,
            nix::sys::signal::SigHandler::SigIgn,
        )
    }?;
    let file = std::fs::File::open(path)?;
    let deadline = tokio::time::Instant::now() + BLOCKED_JAR_DEADLINE;
    loop {
        // SAFETY: `file` owns the descriptor, and F_SETLEASE takes an integer argument.
        let status = unsafe {
            nix::libc::fcntl(file.as_raw_fd(), nix::libc::F_SETLEASE, nix::libc::F_WRLCK)
        };
        if status == 0 {
            return Ok(BlockedOpens(file));
        }
        // A child forked by a concurrent test may hold the writing descriptor until it execs.
        let error = std::io::Error::last_os_error();
        anyhow::ensure!(
            error.kind() == std::io::ErrorKind::WouldBlock
                && tokio::time::Instant::now() < deadline,
            "cannot lease {}: {error}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until `count` threads of process `pid` are blocked opening a [`BlockedOpens`] file.
#[allow(dead_code)]
pub async fn wait_for_blocked_openers(pid: u32, count: usize) -> Result<()> {
    wait_for_waiting_threads(pid, "__break_lease", count).await
}

/// Opens the named pipe `path` for writing as soon as a reader has it open, without ever
/// blocking when there is none.
#[allow(dead_code)]
pub async fn open_read_pipe(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let deadline = tokio::time::Instant::now() + BLOCKED_JAR_DEADLINE;
    loop {
        let opened = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path);
        match opened {
            Ok(writer) => return Ok(writer),
            // Not created yet, or nobody reads it yet.
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(nix::libc::ENXIO) =>
            {
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "no reader opened the pipe"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Makes the project's classpath `alpha` (a normal JAR) plus a [`BlockedJar`]; the project
/// needs a controlled wrapper afterwards, which this installs.
#[allow(dead_code)]
pub fn install_blocked_classpath(project: &Path) -> Result<BlockedJar> {
    let repository = project.join("execution-repository/org/t");
    let alpha = repository.join("alpha/1.0/alpha-1.0.jar");
    write_class_jar(&alpha, &["org/t/AlphaOne".to_owned()])?;
    let blocked = repository.join("blocked/1.0/blocked-1.0.jar");
    std::fs::create_dir_all(blocked.parent().context("blocked jar has a parent")?)?;
    let status = std::process::Command::new("mkfifo")
        .arg(&blocked)
        .status()?;
    anyhow::ensure!(status.success(), "mkfifo failed");
    install_controlled_wrapper(project, &[alpha, blocked.clone()])?;
    Ok(BlockedJar {
        parked: blocked.with_extension("parked"),
        path: blocked,
    })
}

/// Writes a JAR with one public empty class per name (`org/example/Name`).
#[allow(dead_code)]
pub fn write_class_jar(path: &Path, class_names: &[String]) -> Result<()> {
    let classes = class_names
        .iter()
        .map(|name| (format!("{name}.class"), minimal_class(name)))
        .collect::<Vec<_>>();
    let entries = classes
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect::<Vec<_>>();
    write_jar(path, &entries)
}

/// Writes a JAR with one public class per `(name, super class, interfaces)` entry, all in
/// internal (slash-separated) form, for type hierarchy fixtures.
#[allow(dead_code)]
pub fn write_hierarchy_jar(path: &Path, classes: &[(&str, &str, &[&str])]) -> Result<()> {
    let classes = classes
        .iter()
        .map(|(name, super_class, interfaces)| {
            (
                format!("{name}.class"),
                hierarchy_class(name, super_class, interfaces),
            )
        })
        .collect::<Vec<_>>();
    let entries = classes
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect::<Vec<_>>();
    write_jar(path, &entries)
}

/// Public class without members that extends `super_class` and implements `interfaces`.
fn hierarchy_class(class_name: &str, super_class: &str, interfaces: &[&str]) -> Vec<u8> {
    fn push_u16(bytes: &mut Vec<u8>, value: u16) {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    fn push_utf8_class(bytes: &mut Vec<u8>, value: &str, utf8_index: u16) {
        bytes.push(1);
        push_u16(
            bytes,
            u16::try_from(value.len()).expect("test class name should fit in u16"),
        );
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(7);
        push_u16(bytes, utf8_index);
    }

    let interface_count = u16::try_from(interfaces.len()).expect("few test interfaces");
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 5 + interface_count * 2);
    push_utf8_class(&mut bytes, class_name, 1); // #1 name, #2 class
    push_utf8_class(&mut bytes, super_class, 3); // #3 name, #4 class
    for (index, interface) in (0u16..).zip(interfaces) {
        push_utf8_class(&mut bytes, interface, 5 + index * 2);
    }
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, interface_count);
    for index in 0..interface_count {
        push_u16(&mut bytes, 6 + index * 2);
    }
    push_u16(&mut bytes, 0); // fields
    push_u16(&mut bytes, 0); // methods
    push_u16(&mut bytes, 0); // attributes
    bytes
}

/// Writes one public empty class file per name (`org/example/Name`) below a class directory.
#[allow(dead_code)]
pub fn write_class_directory(directory: &Path, class_names: &[String]) -> Result<()> {
    for name in class_names {
        let path = directory.join(format!("{name}.class"));
        std::fs::create_dir_all(path.parent().context("class file has a parent")?)?;
        std::fs::write(path, minimal_class(name))?;
    }
    Ok(())
}

/// A project whose classpath holds `org.slf4j:slf4j-api:2.0.9` followed by an
/// unrelated `org.example:unrelated:1.0` without a sources JAR, next to a control
/// `slf4j-api:9.9` in the same local repository but outside the classpath.
pub struct BenchmarkProject {
    _root: TempDir,
    project_path: PathBuf,
    repository_path: PathBuf,
}

impl BenchmarkProject {
    pub const CONTROL_JAR: &'static str = "slf4j-api-9.9.jar";
    const UNRELATED_JAR: &'static str = "org/example/unrelated/1.0/unrelated-1.0.jar";

    pub fn new() -> Result<Self> {
        let root = TempDir::new()?;
        let base = root.path().canonicalize()?;
        let project_path = base.join("project");
        let repository_path = base.join("repository");
        std::fs::create_dir_all(project_path.join(".mvn/wrapper"))?;
        std::fs::write(
            project_path.join("pom.xml"),
            "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>benchmark-fixture</artifactId><version>1.0</version></project>",
        )?;
        write_wrapper_properties(&project_path)?;
        let wrapper = project_path.join("mvnw");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nprintf '%s\\n' 'Dependencies classpath:' '{}:{}'\n",
                repository_path
                    .join("org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar")
                    .display(),
                repository_path.join(Self::UNRELATED_JAR).display()
            ),
        )?;
        let mut permissions = wrapper.metadata()?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wrapper, permissions)?;

        let logger = minimal_class("org/slf4j/Logger");
        for (version, source) in [
            ("2.0.9", "package org.slf4j;\npublic interface Logger {}\n"),
            (
                "9.9",
                "package org.slf4j;\npublic interface ControlLogger {}\n",
            ),
        ] {
            let directory = repository_path.join(format!("org/slf4j/slf4j-api/{version}"));
            write_jar(
                &directory.join(format!("slf4j-api-{version}.jar")),
                &[("org/slf4j/Logger.class", &logger)],
            )?;
            write_jar(
                &directory.join(format!("slf4j-api-{version}-sources.jar")),
                &[("org/slf4j/Logger.java", source.as_bytes())],
            )?;
        }
        write_jar(
            &repository_path.join(Self::UNRELATED_JAR),
            &[(
                "org/example/Unrelated.class",
                &minimal_class("org/example/Unrelated"),
            )],
        )?;
        Ok(Self {
            _root: root,
            project_path,
            repository_path,
        })
    }

    pub fn project_path(&self) -> &Path {
        &self.project_path
    }

    pub fn repository_path(&self) -> &Path {
        &self.repository_path
    }

    /// Replaces the fake `mvnw` with one that fails classpath resolution.
    pub fn fail_maven(&self) -> Result<()> {
        write_executable(
            &self.project_path.join("mvnw"),
            "#!/bin/sh\necho 'offline artifact missing' >&2\nexit 3\n",
        )
    }
}

/// A wrapper that writes `before-exit` to both streams and leaves a descendant holding
/// the pipes that `redirections` does not redirect. It exits with `exit_code`, or waits for
/// the descendant without one. Owns the recorded processes even when a regression
/// assertion unwinds.
pub struct PipeHolder {
    project: PathBuf,
}

impl PipeHolder {
    pub fn new(project: &Path, redirections: &str, exit_code: Option<i32>) -> Result<Self> {
        let finish = exit_code.map_or_else(|| "wait".to_owned(), |code| format!("exit {code}"));
        let guard = Self {
            project: project.to_owned(),
        };
        write_executable(
            &project.join("mvnw"),
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > holder-parent.pid\necho before-exit\necho before-exit >&2\nsleep 30 {redirections} &\nprintf '%s' \"$!\" > holder-child.pid\n{finish}\n"
            ),
        )?;
        Ok(guard)
    }

    pub async fn wait_started(&self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if self.pid("child").is_some()
                    && self.pid("parent").is_some_and(|pid| !process_is_live(pid))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("pipe holder did not start and its parent exit")
    }

    pub async fn assert_stopped(&self) -> Result<()> {
        let pid = self.pid("child").context("missing descendant PID")?;
        tokio::time::timeout(Duration::from_secs(3), async {
            while process_is_live(pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("pipe-holding descendant survived cleanup")
    }

    fn pid(&self, role: &str) -> Option<i32> {
        std::fs::read_to_string(self.project.join(format!("holder-{role}.pid")))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

pub fn process_is_live(pid: i32) -> bool {
    // An orphan may be a zombie until the host's init reaps it; it cannot run
    // or retain pipe descriptors in that state.
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && stat
            .rsplit_once(") ")
            .is_some_and(|(_, fields)| fields.starts_with('Z'))
    {
        return false;
    }
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

impl Drop for PipeHolder {
    fn drop(&mut self) {
        for role in ["parent", "child"] {
            if let Some(pid) = self.pid(role) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }
}
