//! Maven must not outlive a server that is killed and therefore runs no cleanup.

use std::{os::unix::fs::PermissionsExt, time::Duration};

use anyhow::{Context, Result};
use rmcp::model::CallToolRequestParams;
use serde_json::json;

use crate::support::{self, TestServer};

/// Kills the processes that a wrapper recorded, so that a failed assertion leaves none behind.
struct KillOnDrop(Vec<i32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(*pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

/// Runs `wrapper` through `run_maven`, waits until it recorded its process IDs in `maven-pids`,
/// lets it run for `alive_for`, kills the server with `SIGKILL`, which runs no cleanup, and
/// requires the recorded processes to stop. `inspect` sees the running processes first.
async fn kill_the_server_during_a_maven_run(
    wrapper: &str,
    alive_for: Duration,
    inspect: impl Fn(&[i32]) -> Result<()>,
) -> Result<()> {
    let fixture = TestServer::start_with_project().await?;
    let project = fixture.project_path().context("missing fixture project")?;
    let path = project.join("mvnw");
    std::fs::write(&path, wrapper)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    // The killed server cannot remove its status file.
    let runtime = tempfile::tempdir()?;
    let runtime_path = runtime
        .path()
        .to_str()
        .context("temporary path is not UTF-8")?;

    let (client, server_process_id) = fixture
        .connect_with_limits(&[
            ("MAVEN_MCP_RUNTIME_DIR", runtime_path),
            ("MAVEN_TIMEOUT_SECONDS", "60"),
        ])
        .await?;
    let request =
        CallToolRequestParams::new("run_maven").with_arguments(support::calls::arguments(
            json!({"project_path": project.display().to_string(), "arguments": ["custom:goal"]}),
        ));
    let call = tokio::spawn(async move { client.call_tool(request).await });
    let pid_path = project.join("maven-pids");
    let recorded = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            // The wrapper renames the complete file into place.
            if let Ok(value) = std::fs::read_to_string(&pid_path) {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("Maven child did not start")?;
    let processes = KillOnDrop(
        recorded
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()?,
    );

    tokio::time::sleep(alive_for).await;
    anyhow::ensure!(
        processes.0.iter().all(|pid| support::process_is_live(*pid)),
        "Maven stopped while its server was running"
    );
    inspect(&processes.0)?;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(server_process_id)?),
        nix::sys::signal::Signal::SIGKILL,
    )?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while processes.0.iter().any(|pid| support::process_is_live(*pid)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("Maven process group survived the killed MCP server")?;
    let _ = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .context("MCP call did not end with the killed server")?;
    Ok(())
}

#[tokio::test]
async fn sigkill_does_not_leave_an_active_maven_process_group() -> Result<()> {
    // Longer than the 10 s after which the runtime ends an idle blocking thread: the
    // parent-death signal would stop Maven then, if such a thread had spawned it.
    let outlasting_idle_threads = Duration::from_secs(11);
    let wrapper = "#!/bin/sh\nsleep 300 &\necho \"$$ $!\" > pids && mv pids maven-pids\nwait\n";
    kill_the_server_during_a_maven_run(wrapper, outlasting_idle_threads, |_| Ok(())).await
}

#[tokio::test]
async fn sigkill_stops_maven_processes_that_ignore_sigterm() -> Result<()> {
    // Both processes ignore the parent-death signal, and the background one never gets it.
    let wrapper =
        "#!/bin/sh\ntrap '' TERM\nsleep 300 &\necho \"$$ $!\" > pids && mv pids maven-pids\nwait\n";
    kill_the_server_during_a_maven_run(wrapper, Duration::ZERO, |_| Ok(())).await
}

#[tokio::test]
async fn sigkill_stops_a_maven_child_that_closed_the_inherited_descriptors() -> Result<()> {
    // Without the lifeline pipe, only the parent-death signal can reach the direct child.
    let wrapper = r#"#!/bin/bash
for descriptor in /proc/$$/fd/*; do
    number=${descriptor##*/}
    if [[ $number -ge 10 && $number -ne 255 && $(readlink "$descriptor") == pipe:* ]]; then
        exec {number}>&-
    fi
done
echo "$$" > pids && mv pids maven-pids
exec sleep 300
"#;
    kill_the_server_during_a_maven_run(wrapper, Duration::ZERO, |processes| {
        for entry in std::fs::read_dir(format!("/proc/{}/fd", processes[0]))? {
            let entry = entry?;
            let number: u32 = entry
                .file_name()
                .to_str()
                .context("descriptor name")?
                .parse()?;
            // A descriptor may close while it is listed.
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            anyhow::ensure!(
                number < 10 || !target.to_string_lossy().starts_with("pipe:"),
                "the wrapper still holds the lifeline at descriptor {number}"
            );
        }
        Ok(())
    })
    .await
}
