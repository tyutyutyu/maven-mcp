//! Startup rejection of invalid settings: the server exits before `initialize`, writes nothing
//! to stdout and names the variable on stderr.

use std::{
    ffi::OsString, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};

use anyhow::{Context, Result};
use maven_mcp::config::{
    MAX_CONFIGURABLE_INDEX_WORKERS, MAX_CONFIGURABLE_INFLATED_BYTES, MAX_XML_TOTAL_BYTES,
    SERVER_ONLY_ENVIRONMENT,
};
use tokio::process::Command;

/// Settings in [`SERVER_ONLY_ENVIRONMENT`] that never stop startup: an invalid log filter
/// falls back to the default and an unusable runtime directory only disables statistics.
const NEVER_REJECTED: [&str; 2] = ["RUST_LOG", "MAVEN_MCP_RUNTIME_DIR"];

/// Read only together with another setting, so it is removed like the table's variables.
const JENV_ROOT: &str = "JENV_ROOT";

struct Setting {
    name: &'static str,
    invalid: Vec<OsString>,
}

fn setting<V: Into<OsString>>(name: &'static str, invalid: impl IntoIterator<Item = V>) -> Setting {
    Setting {
        name,
        invalid: invalid.into_iter().map(Into::into).collect(),
    }
}

/// A positive integer without an upper bound.
fn positive(name: &'static str) -> Setting {
    setting(name, ["0", "abc", "-1", "1.5", ""])
}

/// A positive integer of at most `maximum`.
fn bounded(name: &'static str, maximum: usize) -> Setting {
    let above = (maximum + 1).to_string();
    setting(name, ["0", "abc", "", above.as_str()])
}

fn boolean(name: &'static str) -> Setting {
    setting(name, ["yes", "2", ""])
}

/// Every variable that can stop startup; `file` is a regular file without the executable bit
/// and `absent` does not exist.
fn settings(file: &Path, absent: &Path) -> Vec<Setting> {
    let relative = Path::new("relative");
    let empty = Path::new("");
    vec![
        positive("MAX_RESULTS"),
        positive("MAX_SOURCE_BYTES"),
        positive("MAX_PROJECT_INDEXES"),
        positive("MAX_PROJECT_INDEX_BYTES"),
        positive("MAX_HEAVY_JOBS"),
        positive("MAX_QUEUED_HEAVY_JOBS"),
        bounded("MAX_INDEX_WORKERS", MAX_CONFIGURABLE_INDEX_WORKERS),
        bounded("MAX_XML_BYTES", MAX_XML_TOTAL_BYTES),
        bounded("MAX_JAR_ENTRIES", 1_000_000),
        bounded("MAX_INDEX_ENTRIES", 20_000_000),
        bounded("MAX_INDEX_NAME_BYTES", 2_147_483_648),
        bounded("MAX_JAR_INFLATED_BYTES", MAX_CONFIGURABLE_INFLATED_BYTES),
        bounded("MAX_INDEX_INFLATED_BYTES", MAX_CONFIGURABLE_INFLATED_BYTES),
        positive("MAX_INDEX_CACHE_BYTES"),
        positive("MAX_MAVEN_OUTPUT_BYTES"),
        // One byte parses, but no deferred result fits into it.
        setting("MAX_MCP_RESPONSE_BYTES", ["0", "abc", "", "1"]),
        positive("MAX_MCP_RESULT_CACHE_BYTES"),
        positive("MAVEN_TIMEOUT_SECONDS"),
        setting(
            "MAVEN_TRUSTED_PROJECT_DIRECTORIES",
            [empty, relative, absent, file],
        ),
        setting("MAVEN_EXECUTABLE", [empty, relative, absent, file]),
        setting("MAVEN_EXECUTION_REPO_PATH", [empty, relative, absent, file]),
        boolean("MAVEN_EXECUTION_NETWORK"),
        boolean("MAVEN_ALLOW_ARBITRARY_EXECUTION"),
        setting(
            "MAVEN_CHILD_ENVIRONMENT_ALLOWLIST",
            ["BAD-NAME", "A,,B", ""],
        ),
        setting("MAVEN_MCP_CHILD_ENVIRONMENT", ["all", ""]),
        boolean("MAVEN_MCP_INDEX_CACHE"),
        setting("MAVEN_MCP_CACHE_DIR", [empty, relative]),
    ]
}

/// The server with none of the `variables` inherited from the test process and without the
/// on-disk index cache.
fn server(variables: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_maven-mcp"));
    for name in variables {
        command.env_remove(name);
    }
    command.env("MAVEN_MCP_INDEX_CACHE", "false");
    command
}

/// Starts `command` and requires that it fails on its own with `name` in the error.
async fn assert_rejected(mut command: Command, name: &str, case: &str) -> Result<()> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    // Held open and silent, so only the configuration can stop the server.
    let _stdin = child.stdin.take().context("missing child stdin")?;
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .with_context(|| format!("{case} did not stop the server"))??;
    assert!(!output.status.success(), "{case} was accepted");
    assert!(output.stdout.is_empty(), "{case} wrote to stdout");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("Error: ") && line.contains(name)),
        "{case}: {stderr}"
    );
    Ok(())
}

#[tokio::test]
async fn every_invalid_setting_stops_startup_and_names_the_variable() -> Result<()> {
    let root = tempfile::tempdir()?;
    let file = root.path().join("plain-file");
    std::fs::write(&file, "#!/bin/sh\n")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))?;
    let settings = settings(&file, &root.path().join("absent"));
    let names: Vec<&str> = settings.iter().map(|setting| setting.name).collect();
    for name in SERVER_ONLY_ENVIRONMENT {
        assert!(
            names.contains(&name) || NEVER_REJECTED.contains(&name),
            "{name} has no invalid value in the table"
        );
    }
    let variables = [names.as_slice(), &[JENV_ROOT]].concat();

    for setting in &settings {
        for value in &setting.invalid {
            let mut command = server(&variables);
            // The cache directory is only read while the cache is enabled.
            if setting.name == "MAVEN_MCP_CACHE_DIR" {
                command.env("MAVEN_MCP_INDEX_CACHE", "true");
            }
            command.env(setting.name, value);
            let case = format!("{}={value:?}", setting.name);
            assert_rejected(command, setting.name, &case).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_unusable_jenv_location_stops_startup_and_names_the_variable() -> Result<()> {
    for root in ["relative", ""] {
        let mut command = server(&[]);
        command.arg("--jenv").env(JENV_ROOT, root);
        assert_rejected(command, JENV_ROOT, &format!("--jenv {JENV_ROOT}={root:?}")).await?;
    }
    // Without JENV_ROOT the location comes from HOME.
    let mut command = server(&[JENV_ROOT, "HOME"]);
    command.arg("--jenv");
    assert_rejected(command, "HOME", "--jenv without JENV_ROOT and HOME").await
}
