//! The Maven and jenv child processes: serialized start, bounded output, timeout and cleanup.

use std::{
    collections::VecDeque,
    ffi::OsString,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::OwnedSemaphorePermit,
};

use super::{
    MavenExecutable, MavenRunResult, MavenRunStatus, MavenRunner, StreamTails,
    WRAPPER_NOT_EXECUTABLE, WrapperEnvironment, is_executable, orphan_protection,
    run_trace::{self, MavenOperation, MavenRunTrace, RunFailure},
    strip_ansi, whole_lines_start, wrapper_distribution,
};
use crate::config::{ChildEnvironment, JavaEnvironment};
use crate::redaction::redact_cut_start;
use crate::utf8::drop_cut_character;

const JENV_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the output pipes may stay open after Maven exited, before the processes that
/// Maven left in its group are killed.
const PIPE_HOLDER_GRACE: Duration = Duration::from_secs(2);

/// A file or directory in the project that a Maven child writes into.
pub(super) trait ProjectOutput: Sync {
    /// Fails unless the project root is unchanged and the output is still in place.
    fn require_contained(&self) -> Result<()>;
}

pub(super) struct ExecutedMaven {
    pub(super) result: MavenRunResult,
    pub(super) raw_stdout: String,
}

impl ExecutedMaven {
    /// A run whose result holds no output of Maven.
    fn without_output(result: MavenRunResult) -> Self {
        Self {
            result,
            raw_stdout: String::new(),
        }
    }
}

type PipeResults = (Result<()>, Result<()>);

/// How the wait for Maven ended.
struct ChildExit {
    /// `None` when Maven reached the timeout.
    status: Option<std::io::Result<ExitStatus>>,
    /// `None` while a pipe is still open.
    pipes: Option<PipeResults>,
    output_cut_short: bool,
}

/// The exit status and captured streams of one supervised run.
struct FinishedMaven {
    status: MavenRunStatus,
    exit_code: Option<i32>,
    output_cut_short: bool,
    stdout: BoundedOutput,
    stderr: BoundedOutput,
}

impl MavenRunner {
    pub(super) async fn execute(
        &self,
        operation: MavenOperation,
        arguments: Vec<OsString>,
    ) -> MavenRunResult {
        self.execute_with_raw_stdout(operation, arguments)
            .await
            .result
    }

    pub(super) async fn execute_with_raw_stdout(
        &self,
        operation: MavenOperation,
        arguments: Vec<OsString>,
    ) -> ExecutedMaven {
        let started = Instant::now();
        let (_permit, wait) = match self.acquire_permit(operation).await {
            Ok(acquired) => acquired,
            Err(error) => {
                let result = self.runner_error(started, error.to_string());
                return ExecutedMaven::without_output(result);
            }
        };
        self.execute_permitted(operation, arguments, started, wait, None, &mut |_| {})
            .await
    }

    /// Waits for the global Maven permit and reports how long the wait took.
    pub(super) async fn acquire_permit(
        &self,
        operation: MavenOperation,
    ) -> Result<(OwnedSemaphorePermit, Duration), tokio::sync::AcquireError> {
        let waiting = Instant::now();
        let acquired = Arc::clone(&self.permit).acquire_owned().await;
        let wait = waiting.elapsed();
        if acquired.is_err() {
            run_trace::log_permit_failure(operation, wait);
        }
        acquired.map(|permit| (permit, wait))
    }

    /// Runs Maven while the caller already holds the global permit, which it waited `wait`
    /// for; `started` is when the whole request started, the base of `duration_ms`.
    pub(super) async fn execute_permitted(
        &self,
        operation: MavenOperation,
        arguments: Vec<OsString>,
        started: Instant,
        wait: Duration,
        output: Option<&dyn ProjectOutput>,
        observe_stdout: &mut (dyn FnMut(&[u8]) + Send),
    ) -> ExecutedMaven {
        let trace = MavenRunTrace::start(operation, wait, self.timeout);
        match self
            .run_child(arguments, started, output, observe_stdout)
            .await
        {
            Ok(executed) => {
                trace.finish(&executed.result, None);
                executed
            }
            Err((failure, message)) => {
                let result = self.runner_error(started, message);
                trace.finish(&result, Some(failure));
                ExecutedMaven::without_output(result)
            }
        }
    }

    /// Starts the Maven child and collects its bounded output; a failure carries its stable
    /// category and the message of the structured `runner_error` result.
    async fn run_child(
        &self,
        arguments: Vec<OsString>,
        started: Instant,
        output: Option<&dyn ProjectOutput>,
        observe_stdout: &mut (dyn FnMut(&[u8]) + Send),
    ) -> Result<ExecutedMaven, (RunFailure, String)> {
        // The caller may have waited for the permit, and jenv runs in the project too.
        self.require_unchanged_root()
            .map_err(|error| (RunFailure::ProjectRoot, error.to_string()))?;
        let java_home = self
            .selected_java_home()
            .await
            .map_err(|error| (RunFailure::JavaSelection, error.to_string()))?;
        let executable = self.validated_spawn(output)?;

        let mut command = self.maven_command(&executable, arguments, java_home)?;
        let mut lifeline = orphan_protection::protect(&mut command)
            .map_err(|error| (RunFailure::Spawn, format!("cannot start Maven: {error}")))?;
        let mut child = spawn_maven(&mut command, || {
            if self.validated_spawn(output)? != executable {
                return Err((
                    RunFailure::Executable,
                    "selected Maven executable changed before it could start".to_owned(),
                ));
            }
            Ok(())
        })
        .await?;
        lifeline.release_reader();
        let finished = supervise(
            &mut child,
            self.timeout,
            self.max_output_bytes,
            observe_stdout,
        )
        .await?;
        Ok(self.executed_maven(finished, started))
    }

    fn maven_command(
        &self,
        executable: &Path,
        arguments: Vec<OsString>,
        java_home: Option<PathBuf>,
    ) -> Result<Command, (RunFailure, String)> {
        let mut command = Command::new(executable);
        command
            .args(arguments)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        set_child_environment(&mut command, &self.child_environment);
        if let Some(java_home) = java_home {
            set_java_home(&mut command, java_home)
                .map_err(|error| (RunFailure::JavaSelection, error.to_string()))?;
        }
        Ok(command)
    }

    /// The redacted and bounded result of a run that Maven itself ended or the timeout stopped.
    fn executed_maven(&self, finished: FinishedMaven, started: Instant) -> ExecutedMaven {
        let FinishedMaven {
            status,
            exit_code,
            output_cut_short,
            stdout,
            stderr,
        } = finished;
        let failed = !matches!(&status, MavenRunStatus::Success);
        let timed_out = matches!(&status, MavenRunStatus::Timeout);
        let stdout_truncated = stdout.truncated;
        let stderr_truncated = stderr.truncated;
        let raw_stdout = strip_ansi(&String::from_utf8_lossy(&stdout.bytes)).into_owned();
        let stream_tails = StreamTails {
            stdout: self.redacted_tail(&stdout, failed),
            stderr: self.redacted_tail(&stderr, failed),
        };
        let (stdout_text, stdout_redactions) = self.redact_output(stdout, failed);
        let (stderr_text, stderr_redactions) = self.redact_output(stderr, failed);
        ExecutedMaven {
            result: MavenRunResult {
                status,
                exit_code,
                duration_ms: elapsed_ms(started),
                timed_out,
                output_cut_short,
                stdout: stdout_text,
                stderr: stderr_text,
                stdout_truncated,
                stderr_truncated,
                redaction_count: stdout_redactions + stderr_redactions,
                stream_tails,
            },
            raw_stdout,
        }
    }

    /// Checks everything in the project that a Maven start depends on: the root, the effective
    /// POM output that the child writes and the executable, whose canonical path is returned.
    fn validated_spawn(
        &self,
        output: Option<&dyn ProjectOutput>,
    ) -> Result<PathBuf, (RunFailure, String)> {
        self.require_unchanged_root()
            .and_then(|()| output.map_or(Ok(()), |output| output.require_contained()))
            .map_err(|error| (RunFailure::ProjectRoot, error.to_string()))?;
        self.validated_executable()
            .map_err(|error| (RunFailure::Executable, error.to_string()))
    }

    /// The canonical path of the selected executable, which is the path to start.
    fn validated_executable(&self) -> Result<PathBuf> {
        let executable = self.executable.path().canonicalize()?;
        if matches!(self.executable, MavenExecutable::Wrapper(_)) {
            if !executable.starts_with(&self.root) {
                bail!("Maven wrapper escaped the configured project root");
            }
            if !self.network_enabled {
                wrapper_distribution::require_cached(
                    &self.root,
                    &WrapperEnvironment::of_child(&self.child_environment),
                )?;
            }
        }
        if !is_executable(&executable)? {
            match self.executable {
                MavenExecutable::Wrapper(_) => bail!(WRAPPER_NOT_EXECUTABLE),
                MavenExecutable::System(_) => bail!("MAVEN_EXECUTABLE is not executable"),
            }
        }
        Ok(executable)
    }

    /// The Java home that jenv selects for the project, or `None` without `--jenv`.
    async fn selected_java_home(&self) -> Result<Option<PathBuf>> {
        let JavaEnvironment::Jenv { root } = &self.java_environment else {
            return Ok(None);
        };
        resolve_jenv_java_home(root, &self.root, &self.child_environment)
            .await
            .map(Some)
    }

    /// The redacted rolling tail of a stream that a successful run wrote beyond the capture
    /// limit; a failed run already returns its tail as the output.
    fn redacted_tail(&self, output: &BoundedOutput, failed: bool) -> Option<String> {
        if failed || !output.truncated {
            return None;
        }
        Some(self.redact_tail(&output.whole_lines_tail()).0)
    }

    /// The redacted captured output of one stream: the tail of a failed run that exceeded the
    /// capture limit, else the captured prefix, which ends with a whole character.
    fn redact_output(&self, mut output: BoundedOutput, failed: bool) -> (String, usize) {
        if failed && output.truncated {
            return self.redact_tail(&output.whole_lines_tail());
        }
        if output.truncated {
            drop_cut_character(&mut output.bytes);
        }
        self.redact(&output.bytes)
    }

    /// Like [`Self::redact`], for output whose start was cut off.
    fn redact_tail(&self, bytes: &[u8]) -> (String, usize) {
        let (text, cut) = redact_cut_start(&String::from_utf8_lossy(bytes));
        let (text, count) = self.redact_text(&text);
        (text, cut + count)
    }
}

/// Waits for Maven while draining its pipes, then kills what is left of its process group.
async fn supervise(
    child: &mut Child,
    timeout: Duration,
    max_output: usize,
    observe_stdout: &mut (dyn FnMut(&[u8]) + Send),
) -> Result<FinishedMaven, (RunFailure, String)> {
    let process_id = child.id();
    let mut process_group = ProcessGroupGuard::new(process_id);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Keep readers in the request future so cancellation closes both pipes. The buffers
    // live outside of it, so what was read survives a pipe that never reaches its end.
    // join! retains a completed reader's result while the other is pending.
    let mut stdout_output = BoundedOutput::default();
    let mut stderr_output = BoundedOutput::default();
    let (stdout_buffer, stderr_buffer) = (&mut stdout_output, &mut stderr_output);
    let mut readers = Box::pin(async move {
        tokio::join!(
            read_bounded(stdout, stdout_buffer, max_output, observe_stdout),
            read_bounded(stderr, stderr_buffer, max_output, |_| {})
        )
    });

    let exit = wait_for_exit(child, &mut readers, timeout).await;
    let timed_out = exit.status.is_none();
    let _ = terminate_process_group(process_id);
    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let wait_result = match exit.status {
        Some(result) => result,
        None => tokio::time::timeout_at(cleanup_deadline, child.wait())
            .await
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Maven did not exit after process-group termination",
                ))
            }),
    };
    // Await only unfinished readers. The pinned join retains either pipe's result. A
    // process that left the group can still hold a pipe; the buffers keep what was read.
    let (stdout_read, stderr_read) = match exit.pipes {
        Some(results) => results,
        None => tokio::time::timeout_at(cleanup_deadline, &mut readers)
            .await
            .unwrap_or((Ok(()), Ok(()))),
    };
    let (status, exit_code) = match wait_result {
        Ok(_) if timed_out => (MavenRunStatus::Timeout, None),
        Ok(status) if status.success() => (MavenRunStatus::Success, status.code()),
        Ok(status) => (MavenRunStatus::BuildFailure, status.code()),
        Err(error) => {
            return Err((RunFailure::Wait, format!("cannot wait for Maven: {error}")));
        }
    };
    drop(readers);
    process_group.disarm();
    stdout_read.and(stderr_read).map_err(|error| {
        (
            RunFailure::OutputRead,
            format!("cannot read Maven output: {error}"),
        )
    })?;
    Ok(FinishedMaven {
        status,
        exit_code,
        output_cut_short: exit.output_cut_short,
        stdout: stdout_output,
        stderr: stderr_output,
    })
}

/// Waits until Maven exits or reaches `timeout`, and then briefly for the end of its pipes.
async fn wait_for_exit(
    child: &mut Child,
    readers: &mut (impl Future<Output = PipeResults> + Unpin),
    timeout: Duration,
) -> ChildExit {
    // The deadline is for Maven itself. The pipes are drained meanwhile, so Maven never
    // blocks on a full one.
    let mut pipes = None;
    let status = tokio::time::timeout(timeout, async {
        let wait = child.wait();
        tokio::pin!(wait);
        loop {
            tokio::select! {
                status = &mut wait => break status,
                results = &mut *readers, if pipes.is_none() => {
                    pipes = Some(results);
                }
            }
        }
    })
    .await
    .ok();
    let mut output_cut_short = false;
    if status.is_some() && pipes.is_none() {
        match tokio::time::timeout(PIPE_HOLDER_GRACE, readers).await {
            Ok(results) => pipes = Some(results),
            Err(_) => output_cut_short = true,
        }
    }
    ChildExit {
        status,
        pipes,
        output_cut_short,
    }
}

/// Makes `java_home` the Java of the child that `command` starts.
fn set_java_home(command: &mut Command, java_home: PathBuf) -> Result<()> {
    let java_bin = java_home.join("bin");
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(java_bin).chain(std::env::split_paths(&inherited_path)),
    )
    .context("cannot construct PATH for jenv-selected Java")?;
    command.env("JAVA_HOME", java_home).env("PATH", path);
    Ok(())
}

/// Replaces the inherited environment of `command` with the variables a child receives.
fn set_child_environment(command: &mut Command, environment: &ChildEnvironment) {
    command.env_clear().envs(environment.variables());
}

async fn resolve_jenv_java_home(
    jenv_root: &Path,
    project_root: &Path,
    environment: &ChildEnvironment,
) -> Result<PathBuf> {
    let executable = jenv_root.join("bin/jenv");
    let executable = executable
        .canonicalize()
        .context("configured jenv executable is missing or unreadable")?;
    if !is_executable(&executable)? {
        bail!("configured jenv executable is not executable");
    }

    let mut command = Command::new(executable);
    set_child_environment(&mut command, environment);
    command
        .arg("prefix")
        .current_dir(project_root)
        .env("JENV_ROOT", jenv_root)
        .env_remove("JENV_DIR")
        .env_remove("JENV_VERSION")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(JENV_RESOLUTION_TIMEOUT, command.output())
        .await
        .context("jenv Java resolution timed out")?
        .context("cannot run configured jenv executable")?;
    if !output.status.success() {
        bail!(
            "jenv could not resolve Java for project_path; verify .java-version and installed jenv versions"
        );
    }
    let prefix = std::str::from_utf8(&output.stdout)
        .context("jenv returned a non-UTF-8 Java home")?
        .trim();
    if prefix.is_empty() || prefix.lines().count() != 1 {
        bail!("jenv returned an invalid Java home");
    }
    let java_home = PathBuf::from(prefix);
    if !java_home.is_absolute() {
        bail!("jenv returned a non-absolute Java home");
    }
    let java_home = java_home
        .canonicalize()
        .context("jenv-selected Java home is missing or unreadable")?;
    let java = java_home.join("bin/java");
    if !java_home.is_dir() || !java.is_file() || !is_executable(&java)? {
        bail!("jenv-selected Java home does not contain executable bin/java");
    }
    Ok(java_home)
}

#[derive(Default)]
struct BoundedOutput {
    bytes: Vec<u8>,
    /// One byte more than the limit, which tells whether the tail starts a line.
    tail: VecDeque<u8>,
    truncated: bool,
}

impl BoundedOutput {
    /// The whole lines at the end of a stream that exceeded the capture limit.
    fn whole_lines_tail(&self) -> Vec<u8> {
        let mut bytes: Vec<u8> = self.tail.iter().copied().collect();
        let start = whole_lines_start(&bytes);
        bytes.drain(..start);
        bytes
    }
}

/// `observe` sees every byte of the stream, including the bytes beyond `limit`. `output`
/// holds everything read so far whenever this future is dropped before the stream ends.
async fn read_bounded<R>(
    reader: Option<R>,
    output: &mut BoundedOutput,
    limit: usize,
    mut observe: impl FnMut(&[u8]),
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let Some(mut reader) = reader else {
        return Ok(());
    };
    let tail_limit = limit.saturating_add(1);
    output.bytes.reserve_exact(limit);
    output.tail.reserve_exact(tail_limit);
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        observe(&buffer[..read]);
        if read >= tail_limit {
            output.tail.clear();
            output
                .tail
                .extend(buffer[read - tail_limit..read].iter().copied());
        } else {
            let excess = (output.tail.len() + read).saturating_sub(tail_limit);
            output.tail.drain(..excess);
            output.tail.extend(buffer[..read].iter().copied());
        }
        let remaining = limit.saturating_sub(output.bytes.len());
        output
            .bytes
            .extend_from_slice(&buffer[..read.min(remaining)]);
        output.truncated |= read > remaining;
    }
    Ok(())
}

/// `validate` runs immediately before every attempt, so also after each wait for a retry.
async fn spawn_maven(
    command: &mut Command,
    mut validate: impl FnMut() -> Result<(), (RunFailure, String)>,
) -> Result<Child, (RunFailure, String)> {
    const MAX_ATTEMPTS: usize = 3;

    for attempt in 1..=MAX_ATTEMPTS {
        validate()?;
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.raw_os_error() == Some(nix::libc::ETXTBSY) && attempt < MAX_ATTEMPTS =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => {
                return Err((RunFailure::Spawn, format!("cannot start Maven: {error}")));
            }
        }
    }
    unreachable!("spawn retry loop must return")
}

pub(crate) fn terminate_process_group(process_id: Option<u32>) -> Result<()> {
    if let Some(process_id) = process_id {
        let process_id = i32::try_from(process_id).context("process id is too large")?;
        killpg(Pid::from_raw(process_id), Signal::SIGKILL)?;
    }
    Ok(())
}

pub(crate) struct ProcessGroupGuard {
    process_id: Option<u32>,
}

impl ProcessGroupGuard {
    pub(crate) fn new(process_id: Option<u32>) -> Self {
        Self { process_id }
    }

    pub(crate) fn disarm(&mut self) {
        self.process_id = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let _ = terminate_process_group(self.process_id);
    }
}

pub(super) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
