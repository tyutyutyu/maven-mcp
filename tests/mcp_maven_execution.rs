//! Maven process execution over STDIO: `run_maven` and its argument policy, the child
//! environment, jenv, trusted directory trees, lifecycle runs, timeouts and serialization.

mod support;

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{arguments, structured};
use support::project::{UNPAGED, assert_contains_all, run_maven_with};

#[tokio::test]
async fn arbitrary_maven_opt_in_preserves_boundaries_and_does_not_inject_flags() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    std::fs::write(
        project.join("mvnw"),
        r#"#!/bin/sh
: > argv.bin
for arg do printf '%s\0' "$arg" >> argv.bin; done
printf '%s\n' '[INFO] BUILD SUCCESS'
"#,
    )?;
    let (client, _) = server.connect_with_limits(&[ARBITRARY_EXECUTION]).await?;
    let argv = vec![
        "clean",
        "install",
        "deploy",
        "org.example:custom-plugin:1.2:goal",
        "-Pcustom,other",
        "-Dmessage=hello world",
        "-Dmessage=second",
        "exec:exec",
        "org.example:custom-plugin:1.2:goal",
        "install:install-file",
        "-Dmaven.ext.class.path=extension.jar",
        "--settings",
        "settings with spaces.xml",
        "-f",
        "../alternate/pom.xml",
        "-pl",
        "core",
        "-am",
        "-U",
        "-X",
        "-Dmaven.repo.local=custom-cache",
        "$(touch shell-substitution)",
        "; touch shell-semicolon",
        "*.xml",
        "",
        "line\nbreak",
        "árvíztűrő",
    ];
    for expected in [
        argv,
        vec!["--version"],
        vec!["--offline", "package"],
        vec![],
    ] {
        let result = structured(
            client
                .call_tool(
                    CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                        "project_path": project.display().to_string(),
                        "arguments": expected
                    }))),
                )
                .await?,
        );
        assert_eq!(result["status"], "success", "{result:#}");
        assert_eq!(result["exit_code"], 0);
        let expected_bytes: Vec<u8> = expected
            .iter()
            .flat_map(|arg| arg.bytes().chain(std::iter::once(0)))
            .collect();
        assert_eq!(std::fs::read(project.join("argv.bin"))?, expected_bytes);
        assert!(!project.join("shell-substitution").exists());
        assert!(!project.join("shell-semicolon").exists());
    }
    client.cancel().await?;
    Ok(())
}

const ARBITRARY_EXECUTION: (&str, &str) = ("MAVEN_ALLOW_ARBITRARY_EXECUTION", "true");

/// A wrapper that records the arguments of its last run.
const ARGUMENT_RECORDING_WRAPPER: &str =
    "#!/bin/sh\n: > argv.bin\nfor arg do printf '%s\\0' \"$arg\" >> argv.bin; done\n";

fn recorded_arguments(project: &Path) -> Result<Vec<String>> {
    Ok(std::fs::read_to_string(project.join("argv.bin"))?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

#[tokio::test]
async fn arbitrary_maven_applies_the_network_and_repository_settings() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    std::fs::write(project.join("mvnw"), ARGUMENT_RECORDING_WRAPPER)?;
    let repository = format!(
        "-Dmaven.repo.local={}",
        project
            .join("execution-repository")
            .canonicalize()?
            .display()
    );
    let allowed = [
        "clean",
        "verify",
        "install",
        "dependency:tree",
        "-DskipTests",
        "-Pcustom",
        "-pl",
        "core",
        "-am",
        "-fae",
    ];

    let client = server.connect().await?;
    let result = structured(run_maven_with(&client, project, &allowed).await?);
    assert_eq!(result["status"], "success", "{result:#}");
    let mut expected = vec!["--offline", repository.as_str()];
    expected.extend(allowed);
    assert_eq!(recorded_arguments(project)?, expected);
    client.cancel().await?;

    let (client, _) = server
        .connect_with_limits(&[("MAVEN_EXECUTION_NETWORK", "true")])
        .await?;
    let result = structured(run_maven_with(&client, project, &["compile"]).await?);
    assert_eq!(result["status"], "success", "{result:#}");
    assert_eq!(
        recorded_arguments(project)?,
        [repository.as_str(), "compile"]
    );
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn arbitrary_maven_refuses_new_roots_and_programs_without_the_opt_in() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    std::fs::write(project.join("mvnw"), ARGUMENT_RECORDING_WRAPPER)?;
    let client = server.connect().await?;

    for (argv, rejected) in [
        (&["-f", "other/pom.xml"][..], "-f"),
        (&["--file=other/pom.xml"], "--file=other/pom.xml"),
        (&["-s", "settings.xml"], "-s"),
        (&["--settings", "settings.xml"], "--settings"),
        (&["-gs", "settings.xml"], "-gs"),
        (
            &["--global-settings=settings.xml"],
            "--global-settings=settings.xml",
        ),
        (&["-t", "toolchains.xml"], "-t"),
        (&["--toolchains", "toolchains.xml"], "--toolchains"),
        (&["-af", "options.txt", "compile"], "-af"),
        (&["--at-file", "options.txt", "compile"], "--at-file"),
        (&["--at-file=options.txt"], "--at-file=options.txt"),
        (
            &["-Dmaven.repo.local=/tmp/other"],
            "-Dmaven.repo.local=/tmp/other",
        ),
        (
            &["-D", "maven.repo.local=/tmp/other"],
            "maven.repo.local=/tmp/other",
        ),
        (
            &["-Dmaven.ext.class.path=x.jar"],
            "-Dmaven.ext.class.path=x.jar",
        ),
        (&["compile", "exec:exec"], "exec:exec"),
        (&["antrun:run"], "antrun:run"),
        (&["install:install-file"], "install:install-file"),
        (&["deploy"], "deploy"),
        (&["deploy:deploy-file"], "deploy:deploy-file"),
        (&["exec:3.5.0:exec"], "exec:3.5.0:exec"),
        (&["deploy-custom:publish"], "deploy-custom:publish"),
        (
            &["-Dmaven.user.home=/tmp/empty", "compile"],
            "-Dmaven.user.home=/tmp/empty",
        ),
    ] {
        let error = run_maven_with(&client, project, argv)
            .await
            .expect_err("a refused argument must be a protocol error")
            .to_string();
        assert_contains_all(&error, &["-32602", "MAVEN_ALLOW_ARBITRARY_EXECUTION=true"]);
        assert!(
            error.contains(&format!("argument {rejected:?}"))
                || error.contains(&format!("argument \\\"{rejected}\\\"")),
            "{argv:?}: {error}"
        );
        assert!(!project.join("argv.bin").exists(), "{argv:?} reached Maven");
    }
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn an_invalid_arbitrary_execution_setting_stops_the_server() -> Result<()> {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_maven-mcp"))
        .env("MAVEN_ALLOW_ARBITRARY_EXECUTION", "yes")
        .env("MAVEN_MCP_INDEX_CACHE", "false")
        .stdin(std::process::Stdio::null())
        .output()
        .await?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("MAVEN_ALLOW_ARBITRARY_EXECUTION must be true, false, 1, or 0")
    );
    Ok(())
}

#[tokio::test]
async fn an_uncached_wrapper_distribution_needs_the_network() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    std::fs::write(project.join("mvnw"), "#!/bin/sh\ntouch child-started\n")?;
    std::fs::write(
        project.join(".mvn/wrapper/maven-wrapper.properties"),
        "distributionUrl=https://example.invalid/apache-maven-3.9.9-bin.zip\n",
    )?;
    let user_home = tempfile::tempdir()?;
    let user_home_path = user_home.path().display().to_string();
    let limits = [("MAVEN_USER_HOME", user_home_path.as_str())];

    let (client, _) = server.connect_with_limits(&limits).await?;
    let error = run_maven_with(&client, project, &["compile"])
        .await
        .expect_err("an uncached distribution must fail")
        .to_string();
    assert_contains_all(
        &error,
        &["distribution is not cached", "MAVEN_EXECUTION_NETWORK=true"],
    );
    assert!(!project.join("child-started").exists());
    client.cancel().await?;

    let (client, _) = server
        .connect_with_limits(&[limits[0], ("MAVEN_EXECUTION_NETWORK", "true")])
        .await?;
    let result = structured(run_maven_with(&client, project, &["compile"]).await?);
    assert_eq!(result["status"], "success", "{result:#}");
    assert!(project.join("child-started").exists());
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn arbitrary_maven_rejects_invalid_requests_and_untrusted_projects() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let other = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    std::fs::write(project.join("mvnw"), "#!/bin/sh\ntouch child-started\n")?;
    let client = server.connect().await?;
    let path = project.display().to_string();
    for request in [
        json!({"project_path": path}),
        json!({"project_path": path, "arguments": "clean install"}),
        json!({"project_path": path, "arguments": [7]}),
        json!({"project_path": path, "arguments": ["bad\u{0}argument"]}),
        json!({"arguments": ["clean"]}),
        json!({"project_path": "relative", "arguments": ["clean"]}),
    ] {
        let response = client
            .call_tool(CallToolRequestParams::new("run_maven").with_arguments(arguments(request)))
            .await;
        match response {
            Ok(result) => assert_eq!(result.is_error, Some(true), "{result:?}"),
            Err(error) => assert!(error.to_string().contains("-32602"), "{error}"),
        }
    }
    let error = client
        .call_tool(
            CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                "project_path": other.project_path().unwrap().display().to_string(),
                "arguments": ["clean"]
            }))),
        )
        .await
        .expect_err("untrusted projects must be rejected");
    assert!(
        error
            .to_string()
            .contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES")
    );
    assert!(!project.join("child-started").exists());
    client.cancel().await?;

    let unconfigured = TestServer::start().await?;
    let client = unconfigured.connect().await?;
    let error = client
        .call_tool(
            CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                "project_path": path, "arguments": ["clean"]
            }))),
        )
        .await
        .expect_err("unconfigured execution must be disabled");
    assert!(
        error
            .to_string()
            .contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES")
    );
    assert!(!project.join("child-started").exists());
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn arbitrary_maven_reports_failure_timeout_and_bounded_redacted_output() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    // The bounded 16 KiB outputs are checked whole, not through result pages.
    let (client, _) = server.connect_with_limits(&[UNPAGED]).await?;
    for (script, status, exit_code, truncated) in [
        (
            "#!/bin/sh\nprintf 'root=%s password=synthetic-value\\n' \"$PWD\" >&2\nexit 23\n",
            "build_failure",
            json!(23),
            false,
        ),
        ("#!/bin/sh\nsleep 30\n", "timeout", Value::Null, false),
        (
            "#!/bin/sh\ni=0\nwhile [ \"$i\" -lt 2000 ]; do printf '%s\\n' 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; printf '%s\\n' 'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy' >&2; i=$((i+1)); done\n",
            "success",
            json!(0),
            true,
        ),
    ] {
        std::fs::write(project.join("mvnw"), script)?;
        let result = structured(
            client
                .call_tool(
                    CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                        "project_path": project.display().to_string(), "arguments": ["custom:goal"]
                    }))),
                )
                .await?,
        );
        assert_eq!(result["status"], status, "{result:#}");
        assert_eq!(result["exit_code"], exit_code);
        assert_eq!(result["timed_out"], status == "timeout");
        assert_eq!(result["stdout_truncated"], truncated);
        assert_eq!(result["stderr_truncated"], truncated);
        if status == "build_failure" {
            let stderr = result["stderr"].as_str().unwrap();
            assert!(stderr.contains("<PROJECT_ROOT>"));
            assert!(!stderr.contains("synthetic-value"));
            assert!(result["redaction_count"].as_u64().unwrap() >= 2);
        }
        assert!(result["stdout"].as_str().unwrap().len() <= 16384);
        assert!(result["stderr"].as_str().unwrap().len() <= 16384);
    }
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn trusted_directory_tree_serializes_maven_execution_across_projects() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let first_project = server.project_path().unwrap().to_owned();
    let second_project = server.add_trusted_project("second-project")?;
    let marker_directory = tempfile::tempdir()?;
    let lock = marker_directory.path().join("maven-running");
    let overlap = marker_directory.path().join("overlap");
    for project in [&first_project, &second_project] {
        let wrapper = project.join("mvnw");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nif [ -e '{lock}' ]; then touch '{overlap}'; fi\ntouch '{lock}'\nsleep 1\nrm -f '{lock}'\nprintf '%s\\n' '[INFO] BUILD SUCCESS'\n",
                lock = lock.display(),
                overlap = overlap.display(),
            ),
        )?;
        let mut permissions = wrapper.metadata()?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wrapper, permissions)?;
    }

    let client = server.connect().await?;
    let first = client.call_tool(
        CallToolRequestParams::new("run_maven_lifecycle").with_arguments(arguments(json!({
            "project_path": first_project.display().to_string(),
            "phase": "compile"
        }))),
    );
    let second = client.call_tool(CallToolRequestParams::new("run_maven").with_arguments(
        arguments(json!({
            "project_path": second_project.display().to_string(),
            "arguments": ["custom:goal", "-Pcustom"]
        })),
    ));
    let (first, second) = tokio::join!(first, second);
    assert_eq!(structured(first?)["outcome"], "success");
    assert_eq!(structured(second?)["status"], "success");
    assert!(
        !overlap.exists(),
        "Maven processes overlapped across trusted projects"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn jenv_java_selection_is_request_scoped_and_reports_resolution_errors() -> Result<()> {
    let server = TestServer::start_with_jenv_project().await?;
    let first_project = server.project_path().unwrap().to_owned();
    let second_project = server.add_trusted_project("second-java-project")?;
    server.set_jenv_version(&second_project, "two")?;
    let client = server.connect().await?;

    for project_path in [&first_project, &second_project] {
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
        assert_eq!(result["outcome"], "success", "{result:#}");
        let arbitrary = structured(
            client
                .call_tool(
                    CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                        "project_path": project_path.display().to_string(),
                        "arguments": ["custom:goal"]
                    }))),
                )
                .await?,
        );
        assert_eq!(arbitrary["status"], "success", "{arbitrary:#}");
    }

    server.set_jenv_version(&first_project, "missing")?;
    let arbitrary = structured(
        client
            .call_tool(
                CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                    "project_path": first_project.display().to_string(),
                    "arguments": ["custom:goal"]
                }))),
            )
            .await?,
    );
    assert_eq!(arbitrary["status"], "runner_error", "{arbitrary:#}");
    let failure = structured(
        client
            .call_tool(
                CallToolRequestParams::new("run_maven_lifecycle").with_arguments(arguments(
                    json!({
                        "project_path": first_project.display().to_string(),
                        "phase": "compile"
                    }),
                )),
            )
            .await?,
    );
    assert_eq!(failure["outcome"], "runner_error");
    assert_eq!(failure["run"]["status"], "runner_error");
    assert!(
        failure["run"]["stderr"]
            .as_str()
            .unwrap()
            .contains("verify .java-version")
    );

    client.cancel().await?;
    Ok(())
}

/// The names of a dump that holds one variable name per line.
fn environment_names(dump: &str) -> BTreeSet<&str> {
    dump.lines().collect()
}

/// Variables planted on the server: `SECRET_TOKEN` stands for a host credential.
const PLANTED_ENVIRONMENT: [(&str, &str); 6] = [
    ("SECRET_TOKEN", "planted-secret"),
    ("CUSTOM_EXACT", "exact"),
    ("CUSTOM_PREFIX_ONE", "prefixed"),
    ("MAVEN_OPTS", "-Xmx64m"),
    ("JAVA_HOME", "/planted/jdk"),
    ("https_proxy", "http://proxy.invalid:3128"),
];

/// The variable names the Maven child of one `run_maven` call saw, with `settings` added to the
/// server environment.
async fn maven_child_environment(settings: &[(&str, &str)]) -> Result<String> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap().to_owned();
    support::install_environment_dumping_wrapper(&project)?;
    let limits = [&PLANTED_ENVIRONMENT[..], settings].concat();
    let (client, _) = server.connect_with_limits(&limits).await?;
    let result = structured(run_maven_with(&client, &project, &["validate"]).await?);
    assert_eq!(result["status"], "success", "{result:#}");
    client.cancel().await?;
    Ok(std::fs::read_to_string(project.join("child-environment"))?)
}

#[tokio::test]
async fn the_maven_child_receives_only_the_allowlisted_environment() -> Result<()> {
    let dump = maven_child_environment(&[]).await?;
    let names = environment_names(&dump);
    for name in ["MAVEN_OPTS", "JAVA_HOME", "PATH", "https_proxy"] {
        assert!(names.contains(name), "{name} is missing");
    }
    for name in [
        "SECRET_TOKEN",
        "CUSTOM_EXACT",
        "CUSTOM_PREFIX_ONE",
        "MAVEN_TRUSTED_PROJECT_DIRECTORIES",
        "MAVEN_EXECUTION_REPO_PATH",
        "MAVEN_TIMEOUT_SECONDS",
        "MAX_RESULTS",
        "RUST_LOG",
    ] {
        assert!(!names.contains(name), "{name} reached Maven");
    }
    Ok(())
}

#[tokio::test]
async fn the_operator_extends_the_child_environment_or_inherits_it() -> Result<()> {
    let extended = maven_child_environment(&[(
        "MAVEN_CHILD_ENVIRONMENT_ALLOWLIST",
        "CUSTOM_EXACT, CUSTOM_PREFIX_*",
    )])
    .await?;
    let names = environment_names(&extended);
    for name in ["CUSTOM_EXACT", "CUSTOM_PREFIX_ONE", "MAVEN_OPTS", "PATH"] {
        assert!(names.contains(name), "{name} is missing");
    }
    assert!(!names.contains("SECRET_TOKEN"));

    let inherited = maven_child_environment(&[("MAVEN_MCP_CHILD_ENVIRONMENT", "inherit")]).await?;
    let names = environment_names(&inherited);
    for name in [
        "SECRET_TOKEN",
        "CUSTOM_EXACT",
        "MAVEN_TRUSTED_PROJECT_DIRECTORIES",
    ] {
        assert!(names.contains(name), "{name} is missing");
    }
    for name in ["MAX_RESULTS", "RUST_LOG", "MAVEN_MCP_CHILD_ENVIRONMENT"] {
        assert!(!names.contains(name), "{name} is a server-only setting");
    }
    Ok(())
}

#[tokio::test]
async fn the_jenv_child_receives_only_the_allowlisted_environment() -> Result<()> {
    let server = TestServer::start_with_jenv_project().await?;
    let project = server.project_path().unwrap().to_owned();
    let (client, _) = server.connect_with_limits(&PLANTED_ENVIRONMENT).await?;
    let result = structured(run_maven_with(&client, &project, &["validate"]).await?);
    assert_eq!(result["status"], "success", "{result:#}");
    client.cancel().await?;

    let dump = server.jenv_child_environment()?;
    let names = environment_names(&dump);
    for name in ["JENV_ROOT", "PATH", "MAVEN_OPTS"] {
        assert!(names.contains(name), "{name} is missing");
    }
    for name in [
        "SECRET_TOKEN",
        "CUSTOM_EXACT",
        "JENV_VERSION",
        "JENV_DIR",
        "MAVEN_TRUSTED_PROJECT_DIRECTORIES",
    ] {
        assert!(!names.contains(name), "{name} reached jenv");
    }
    Ok(())
}

#[tokio::test]
async fn an_invalid_child_environment_setting_stops_the_server() -> Result<()> {
    for (name, value) in [
        ("MAVEN_MCP_CHILD_ENVIRONMENT", "all"),
        ("MAVEN_CHILD_ENVIRONMENT_ALLOWLIST", "*"),
        ("MAVEN_CHILD_ENVIRONMENT_ALLOWLIST", "TOKEN=value"),
    ] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_maven-mcp"))
            .env(name, value)
            .env("MAVEN_MCP_INDEX_CACHE", "false")
            .stdin(std::process::Stdio::null())
            .output()
            .await?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{name}={value}");
        assert!(
            stderr.contains(&format!("{name} must be")),
            "{name}={value}: {stderr}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn disabled_jenv_mode_preserves_the_inherited_java_environment() -> Result<()> {
    let server = TestServer::start_with_inherited_java_project().await?;
    let client = server.connect().await?;
    let result = structured(
        client
            .call_tool(
                CallToolRequestParams::new("run_maven_lifecycle").with_arguments(arguments(
                    json!({
                        "project_path": server.project_path().unwrap().display().to_string(),
                        "phase": "compile"
                    }),
                )),
            )
            .await?,
    );

    assert_eq!(result["outcome"], "success", "{result:#}");
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn project_operations_require_a_configured_trusted_directory() -> Result<()> {
    let unconfigured_server = TestServer::start().await?;
    let candidate_project = TestServer::start_with_project().await?;
    let client = unconfigured_server.connect().await?;

    let error = client
        .call_tool(
            CallToolRequestParams::new("inspect_maven_project").with_arguments(arguments(json!({
                "project_path": candidate_project.project_path().unwrap().display().to_string()
            }))),
        )
        .await
        .expect_err("Maven operations must require a configured trusted directory");
    assert!(
        error
            .to_string()
            .contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES")
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn maven_lifecycle_reports_build_failure_and_timeout_through_stdio() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap().to_owned();
    let wrapper = project_path.join("mvnw");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nprintf '%s\\n' '[ERROR] build failed' >&2\nexit 1\n",
    )?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;

    let client = server.connect().await?;
    let failure = structured(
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
    assert_eq!(failure["outcome"], "build_failure");
    assert_eq!(failure["run"]["exit_code"], 1);

    std::fs::write(&wrapper, "#!/bin/sh\nsleep 3\n")?;
    let mut permissions = wrapper.metadata()?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions)?;
    let timeout = structured(
        client
            .call_tool(
                CallToolRequestParams::new("run_maven_lifecycle").with_arguments(arguments(
                    json!({
                        "project_path": project_path.display().to_string(),
                        "phase": "verify"
                    }),
                )),
            )
            .await?,
    );
    assert_eq!(timeout["outcome"], "timeout");
    assert_eq!(timeout["run"]["timed_out"], true);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn pipe_holders_are_stopped_after_a_grace_period_and_keep_the_maven_exit_status() -> Result<()>
{
    use std::time::Duration;

    for (redirections, exit_code, status) in [
        ("", 3, "build_failure"),
        (">/dev/null", 3, "build_failure"),
        ("2>/dev/null", 0, "success"),
    ] {
        let server = TestServer::start_with_project().await?;
        let project = server.project_path().unwrap();
        let holder = support::PipeHolder::new(project, redirections, Some(exit_code))?;
        let other = server.add_trusted_project("after-holder")?;
        std::fs::write(
            other.join("mvnw"),
            "#!/bin/sh\ntouch started\necho recovered\n",
        )?;
        let (client, _) = server
            .connect_with_limits(&[("MAVEN_TIMEOUT_SECONDS", "30")])
            .await?;
        let first = CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
            "project_path": project, "arguments": []
        })));
        let second = CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
            "project_path": other, "arguments": []
        })));
        let first_call = client.call_tool(first);
        let second_call = async {
            holder.wait_started().await?;
            let call = client.call_tool(second);
            tokio::pin!(call);
            tokio::select! {
                result = &mut call => panic!("second project ran during the grace period: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
            assert!(
                !other.join("started").exists(),
                "global permit released early"
            );
            call.await.map_err(anyhow::Error::from)
        };
        // Far below the timeout and the 30 s lifetime of the pipe holder.
        let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(first_call, second_call)
        })
        .await?;
        let first = structured(first?);
        assert_eq!(first["status"], status, "{first}");
        assert_eq!(first["exit_code"], exit_code, "{first}");
        assert_eq!(first["timed_out"], false, "{first}");
        assert_eq!(first["output_cut_short"], true, "{first}");
        for stream in ["stdout", "stderr"] {
            assert!(
                first[stream].as_str().unwrap().contains("before-exit"),
                "{first}"
            );
        }
        holder.assert_stopped().await?;
        let second = structured(second?);
        assert_eq!(second["status"], "success", "{second}");
        assert_eq!(second["output_cut_short"], false, "{second}");
        assert!(second["stdout"].as_str().unwrap().contains("recovered"));
        client.cancel().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_maven_that_never_exits_times_out_and_its_process_group_is_killed() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let holder = support::PipeHolder::new(project, "", None)?;
    let (client, _) = server
        .connect_with_limits(&[("MAVEN_TIMEOUT_SECONDS", "1")])
        .await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.call_tool(
            CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                "project_path": project, "arguments": []
            }))),
        ),
    )
    .await??;
    let result = structured(result);
    assert_eq!(result["status"], "timeout", "{result}");
    assert_eq!(result["timed_out"], true, "{result}");
    assert_eq!(result["output_cut_short"], false, "{result}");
    assert!(result.get("exit_code").is_none(), "{result}");
    holder.assert_stopped().await?;
    client.cancel().await?;
    Ok(())
}
