use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsString,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::{OwnedSemaphorePermit, RwLock, Semaphore},
};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::config::{
    ChildEnvironment, JavaEnvironment, MavenExecutionConfig, ProjectExecutionConfig,
};
use crate::redaction::{
    redact_cut_start, redact_properties, redact_sensitive_values, replace_home_path, replace_path,
};

mod argument_policy;
mod classpath_output;
mod console_output;
mod coverage_selection;
mod orphan_protection;
mod reactor_modules;
mod report_files;
mod run_trace;
mod stack_frames;
mod test_classes;
mod wrapper_distribution;

use classpath_output::{ClasspathFiles, ClasspathOutput, executed_modules};
pub(crate) use console_output::strip_ansi;
use console_output::{compiler_diagnostics, reports_test_failures};
use coverage_selection::{CoverageClass, CoverageOwner, LoadedReport};
use reactor_modules::{ModuleLocation, discover_project};
use run_trace::{MavenOperation, MavenRunTrace, RunFailure};
use stack_frames::{ProjectFrame, ReactorSources};
pub use test_classes::{TestClassList, TestClassSource};
use wrapper_distribution::WrapperEnvironment;

const JENV_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the output pipes may stay open after Maven exited, before the processes that
/// Maven left in its group are killed.
const PIPE_HOLDER_GRACE: Duration = Duration::from_secs(2);
/// A `-Dtest` value that matches no class, so an integration-test run executes no unit test.
const NO_UNIT_TEST_SELECTOR: &str = "MavenMcpNoUnitTest";
const FAILSAFE_SUMMARY_FILE: &str = "failsafe-summary.xml";
/// Longest reported test failure message, in characters.
const MAX_TEST_MESSAGE_CHARS: usize = 2_000;
/// Longest reported test stack trace, in lines and in characters.
const MAX_STACK_TRACE_LINES: usize = 64;
const MAX_STACK_TRACE_CHARS: usize = 8_000;

/// A file or directory in the project that a Maven child writes into.
trait ProjectOutput: Sync {
    /// Fails unless the project root is unchanged and the output is still inside it.
    fn require_contained(&self) -> Result<()>;
}

/// Created and dropped while the global Maven permit is held. The output is only written, read
/// or deleted while it is still inside the project: a directory may be replaced meanwhile.
struct EffectivePomOutput<'a> {
    runner: &'a MavenRunner,
    path: PathBuf,
}

impl<'a> EffectivePomOutput<'a> {
    /// `directory` is the canonical directory that `maven_output_directory` just returned.
    fn prepare(runner: &'a MavenRunner, directory: &Path) -> Result<Self> {
        let path = directory.join("effective-pom.xml");
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("cannot clear previous effective POM output"),
        }
        Ok(Self { runner, path })
    }
}

impl ProjectOutput for EffectivePomOutput<'_> {
    /// Fails unless the project root is unchanged, the output directory still resolves to
    /// itself inside it and the output is not a symlink.
    fn require_contained(&self) -> Result<()> {
        self.runner.require_unchanged_root()?;
        let unmoved = self.path.parent().is_some_and(|directory| {
            directory
                .canonicalize()
                .is_ok_and(|current| current == directory)
        });
        if !unmoved || self.path.is_symlink() {
            bail!("effective POM output escaped project root");
        }
        Ok(())
    }
}

impl Drop for EffectivePomOutput<'_> {
    fn drop(&mut self) {
        if self.require_contained().is_ok() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MavenModule {
    pub selector: String,
    pub artifact_id: String,
    pub packaging: String,
    pub modules: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Id of the profile that declares the module or one of its aggregators; absent for a module that needs no profile"
    )]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkippedModuleReason {
    /// The module directory or POM does not exist.
    Missing,
    /// The module leaves the project root and every trusted directory tree.
    OutsideTrustedDirectory,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct SkippedModule {
    #[schemars(description = "The declared module directory or POM file, from the project root")]
    pub path: String,
    pub reason: SkippedModuleReason,
}

/// Which Maven runs the project.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MavenExecutableKind {
    /// The `mvnw` Maven Wrapper in the project root.
    Wrapper,
    /// The executable that `MAVEN_EXECUTABLE` names.
    Configured,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MavenProject {
    pub artifact_id: String,
    pub packaging: String,
    pub wrapper: bool,
    #[schemars(
        description = "What Maven runs for this project: the project's wrapper, or the configured MAVEN_EXECUTABLE"
    )]
    pub maven_executable_kind: MavenExecutableKind,
    pub modules: Vec<MavenModule>,
    #[schemars(description = "Declared modules that are not part of modules")]
    pub skipped_modules: Vec<SkippedModule>,
}

#[derive(Debug, Clone)]
enum MavenExecutable {
    Wrapper(PathBuf),
    System(PathBuf),
}

impl MavenExecutable {
    fn path(&self) -> &Path {
        match self {
            Self::Wrapper(path) | Self::System(path) => path,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Maven lifecycle phase to run: compile, test_compile, test or verify")]
pub enum LifecyclePhase {
    Compile,
    TestCompile,
    Test,
    Verify,
}

impl LifecyclePhase {
    fn argument(self) -> &'static str {
        match self {
            Self::Compile => "compile",
            Self::TestCompile => "test-compile",
            Self::Test => "test",
            Self::Verify => "verify",
        }
    }

    fn runs_tests(self) -> bool {
        matches!(self, Self::Test | Self::Verify)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct MavenInvocation {
    pub phase: LifecyclePhase,
    pub module: Option<String>,
    pub also_make: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "How the Maven process ended: success, build_failure (non-zero exit), timeout (stopped at MAVEN_TIMEOUT_SECONDS) or runner_error (Maven could not be started or supervised)"
)]
pub enum MavenRunStatus {
    Success,
    BuildFailure,
    Timeout,
    RunnerError,
}

/// Bytes of each Maven output stream that the default `output` selector (`tail`) keeps from a
/// successful run.
pub const MAVEN_OUTPUT_TAIL_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "How much raw Maven output to return: none (omit stdout and stderr), tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; a build_failure, timeout or runner_error run keeps its full bounded output) or full (the full bounded output)"
)]
pub enum MavenOutputMode {
    #[serde(rename = "none")]
    Omit,
    #[default]
    Tail,
    Full,
}

/// Where the whole lines of a tail start, given the byte before the tail as `bytes[0]`: after
/// the first newline, or at the end when the tail is only a part of one line. A tail that
/// started within a line could show a secret value whose key was cut off.
fn whole_lines_start(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |newline| newline + 1)
}

/// Keeps the whole lines within the last `keep` bytes of `text`; whether text was dropped.
fn shorten_to_tail(text: &mut String, keep: usize) -> bool {
    if text.len() <= keep {
        return false;
    }
    let before = text.len() - keep - 1;
    let start = before + whole_lines_start(&text.as_bytes()[before..]);
    text.drain(..start);
    true
}

/// Field order is the serialized order: the status and flags come before the raw output, so a
/// paged result shows them first.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MavenRunResult {
    #[schemars(description = "How the Maven process ended")]
    pub status: MavenRunStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    #[schemars(description = "The run reached MAVEN_TIMEOUT_SECONDS and was stopped")]
    pub timed_out: bool,
    #[schemars(
        description = "Maven exited, but another process kept stdout or stderr open beyond the grace period, so the server stopped Maven's process group and output written afterwards is missing; status and exit_code are those of Maven"
    )]
    pub output_cut_short: bool,
    #[schemars(
        description = "The returned stdout is partial: it reached MAX_MAVEN_OUTPUT_BYTES and was cut, or the output selector shortened it"
    )]
    pub stdout_truncated: bool,
    #[schemars(
        description = "The returned stderr is partial: it reached MAX_MAVEN_OUTPUT_BYTES and was cut, or the output selector shortened it"
    )]
    pub stderr_truncated: bool,
    pub redaction_count: usize,
    pub stdout: String,
    pub stderr: String,
    /// The redacted end of a stream that a successful run wrote beyond the capture limit; the
    /// `tail` selector prefers it over the end of the captured prefix. Never serialized.
    #[serde(skip)]
    #[schemars(skip)]
    pub stream_tails: StreamTails,
}

/// The true end of each Maven stream whose output exceeded `MAX_MAVEN_OUTPUT_BYTES` in a
/// successful run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamTails {
    pub stdout: Option<String>,
    pub stderr: Option<String>,
}

impl MavenRunResult {
    /// Applies the `output` selector. `tail` shortens only a successful run, so the output of a
    /// failure, timeout or runner error stays complete; `none` empties both streams. A stream
    /// that was shortened is reported as truncated.
    pub fn apply_output(&mut self, mode: MavenOutputMode) {
        let keep = match (mode, &self.status) {
            (MavenOutputMode::Full, _)
            | (MavenOutputMode::Tail, MavenRunStatus::BuildFailure)
            | (MavenOutputMode::Tail, MavenRunStatus::Timeout)
            | (MavenOutputMode::Tail, MavenRunStatus::RunnerError) => return,
            (MavenOutputMode::Omit, _) => 0,
            (MavenOutputMode::Tail, MavenRunStatus::Success) => MAVEN_OUTPUT_TAIL_BYTES,
        };
        let tails = std::mem::take(&mut self.stream_tails);
        if let Some(tail) = tails.stdout.filter(|_| keep > 0) {
            self.stdout = tail;
        }
        if let Some(tail) = tails.stderr.filter(|_| keep > 0) {
            self.stderr = tail;
        }
        for (stream, truncated) in [
            (&mut self.stdout, &mut self.stdout_truncated),
            (&mut self.stderr, &mut self.stderr_truncated),
        ] {
            if shorten_to_tail(stream, keep) {
                *truncated = true;
                let (redacted, count) = redact_sensitive_values(stream);
                *stream = redacted;
                self.redaction_count += count;
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Classified build result: success, compilation_error, test_failure, build_failure (another Maven failure), timeout or runner_error"
)]
pub enum MavenBuildOutcome {
    Success,
    CompilationError,
    TestFailure,
    BuildFailure,
    Timeout,
    RunnerError,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct CompilerDiagnostic {
    pub message: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ReactorModuleResult {
    pub module: String,
    #[schemars(description = "Status of the module in the Maven reactor summary")]
    pub status: ReactorModuleStatus,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Module status in the Maven reactor summary: success, failure or skipped (not built because an earlier module failed)"
)]
pub enum ReactorModuleStatus {
    Success,
    Failure,
    Skipped,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MavenBuildResult {
    #[schemars(description = "Classified build result derived from the Maven run and its output")]
    pub outcome: MavenBuildOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Server-policy guidance when Maven could not complete the build")]
    pub policy_notice: Option<String>,
    pub compiler_diagnostics: Vec<CompilerDiagnostic>,
    pub reactor_summary: Vec<ReactorModuleResult>,
    pub run: MavenRunResult,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct FocusedTestInvocation {
    pub test_class: String,
    pub test_method: Option<String>,
    pub module: Option<String>,
    pub also_make: bool,
    pub kind: TestKind,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Which tests to run: unit (default) runs Surefire in the test phase with -Dtest; integration runs Failsafe in the verify phase with -Dit.test and skips the Surefire unit tests"
)]
pub enum TestKind {
    #[default]
    Unit,
    Integration,
}

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Maven plugin whose report set was read: surefire (surefire-reports, usually unit tests) or failsafe (failsafe-reports, integration tests)"
)]
pub enum ReportSource {
    Surefire,
    Failsafe,
}

impl ReportSource {
    /// The report set of a report file, decided by the name of its directory.
    fn of_report(path: &Path) -> Option<Self> {
        match path.parent()?.file_name()?.to_str()? {
            "surefire-reports" => Some(Self::Surefire),
            "failsafe-reports" => Some(Self::Failsafe),
            _ => None,
        }
    }

    fn plugin_name(self) -> &'static str {
        match self {
            Self::Surefire => "Surefire",
            Self::Failsafe => "Failsafe",
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Default)]
pub struct TestSummary {
    pub passed: usize,
    pub failed: usize,
    pub errors: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "failure is a failed assertion; error is an unexpected exception")]
pub enum TestFailureKind {
    Failure,
    Error,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct TestFailureDetail {
    pub class_name: String,
    pub test_name: String,
    pub kind: TestFailureKind,
    #[schemars(description = "Report set that holds this failure")]
    pub source: ReportSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Class of the thrown exception, as the report names it")]
    pub exception_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Duration of the test case")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Reactor module of location, `.` for the root project; omitted when no stack frame is in the project"
    )]
    pub module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "First stack frame whose source file is in a reactor module; omitted when none is"
    )]
    pub location: Option<TestFailureLocation>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Start of the redacted stack trace, at most 64 lines and 8000 characters"
    )]
    pub stack_trace: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct TestFailureLocation {
    #[schemars(description = "Source file relative to the canonical project root")]
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Surefire and Failsafe report state: available (parsed; report_errors lists files that could not be read), missing (no report for the run), no_tests_matched (focused test runs only: the test goal ran in a successful build and the selector matched no test) or invalid (every report of the run is unreadable or malformed)"
)]
pub enum TestReportStatus {
    Available,
    Missing,
    NoTestsMatched,
    Invalid,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct FocusedTestResult {
    #[schemars(description = "Whether the test reports of the focused run could be read")]
    pub report_status: TestReportStatus,
    #[schemars(description = "Report sets that were read for this run; empty when none was read")]
    pub report_sources: Vec<ReportSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Tests that the reports of this run count, including skipped ones; 0 when the run executed no test, omitted when that is unknown"
    )]
    pub tests_executed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<TestSummary>,
    pub failures: Vec<TestFailureDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Why the reports are invalid, why no test ran (skipped tests or a selector without a match), that test execution could not be confirmed, or the failure message that failsafe-summary.xml records, for example for a crashed test JVM"
    )]
    pub report_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "One entry per report file that could not be read; the counts and failures come from the other files"
    )]
    pub report_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(
        description = "The run wrote more report files than the limit of 4096 per report set; the oldest ones were not read, so the counts and failures are partial"
    )]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(description = "Number of report files that were not read because of that limit")]
    pub skipped_reports: usize,
    pub build: MavenBuildResult,
}

/// The result of `run_maven_lifecycle`: the classified build and, for the phases that run
/// tests, the test reports that the run wrote. The raw output stays last.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MavenLifecycleResult {
    #[schemars(description = "Classified build result derived from the Maven run and its output")]
    pub outcome: MavenBuildOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Server-policy guidance when Maven could not complete the build")]
    pub policy_notice: Option<String>,
    pub compiler_diagnostics: Vec<CompilerDiagnostic>,
    pub reactor_summary: Vec<ReactorModuleResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Whether the test reports of a test or verify run could be read; omitted for compile and test_compile"
    )]
    pub report_status: Option<TestReportStatus>,
    #[schemars(description = "Report sets that were read for this run; empty unless available")]
    pub report_sources: Vec<ReportSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<TestSummary>,
    pub failures: Vec<TestFailureDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Why the reports are invalid, or the failure message that failsafe-summary.xml records, for example for a crashed test JVM"
    )]
    pub report_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "One entry per report file that could not be read; the counts and failures come from the other files"
    )]
    pub report_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(
        description = "The run wrote more report files than the limit of 4096 per report set; the oldest ones were not read, so the counts and failures are partial"
    )]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(description = "Number of report files that were not read because of that limit")]
    pub skipped_reports: usize,
    pub run: MavenRunResult,
}

impl MavenLifecycleResult {
    fn new(build: MavenBuildResult, reports: Option<TestReportOutcome>) -> Self {
        let (report_status, reports) = match reports {
            Some(reports) => (Some(reports.status.clone()), reports),
            None => (None, TestReportOutcome::missing()),
        };
        Self {
            outcome: build.outcome,
            policy_notice: build.policy_notice,
            compiler_diagnostics: build.compiler_diagnostics,
            reactor_summary: build.reactor_summary,
            report_status,
            report_sources: reports.sources,
            summary: reports.summary,
            failures: reports.failures,
            report_error: reports.error,
            report_errors: reports.file_errors,
            incomplete: reports.skipped > 0,
            skipped_reports: reports.skipped,
            run: build.run,
        }
    }

    /// Applies the `output` selector to the raw Maven output only.
    pub fn apply_output(&mut self, mode: MavenOutputMode) {
        self.run.apply_output(mode);
    }
}

/// What the test reports that one Maven run wrote or updated say.
struct TestReportOutcome {
    status: TestReportStatus,
    sources: Vec<ReportSource>,
    summary: Option<TestSummary>,
    failures: Vec<TestFailureDetail>,
    error: Option<String>,
    /// One entry per report file that could not be read.
    file_errors: Vec<String>,
    /// Report files of this run beyond the limit of their report set, which were not read.
    skipped: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl TestReportOutcome {
    fn missing() -> Self {
        Self {
            status: TestReportStatus::Missing,
            sources: Vec::new(),
            summary: None,
            failures: Vec::new(),
            error: None,
            file_errors: Vec::new(),
            skipped: 0,
        }
    }

    fn invalid(error: String) -> Self {
        Self {
            status: TestReportStatus::Invalid,
            error: Some(error),
            ..Self::missing()
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct LastTestFailures {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<TestSummary>,
    pub failures: Vec<TestFailureDetail>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Maven dependency scope")]
pub enum DependencyScope {
    Compile,
    Provided,
    Runtime,
    Test,
    System,
}

impl DependencyScope {
    fn argument(self) -> &'static str {
        match self {
            Self::Compile => "compile",
            Self::Provided => "provided",
            Self::Runtime => "runtime",
            Self::Test => "test",
            Self::System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Which classpath to resolve: build (compile) or test")]
pub enum ClasspathKind {
    Build,
    Test,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct EffectiveCoordinate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct EffectiveDependency {
    pub group_id: String,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    pub exclusions: Vec<EffectiveExclusion>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct EffectiveExclusion {
    pub group_id: String,
    pub artifact_id: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct EffectivePlugin {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct EffectiveProject {
    pub coordinate: EffectiveCoordinate,
    pub packaging: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<EffectiveCoordinate>,
    pub properties: BTreeMap<String, String>,
    pub dependencies: Vec<EffectiveDependency>,
    pub dependency_management: Vec<EffectiveDependency>,
    pub plugins: Vec<EffectivePlugin>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Diagnostic result state: available, missing (Maven wrote no effective POM) or invalid (the effective POM or Maven run was unusable)"
)]
pub enum DiagnosticStatus {
    Available,
    Missing,
    Invalid,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct EffectivePomResult {
    #[schemars(description = "Whether the effective POM could be produced and parsed")]
    pub status: DiagnosticStatus,
    pub projects: Vec<EffectiveProject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub build: MavenBuildResult,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyNode {
    pub depth: usize,
    pub coordinate: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyTreeResult {
    pub dependencies: Vec<DependencyNode>,
    #[schemars(
        description = "The dependency list may be partial because Maven stdout was truncated (MAX_MAVEN_OUTPUT_BYTES); an empty or short list does not prove absence"
    )]
    pub incomplete: bool,
    pub build: MavenBuildResult,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Resolution result state: available, empty (no matching dependency), incomplete (partial result), resolution_failed (Maven could not resolve) or invalid (output could not be parsed)"
)]
pub enum DependencyResolutionStatus {
    Available,
    Empty,
    Incomplete,
    ResolutionFailed,
    Invalid,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "How Maven treated one dependency path: selected, conflict_omitted (another version won), duplicate_omitted or excluded"
)]
pub enum DependencyPathStatus {
    Selected,
    ConflictOmitted,
    DuplicateOmitted,
    Excluded,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Why Maven selected a version: direct_declaration, nearest_definition, dependency_management or only_candidate"
)]
pub enum DependencySelectionReason {
    DirectDeclaration,
    NearestDefinition,
    DependencyManagement,
    OnlyCandidate,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyPathNode {
    pub coordinate: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyResolutionPath {
    pub module: String,
    pub nodes: Vec<DependencyPathNode>,
    pub requested_version: String,
    pub status: DependencyPathStatus,
    pub annotations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyResolutionExplanation {
    pub artifact: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_version: Option<String>,
    pub requested_versions: Vec<String>,
    pub selection_reasons: Vec<DependencySelectionReason>,
    pub paths: Vec<DependencyResolutionPath>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyResolutionResult {
    #[schemars(description = "Resolution state of the explanation request")]
    pub status: DependencyResolutionStatus,
    pub explanations: Vec<DependencyResolutionExplanation>,
    #[schemars(
        description = "The explanations may be partial (Maven output was truncated or malformed or the result limit was reached); an empty result does not prove absence"
    )]
    pub incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub build: MavenBuildResult,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MavenClasspathResult {
    pub artifacts: Vec<String>,
    #[schemars(
        description = "The classpath may be partial (Maven output was truncated or missing, or an entry is not a Maven-repository coordinate, such as a reactor output)"
    )]
    pub incomplete: bool,
    pub build: MavenBuildResult,
}

#[derive(Debug, Clone)]
pub struct MavenClasspathPaths {
    pub artifacts: Vec<String>,
    pub paths: Vec<PathBuf>,
    pub incomplete: bool,
    /// Set when the classpath file list itself is unreliable (truncated stdout, a missing
    /// classpath marker, or a relative entry), unlike `incomplete`, which also reports
    /// entries that are not Maven-repository coordinates, such as reactor outputs.
    pub paths_incomplete: bool,
    pub build: MavenBuildResult,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageCounter {
    pub missed: u64,
    pub covered: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema, PartialEq)]
pub struct CoverageMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub methods: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<CoverageCounter>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct ModuleCoverage {
    pub module: String,
    pub metrics: CoverageMetrics,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "JaCoCo report state: available, missing (no report), stale (older than the module sources or tests) or invalid (unreadable or malformed)"
)]
pub enum CoverageStatus {
    Available,
    Missing,
    Stale,
    Invalid,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageSummaryResult {
    #[schemars(description = "Whether JaCoCo reports were found, current and readable")]
    pub status: CoverageStatus,
    pub project_metrics: CoverageMetrics,
    pub reports: Vec<ModuleCoverage>,
    pub missing_modules: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(
        description = "There are more JaCoCo reports than the limit of 4096; the oldest ones were not read, so the coverage is partial"
    )]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(description = "Number of JaCoCo reports that were not read because of that limit")]
    pub skipped_reports: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageGap {
    pub module: String,
    pub package_name: String,
    pub class_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction: Option<CoverageCounter>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageGapResult {
    #[schemars(description = "Whether JaCoCo reports were found, current and readable")]
    pub status: CoverageStatus,
    pub gaps: Vec<CoverageGap>,
    pub missing_modules: Vec<String>,
    #[schemars(
        description = "The gap list was cut at the result limit, or JaCoCo reports were skipped (see skipped_reports); further gaps exist beyond the listed ones"
    )]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(
        description = "Number of JaCoCo reports that were not read because there are more than 4096"
    )]
    pub skipped_reports: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl MavenBuildResult {
    /// Applies the `output` selector to the raw Maven output; the classification and the
    /// diagnostics were derived from the full output and stay unchanged.
    pub fn apply_output(&mut self, mode: MavenOutputMode) {
        self.run.apply_output(mode);
    }

    pub fn from_run(run: MavenRunResult) -> Self {
        let combined = format!("{}\n{}", run.stdout, run.stderr);
        let combined = strip_ansi(&combined);
        let lowercase = combined.to_lowercase();
        let policy_notice = offline_resolution_policy_notice(&run.status, &lowercase);
        let outcome = match run.status {
            MavenRunStatus::Success => MavenBuildOutcome::Success,
            MavenRunStatus::Timeout => MavenBuildOutcome::Timeout,
            MavenRunStatus::RunnerError => MavenBuildOutcome::RunnerError,
            MavenRunStatus::BuildFailure
                if lowercase.contains("compilation error")
                    || lowercase.contains("compilation failure") =>
            {
                MavenBuildOutcome::CompilationError
            }
            MavenRunStatus::BuildFailure
                if lowercase.contains("there are test failures")
                    || reports_test_failures(&combined) =>
            {
                MavenBuildOutcome::TestFailure
            }
            MavenRunStatus::BuildFailure => MavenBuildOutcome::BuildFailure,
        };
        let compiler_diagnostics = compiler_diagnostics(&combined);
        let reactor_summary = parse_reactor_summary(&combined);
        Self {
            outcome,
            policy_notice,
            compiler_diagnostics,
            reactor_summary,
            run,
        }
    }
}

fn offline_resolution_policy_notice(
    status: &MavenRunStatus,
    lowercase_output: &str,
) -> Option<String> {
    const NOTICE: &str = "Maven could not resolve a remote artifact because maven-mcp is running Maven offline. This can be an intentional security policy or missing MCP server configuration and is not necessarily a project error. If remote resolution is intended for this trusted project, set MAVEN_EXECUTION_NETWORK=true in the MCP server environment and restart the server.";

    matches!(status, MavenRunStatus::BuildFailure)
        .then_some(lowercase_output)
        .filter(|output| {
            // Resolver 1.x names the repository; older Aether releases only the offline system.
            (output.contains("cannot access") && output.contains("in offline mode"))
                || output.contains("the repository system is offline")
        })
        .map(|_| NOTICE.to_owned())
}

#[derive(Debug, Clone)]
pub struct MavenRunner {
    root: PathBuf,
    executable: MavenExecutable,
    project: MavenProject,
    reactor_coordinates: ReactorCoordinates,
    module_locations: BTreeMap<String, ModuleLocation>,
    missing_module_paths: Vec<PathBuf>,
    /// Canonical module directories outside the root and their project-relative spelling,
    /// innermost first, which output redaction replaces.
    outside_directories: Vec<(PathBuf, String)>,
    timeout: Duration,
    max_output_bytes: usize,
    max_results: usize,
    network_enabled: bool,
    java_environment: JavaEnvironment,
    child_environment: ChildEnvironment,
    execution_repository: Option<PathBuf>,
    allow_arbitrary_execution: bool,
    permit: Arc<Semaphore>,
    last_test_result: Arc<RwLock<Option<FocusedTestResult>>>,
    /// Estimated heap size of `last_test_result`, readable without awaiting its lock.
    last_test_result_bytes: Arc<AtomicU64>,
}

impl MavenRunner {
    pub fn discover(config: &ProjectExecutionConfig) -> Result<Self> {
        let root = canonical_project_root(&config.project_root)?;
        Self::discover_canonical(
            root,
            &MavenExecutionConfig {
                trusted_project_directories: Vec::new(),
                maven_executable: config.maven_executable.clone(),
                execution_repository: config.execution_repository.clone(),
                timeout: config.timeout,
                max_output_bytes: config.max_output_bytes,
                max_results: config.max_results,
                network_enabled: config.network_enabled,
                allow_arbitrary_execution: config.allow_arbitrary_execution,
                java_environment: config.java_environment.clone(),
                child_environment: config.child_environment.clone(),
            },
        )
    }

    pub fn discover_root(root: PathBuf, config: &MavenExecutionConfig) -> Result<Self> {
        let root = canonical_project_root(&root)?;
        Self::discover_canonical(root, config)
    }

    pub fn discover_canonical(root: PathBuf, config: &MavenExecutionConfig) -> Result<Self> {
        Self::discover_canonical_with_permit(root, config, Arc::new(Semaphore::new(1)))
    }

    pub fn discover_canonical_with_permit(
        root: PathBuf,
        config: &MavenExecutionConfig,
        permit: Arc<Semaphore>,
    ) -> Result<Self> {
        if !root.is_dir() || !root.join("pom.xml").is_file() {
            bail!("project_path must contain a root pom.xml");
        }
        let executable = select_executable(
            &root,
            config.maven_executable.as_deref(),
            config.network_enabled,
            &config.child_environment,
        )
        .map_err(UnusableExecutable)?;
        let reactor = discover_project(
            &root,
            matches!(executable, MavenExecutable::Wrapper(_)),
            &config.trusted_project_directories,
        )?;
        let outside_directories = outside_directories(&root, &reactor.locations);
        let execution_repository = config
            .execution_repository
            .as_ref()
            .map(|path| canonicalize_directory(path, "MAVEN_EXECUTION_REPO_PATH"))
            .transpose()?;
        Ok(Self {
            root,
            executable,
            project: reactor.project,
            reactor_coordinates: reactor.coordinates,
            module_locations: reactor.locations,
            missing_module_paths: reactor.missing_paths,
            outside_directories,
            timeout: config.timeout,
            max_output_bytes: config.max_output_bytes,
            max_results: config.max_results,
            network_enabled: config.network_enabled,
            java_environment: config.java_environment.clone(),
            child_environment: config.child_environment.clone(),
            execution_repository,
            allow_arbitrary_execution: config.allow_arbitrary_execution,
            permit,
            last_test_result: Arc::new(RwLock::new(None)),
            last_test_result_bytes: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Whether the selected Maven Wrapper can no longer be executed. A permission change
    /// leaves the project fingerprint as it is, so the cached runner is checked for it.
    pub fn wrapper_lost_executable_bit(&self) -> bool {
        matches!(&self.executable, MavenExecutable::Wrapper(wrapper)
            if !is_executable(wrapper).unwrap_or(false))
    }

    /// The canonical project root that the runner was discovered for.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn project(&self) -> &MavenProject {
        &self.project
    }

    pub fn reactor_coordinates(&self) -> &ReactorCoordinates {
        &self.reactor_coordinates
    }

    /// Re-reads the reactor model and executable selection from disk. The result shares this
    /// runner's last focused-test state, so a POM edit does not discard earlier failures.
    pub fn rediscover(
        &self,
        config: &MavenExecutionConfig,
        permit: Arc<Semaphore>,
    ) -> Result<Self> {
        let mut runner = Self::discover_canonical_with_permit(self.root.clone(), config, permit)?;
        runner.last_test_result = Arc::clone(&self.last_test_result);
        runner.last_test_result_bytes = Arc::clone(&self.last_test_result_bytes);
        Ok(runner)
    }

    /// Estimated heap retained by the last focused-test result this runner keeps.
    pub fn retained_test_result_bytes(&self) -> u64 {
        self.last_test_result_bytes.load(Ordering::Relaxed)
    }

    /// The root project and every discovered reactor module as
    /// [`crate::index::ReactorLayout`] names them.
    pub fn module_layout(&self) -> Vec<PathBuf> {
        let mut layout = vec![self.root.clone()];
        let locations = self.module_locations.values();
        layout.extend(locations.map(ModuleLocation::layout_path));
        layout.sort();
        layout.dedup();
        layout
    }

    /// The POMs of the root project and every discovered reactor module.
    pub fn reactor_poms(&self) -> Vec<PathBuf> {
        let locations = self.module_locations.values();
        std::iter::once(self.root.join("pom.xml"))
            .chain(locations.map(|location| location.declared_pom.clone()))
            .collect()
    }

    /// The directory of the root project (`.`) or of a reactor module.
    fn module_directory(&self, selector: &str) -> PathBuf {
        self.module_locations
            .get(selector)
            .map_or_else(|| self.root.clone(), |location| location.directory.clone())
    }

    /// Files whose content defines the reactor model and the Maven invocation: every module
    /// POM, also a missing one, the selected executable, the Maven Wrapper and the `.mvn`
    /// project configuration.
    pub fn fingerprint_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![
            self.executable.path().to_owned(),
            self.root.join("mvnw"),
            self.root.join(".mvn/wrapper/maven-wrapper.properties"),
            self.root.join(".mvn/maven.config"),
            self.root.join(".mvn/jvm.config"),
            self.root.join(".mvn/extensions.xml"),
        ];
        paths.extend(self.reactor_poms());
        paths.extend(self.missing_module_paths.iter().cloned());
        paths.sort();
        paths.dedup();
        paths
    }

    /// Directories of the Maven installation that can change dependency resolution: the
    /// global `conf` (settings, toolchains, properties) and `lib/ext` extensions. A system
    /// executable's installation is `bin/..`; the Maven Wrapper's installations are every
    /// distribution below `$MAVEN_USER_HOME/wrapper/dists` (default `~/.m2`).
    pub fn installation_configuration(&self) -> Vec<PathBuf> {
        let homes = match &self.executable {
            MavenExecutable::System(executable) => executable
                .parent()
                .and_then(Path::parent)
                .map(Path::to_owned)
                .into_iter()
                .collect(),
            MavenExecutable::Wrapper(_) => wrapper_distribution_homes(),
        };
        homes
            .into_iter()
            .flat_map(|home| [home.join("conf"), home.join("lib/ext")])
            .collect()
    }

    pub async fn run(&self, invocation: &MavenInvocation) -> MavenRunResult {
        let started = Instant::now();
        let arguments = match self.arguments(invocation) {
            Ok(arguments) => arguments,
            Err(error) => return self.runner_error(started, error.to_string()),
        };
        self.execute(MavenOperation::Lifecycle, arguments).await
    }

    pub async fn run_arguments(&self, arguments: &[String]) -> Result<MavenRunResult> {
        if arguments.iter().any(|argument| argument.contains('\0')) {
            bail!("Maven arguments must not contain NUL bytes");
        }
        let arguments = self.arbitrary_arguments(arguments)?;
        Ok(self.execute(MavenOperation::Arguments, arguments).await)
    }

    /// The caller's arguments unchanged when the host allows arbitrary execution; otherwise
    /// the allowed ones behind the host's network and repository settings, which come first so
    /// that no caller option can consume them.
    fn arbitrary_arguments(&self, arguments: &[String]) -> Result<Vec<OsString>> {
        let mut enforced = Vec::new();
        if !self.allow_arbitrary_execution {
            if let Some(argument) = argument_policy::denied_argument(arguments) {
                bail!(
                    "run_maven rejected the argument {argument:?}: it can change the resolution roots, run programs or publish artifacts. The operator can allow it by setting MAVEN_ALLOW_ARBITRARY_EXECUTION=true in the MCP server environment and restarting the server."
                );
            }
            enforced = self.policy_arguments();
        }
        enforced.extend(arguments.iter().map(OsString::from));
        Ok(enforced)
    }

    /// Runs the allowlisted lifecycle phase; the phases that run tests also return the test
    /// reports of the run.
    pub async fn run_lifecycle(&self, invocation: &MavenInvocation) -> MavenLifecycleResult {
        if !invocation.phase.runs_tests() {
            let build = MavenBuildResult::from_run(self.run(invocation).await);
            return MavenLifecycleResult::new(build, None);
        }
        let started = Instant::now();
        let refused = |error: String| {
            MavenLifecycleResult::new(
                MavenBuildResult::from_run(self.runner_error(started, error)),
                Some(TestReportOutcome::missing()),
            )
        };
        let arguments = match self.arguments(invocation) {
            Ok(arguments) => arguments,
            Err(error) => return refused(error.to_string()),
        };
        let (permit, wait) = match self.acquire_permit(MavenOperation::Lifecycle).await {
            Ok(acquired) => acquired,
            Err(error) => return refused(error.to_string()),
        };
        let (build, reports, _permit) = self
            .execute_with_test_reports(
                MavenOperation::Lifecycle,
                arguments,
                (permit, wait),
                &mut |_| {},
            )
            .await;
        MavenLifecycleResult::new(build, Some(reports))
    }

    /// Runs Maven and reads the test reports that this run wrote or updated, while holding the
    /// global permit, so no other run can write reports in between. The permit is returned
    /// unless the report work failed unexpectedly.
    async fn execute_with_test_reports(
        &self,
        operation: MavenOperation,
        arguments: Vec<OsString>,
        (permit, wait): (OwnedSemaphorePermit, Duration),
        observe_stdout: &mut (dyn FnMut(&[u8]) + Send),
    ) -> (
        MavenBuildResult,
        TestReportOutcome,
        Option<OwnedSemaphorePermit>,
    ) {
        let requested = Instant::now();
        let runner = self.clone();
        let snapshot = report_job(permit, move || {
            report_files::test_reports(&runner.report_directories())
        });
        let (permit, before) = match snapshot.await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let result = self.runner_error(requested, error.to_string());
                return (
                    MavenBuildResult::from_run(result),
                    TestReportOutcome::missing(),
                    None,
                );
            }
        };
        let executed = self
            .execute_permitted(
                operation,
                arguments,
                Instant::now(),
                wait,
                None,
                observe_stdout,
            )
            .await;
        let mut build = MavenBuildResult::from_run(executed.result);
        let runner = self.clone();
        let parsed = report_job(permit, move || runner.updated_test_reports(before));
        let (permit, reports) = match parsed.await {
            Ok((permit, Ok(reports))) => (Some(permit), reports),
            Ok((permit, Err(error))) => (
                Some(permit),
                TestReportOutcome::invalid(self.redacted(&error.to_string())),
            ),
            Err(error) => (None, TestReportOutcome::invalid(error.to_string())),
        };
        // A timeout, runner error or compilation error says more than the reports do.
        let overridable = matches!(
            build.outcome,
            MavenBuildOutcome::Success | MavenBuildOutcome::BuildFailure
        );
        if overridable
            && reports
                .summary
                .as_ref()
                .is_some_and(|summary| summary.failed > 0 || summary.errors > 0)
        {
            build.outcome = MavenBuildOutcome::TestFailure;
        }
        (build, reports, permit)
    }

    /// Reads the reports that are new or newer than in `before`, at most `MAX_XML_FILES` per
    /// report set, newest first. Blocking.
    fn updated_test_reports(
        &self,
        before: Result<BTreeMap<PathBuf, SystemTime>>,
    ) -> Result<TestReportOutcome> {
        let before = before?;
        let mut updated: BTreeMap<Option<ReportSource>, Vec<(SystemTime, PathBuf)>> =
            BTreeMap::new();
        for (path, modified) in report_files::test_reports(&self.report_directories())? {
            if before
                .get(&path)
                .is_none_or(|previous| modified > *previous)
            {
                let source = ReportSource::of_report(&path);
                updated.entry(source).or_default().push((modified, path));
            }
        }
        let mut paths = Vec::new();
        let mut skipped = 0;
        for reports in updated.into_values() {
            let (kept, left_out) = report_files::newest(reports, crate::config::MAX_XML_FILES);
            paths.extend(kept);
            skipped += left_out;
        }
        paths.sort();
        let mut outcome = parse_test_reports(&paths, &mut self.reactor_sources(), |text| {
            self.redacted(text)
        })
        .into_outcome();
        outcome.skipped = skipped;
        Ok(outcome)
    }

    fn reactor_sources(&self) -> ReactorSources<'_> {
        let modules = self.module_locations.iter();
        ReactorSources::new(
            &self.root,
            modules.map(|(selector, location)| (selector.as_str(), location.directory.as_path())),
        )
    }

    /// Selector and directory of the root project and every reactor module, for report
    /// discovery. A directory that no longer resolves to itself is left out, because it may
    /// now lead outside the trusted directory trees.
    fn report_modules(&self) -> Vec<(String, PathBuf)> {
        let mut seen = BTreeSet::new();
        let modules = self.module_locations.iter();
        std::iter::once((".", self.root.as_path()))
            .chain(
                modules
                    .map(|(selector, location)| (selector.as_str(), location.directory.as_path())),
            )
            .filter(|(_, directory)| is_in_place(directory) && seen.insert(directory.to_path_buf()))
            .map(|(selector, directory)| (selector.to_owned(), directory.to_owned()))
            .collect()
    }

    fn report_directories(&self) -> Vec<PathBuf> {
        let modules = self.report_modules().into_iter();
        modules.map(|(_, directory)| directory).collect()
    }

    pub async fn run_focused_test(&self, invocation: &FocusedTestInvocation) -> FocusedTestResult {
        let started = Instant::now();
        let refused = |error: String| {
            focused_test_result(
                MavenBuildResult::from_run(self.runner_error(started, error)),
                TestReportOutcome::missing(),
                None,
            )
        };
        let prepared = focused_test_selector(invocation).and_then(|selector| {
            let arguments = self.focused_test_arguments(invocation, &selector)?;
            Ok((selector, arguments))
        });
        let (selector, arguments) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return refused(error.to_string()),
        };
        let (permit, wait) = match self.acquire_permit(MavenOperation::FocusedTest).await {
            Ok(acquired) => acquired,
            Err(error) => return refused(error.to_string()),
        };
        // The scanner reads all of stdout, also what the bounded output does not keep.
        let mut scanner = TestGoalScanner::new(invocation.kind);
        let (build, mut reports, _permit) = self
            .execute_with_test_reports(
                MavenOperation::FocusedTest,
                arguments,
                (permit, wait),
                &mut |chunk| scanner.feed(chunk),
            )
            .await;
        let output = scanner.finish();
        let succeeded = build.run.status == MavenRunStatus::Success;
        let tests_executed = reports.account_for_executed_tests(&selector, output, succeeded);
        let result = focused_test_result(build, reports, tests_executed);
        let mut last_test_result = self.last_test_result.write().await;
        self.last_test_result_bytes
            .store(focused_test_result_bytes(&result), Ordering::Relaxed);
        *last_test_result = Some(result.clone());
        drop(last_test_result);
        result
    }

    pub async fn last_test_failures(&self) -> LastTestFailures {
        let result = self.last_test_result.read().await;
        result.as_ref().map_or(
            LastTestFailures {
                available: false,
                summary: None,
                failures: Vec::new(),
            },
            |result| LastTestFailures {
                available: true,
                summary: result.summary.clone(),
                failures: result.failures.clone(),
            },
        )
    }

    /// The test classes of the project or of one reactor module, filtered by a
    /// case-insensitive `query` and cut at `limit`, which `MAX_RESULTS` caps. Blocking.
    pub fn test_classes(
        &self,
        module: Option<&str>,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<TestClassList> {
        let selected = module
            .map(|module| {
                self.require_module(module)?;
                let directory = self.module_directory(module);
                if !is_in_place(&directory) {
                    bail!("cannot read the selected module");
                }
                Ok(directory)
            })
            .transpose()?;
        let filter = test_classes::TestClassFilter {
            module: selected.as_deref(),
            query,
            limit: limit.unwrap_or(self.max_results).clamp(1, self.max_results),
        };
        test_classes::list(&self.root, &self.report_directories(), &filter)
    }

    pub async fn effective_pom(&self, module: Option<&str>) -> EffectivePomResult {
        let started = Instant::now();
        let (_permit, wait) = match self.acquire_permit(MavenOperation::EffectivePom).await {
            Ok(acquired) => acquired,
            Err(error) => {
                return EffectivePomResult {
                    status: DiagnosticStatus::Invalid,
                    projects: Vec::new(),
                    error: Some(error.to_string()),
                    build: MavenBuildResult::from_run(
                        self.runner_error(started, error.to_string()),
                    ),
                };
            }
        };
        let mut arguments = match self.base_arguments(module, false) {
            Ok(arguments) => arguments,
            Err(error) => {
                return EffectivePomResult {
                    status: DiagnosticStatus::Invalid,
                    projects: Vec::new(),
                    error: Some(error.to_string()),
                    build: MavenBuildResult::from_run(
                        self.runner_error(started, error.to_string()),
                    ),
                };
            }
        };
        // The project is only written after the permit wait, which it may have changed in.
        let output_directory = match self.maven_output_directory("effective POM") {
            Ok(directory) => directory,
            Err(error) => {
                return EffectivePomResult {
                    status: DiagnosticStatus::Invalid,
                    projects: Vec::new(),
                    error: Some(self.redacted(&error.to_string())),
                    build: MavenBuildResult::from_run(
                        self.runner_error(started, error.to_string()),
                    ),
                };
            }
        };
        let output = match EffectivePomOutput::prepare(self, &output_directory) {
            Ok(output) => output,
            Err(error) => {
                return EffectivePomResult {
                    status: DiagnosticStatus::Invalid,
                    projects: Vec::new(),
                    error: Some(error.to_string()),
                    build: MavenBuildResult::from_run(
                        self.runner_error(started, error.to_string()),
                    ),
                };
            }
        };
        arguments.push(OsString::from("help:effective-pom"));
        arguments.push(OsString::from(format!(
            "-Doutput={}",
            output.path.display()
        )));
        let build = MavenBuildResult::from_run(
            self.execute_permitted(
                MavenOperation::EffectivePom,
                arguments,
                Instant::now(),
                wait,
                Some(&output),
                &mut |_| {},
            )
            .await
            .result,
        );
        // A run that ended in `runner_error` has no output of its own to read.
        let ran = !matches!(build.run.status, MavenRunStatus::RunnerError);
        if ran && let Err(error) = output.require_contained() {
            return EffectivePomResult {
                status: DiagnosticStatus::Invalid,
                projects: Vec::new(),
                error: Some(self.redacted(&error.to_string())),
                build,
            };
        }
        if !ran || !output.path.exists() {
            return EffectivePomResult {
                status: DiagnosticStatus::Missing,
                projects: Vec::new(),
                error: None,
                build,
            };
        }
        match parse_effective_pom(&output.path) {
            Ok(projects) => EffectivePomResult {
                status: DiagnosticStatus::Available,
                projects,
                error: None,
                build,
            },
            Err(error) => EffectivePomResult {
                status: DiagnosticStatus::Invalid,
                projects: Vec::new(),
                error: Some(self.redacted(&error.to_string())),
                build,
            },
        }
    }

    /// Creates `target/maven-mcp` one level at a time, so that nothing is created through a
    /// symlink that leads outside the project.
    fn maven_output_directory(&self, label: &str) -> Result<PathBuf> {
        self.require_unchanged_root()?;
        let mut directory = self.root.clone();
        for name in ["target", "maven-mcp"] {
            directory.push(name);
            if let Err(error) = std::fs::create_dir(&directory)
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(error)
                    .with_context(|| format!("cannot prepare {label} output directory"));
            }
            directory = directory
                .canonicalize()
                .with_context(|| format!("cannot prepare {label} output directory"))?;
            if !directory.starts_with(&self.root) {
                bail!("{label} output escaped project root");
            }
        }
        Ok(directory)
    }

    pub async fn dependency_tree(
        &self,
        module: Option<&str>,
        scope: Option<DependencyScope>,
        coordinate_filter: Option<&str>,
    ) -> DependencyTreeResult {
        let started = Instant::now();
        if let Some(filter) = coordinate_filter
            && let Err(error) = validate_coordinate_filter(filter)
        {
            return DependencyTreeResult {
                dependencies: Vec::new(),
                incomplete: false,
                build: MavenBuildResult::from_run(self.runner_error(started, error.to_string())),
            };
        }
        let mut arguments = match self.base_arguments(module, false) {
            Ok(arguments) => arguments,
            Err(error) => {
                return DependencyTreeResult {
                    dependencies: Vec::new(),
                    incomplete: false,
                    build: MavenBuildResult::from_run(
                        self.runner_error(started, error.to_string()),
                    ),
                };
            }
        };
        arguments.push(OsString::from("dependency:tree"));
        arguments.push(OsString::from("-DoutputType=text"));
        if let Some(scope) = scope {
            arguments.push(OsString::from(format!("-Dscope={}", scope.argument())));
        }
        if let Some(filter) = coordinate_filter {
            arguments.push(OsString::from(format!("-Dincludes={filter}")));
        }
        let executed = self
            .execute_with_raw_stdout(MavenOperation::DependencyTree, arguments)
            .await;
        let run = executed.result;
        let incomplete = run.stdout_truncated;
        let dependencies = parse_dependency_tree(&executed.raw_stdout);
        DependencyTreeResult {
            dependencies,
            incomplete,
            build: MavenBuildResult::from_run(run),
        }
    }

    pub async fn explain_dependency_resolution(
        &self,
        module: Option<&str>,
        scope: Option<DependencyScope>,
        coordinate_filter: Option<&str>,
    ) -> DependencyResolutionResult {
        let started = Instant::now();
        if let Some(filter) = coordinate_filter
            && let Err(error) = validate_coordinate_filter(filter)
        {
            return invalid_dependency_resolution(
                MavenBuildResult::from_run(self.runner_error(started, error.to_string())),
                error.to_string(),
            );
        }
        let mut arguments = match self.base_arguments(module, false) {
            Ok(arguments) => arguments,
            Err(error) => {
                return invalid_dependency_resolution(
                    MavenBuildResult::from_run(self.runner_error(started, error.to_string())),
                    error.to_string(),
                );
            }
        };
        arguments.push(OsString::from("dependency:tree"));
        arguments.push(OsString::from("-DoutputType=text"));
        arguments.push(OsString::from("-Dverbose"));
        if let Some(scope) = scope {
            arguments.push(OsString::from(format!("-Dscope={}", scope.argument())));
        }

        let executed = self
            .execute_with_raw_stdout(MavenOperation::DependencyResolution, arguments)
            .await;
        let run = executed.result;
        let output_truncated = run.stdout_truncated;
        let build = MavenBuildResult::from_run(run);
        if build.outcome != MavenBuildOutcome::Success {
            return DependencyResolutionResult {
                status: DependencyResolutionStatus::ResolutionFailed,
                explanations: Vec::new(),
                incomplete: output_truncated,
                error: None,
                build,
            };
        }
        let parsed = parse_dependency_resolution(&executed.raw_stdout, &self.project);
        let mut explanations = parsed.explanations;
        if let Some(filter) = coordinate_filter {
            explanations.retain(|explanation| coordinate_matches(filter, explanation));
        }
        let result_limit_reached = explanations.len() > self.max_results;
        explanations.truncate(self.max_results);
        let incomplete = output_truncated || result_limit_reached;
        let status = if parsed.malformed {
            DependencyResolutionStatus::Invalid
        } else if incomplete {
            DependencyResolutionStatus::Incomplete
        } else if explanations.is_empty() {
            DependencyResolutionStatus::Empty
        } else {
            DependencyResolutionStatus::Available
        };
        DependencyResolutionResult {
            status,
            explanations,
            incomplete: incomplete || parsed.malformed,
            error: parsed
                .malformed
                .then(|| "Maven dependency tree contained malformed dependency entries".to_owned()),
            build,
        }
    }

    pub async fn build_classpath(
        &self,
        module: Option<&str>,
        kind: ClasspathKind,
    ) -> MavenClasspathResult {
        let result = self.build_classpath_paths(module, kind).await;
        MavenClasspathResult {
            artifacts: result.artifacts,
            incomplete: result.incomplete,
            build: result.build,
        }
    }

    pub async fn build_classpath_paths(
        &self,
        module: Option<&str>,
        kind: ClasspathKind,
    ) -> MavenClasspathPaths {
        let started = Instant::now();
        let refused = |error: String| MavenClasspathPaths {
            artifacts: Vec::new(),
            paths: Vec::new(),
            incomplete: false,
            paths_incomplete: false,
            build: MavenBuildResult::from_run(self.runner_error(started, error)),
        };
        let mut arguments = match self.base_arguments(module, false) {
            Ok(arguments) => arguments,
            Err(error) => return refused(error.to_string()),
        };
        arguments.push(OsString::from("dependency:build-classpath"));
        arguments.push(OsString::from(match kind {
            ClasspathKind::Build => "-DincludeScope=compile",
            ClasspathKind::Test => "-DincludeScope=test",
        }));
        arguments.push(OsString::from("-Dmdep.outputAbsoluteArtifactFilename=true"));
        let (_permit, wait) = match self.acquire_permit(MavenOperation::Classpath).await {
            Ok(acquired) => acquired,
            Err(error) => return refused(error.to_string()),
        };
        // The project is only written after the permit wait, which it may have changed in.
        // Without a usable output directory the classpath is read from stdout.
        let output = ClasspathOutput::prepare(self).ok();
        arguments.extend(output.as_ref().map(ClasspathOutput::argument));
        let executed = self
            .execute_permitted(
                MavenOperation::Classpath,
                arguments,
                Instant::now(),
                wait,
                output.as_ref().map(|output| output as &dyn ProjectOutput),
                &mut |_| {},
            )
            .await;
        let run = executed.result;
        // A run that ended in `runner_error` has no output of its own to read.
        let files = match &output {
            Some(output) if run.status != MavenRunStatus::RunnerError => output.read(),
            _ => ClasspathFiles::default(),
        };
        drop(output);
        self.classpath_of_run(run, &executed.raw_stdout, &files)
    }

    /// The classpath of the files that the run wrote. A dependency plugin that ignores the
    /// output file property writes none and prints every classpath to stdout instead.
    fn classpath_of_run(
        &self,
        run: MavenRunResult,
        raw_stdout: &str,
        files: &ClasspathFiles,
    ) -> MavenClasspathPaths {
        let stdout = strip_ansi(&run.stdout);
        let redacted: Vec<String>;
        // `raw` holds the paths to index, `shown` the same lines as the result may name them.
        let (raw, shown, missing) = if files.count == 0 && !files.unreadable {
            let (raw, missing) = classpath_lines(raw_stdout);
            (raw, classpath_lines(&stdout).0, missing)
        } else {
            let raw: Vec<&str> = files
                .contents
                .iter()
                .map(|content| content.trim())
                .collect();
            redacted = raw.iter().map(|line| self.redacted(line)).collect();
            // A log without goal lines, such as with `-q`, cannot show that a file is missing.
            let executed = executed_modules(raw_stdout);
            let missing = files.unreadable || executed == 0 || files.count < executed;
            (raw, redacted.iter().map(String::as_str).collect(), missing)
        };
        let (artifacts, not_coordinates) = parse_classpath(&shown);
        let (paths, relative) = parse_classpath_paths(&raw);
        let paths_incomplete = run.stdout_truncated || missing || relative;
        MavenClasspathPaths {
            artifacts,
            paths,
            incomplete: paths_incomplete || not_coordinates,
            paths_incomplete,
            build: MavenBuildResult::from_run(run),
        }
    }

    pub fn jacoco_coverage(&self) -> CoverageSummaryResult {
        match self.read_jacoco_reports() {
            Ok(reports) => coverage_summary(reports),
            Err(error) => CoverageSummaryResult {
                status: CoverageStatus::Invalid,
                project_metrics: CoverageMetrics::default(),
                reports: Vec::new(),
                missing_modules: Vec::new(),
                incomplete: false,
                skipped_reports: 0,
                error: Some(error.to_string()),
            },
        }
    }

    pub fn jacoco_coverage_gaps(&self, limit: Option<usize>) -> CoverageGapResult {
        let limit = limit.unwrap_or(self.max_results).min(self.max_results);
        match self.read_jacoco_reports() {
            Ok(reports) => coverage_gaps(reports, limit),
            Err(error) => CoverageGapResult {
                status: CoverageStatus::Invalid,
                gaps: Vec::new(),
                missing_modules: Vec::new(),
                incomplete: false,
                skipped_reports: 0,
                error: Some(error.to_string()),
            },
        }
    }

    fn read_jacoco_reports(&self) -> Result<ParsedCoverageReports> {
        let expected = self.coverage_module_roots();
        let (paths, skipped) =
            report_files::jacoco_reports(&self.report_modules(), crate::config::MAX_XML_FILES)?;
        let mut loaded = Vec::new();
        let mut xml_budget = crate::config::XmlBudget::default();
        for (owner, path) in paths {
            crate::blocking::checkpoint()?;
            let xml = xml_budget.read_report(&path).map_err(|error| {
                if error.is::<quick_xml::Error>() {
                    anyhow::anyhow!("invalid JaCoCo XML report: {error:#}")
                } else {
                    anyhow::anyhow!("cannot read JaCoCo report: {error:#}")
                }
            })?;
            let report: RawJacocoReport = quick_xml::de::from_str(&xml)
                .with_context(|| format!("invalid JaCoCo XML report for module {owner}"))?;
            loaded.push(LoadedReport {
                owner,
                path,
                report,
            });
        }
        let artifacts = std::iter::once((self.project.artifact_id.clone(), ".".to_owned()))
            .chain(
                self.project
                    .modules
                    .iter()
                    .map(|module| (module.artifact_id.clone(), module.selector.clone())),
            )
            .collect::<Vec<_>>();
        let mut reports = Vec::new();
        for (owner, data) in coverage_selection::select(loaded, &artifacts) {
            // A group name is report content and never becomes a path.
            let module_root = if owner.is_group {
                self.root.clone()
            } else {
                self.module_directory(&owner.name)
            };
            let mut stale = false;
            for source in &data {
                stale = stale || report_is_stale(&source.path, &module_root)?;
            }
            let (counters, classes) = coverage_selection::merge(data);
            reports.push(ParsedCoverageReport {
                owner,
                metrics: coverage_metrics(&counters),
                classes,
                stale,
            });
        }
        let missing_modules = expected
            .into_keys()
            .filter(|module| {
                !reports
                    .iter()
                    .any(|report| !report.owner.is_group && report.owner.name == *module)
            })
            .collect();
        Ok(ParsedCoverageReports {
            reports,
            missing_modules,
            skipped,
        })
    }

    fn coverage_module_roots(&self) -> BTreeMap<String, PathBuf> {
        let mut modules = BTreeMap::new();
        if self.project.packaging != "pom" {
            modules.insert(".".to_owned(), self.root.clone());
        }
        for module in &self.project.modules {
            let directory = self.module_directory(&module.selector);
            // An inactive profile module is never built, so it has no report to miss.
            let built = module.profile.is_none() || directory.join("target").is_dir();
            if module.packaging != "pom" && built {
                modules.insert(module.selector.clone(), directory);
            }
        }
        modules
    }

    async fn execute(&self, operation: MavenOperation, arguments: Vec<OsString>) -> MavenRunResult {
        self.execute_with_raw_stdout(operation, arguments)
            .await
            .result
    }

    async fn execute_with_raw_stdout(
        &self,
        operation: MavenOperation,
        arguments: Vec<OsString>,
    ) -> ExecutedMaven {
        let started = Instant::now();
        let (_permit, wait) = match self.acquire_permit(operation).await {
            Ok(acquired) => acquired,
            Err(error) => {
                return ExecutedMaven {
                    result: self.runner_error(started, error.to_string()),
                    raw_stdout: String::new(),
                };
            }
        };
        self.execute_permitted(operation, arguments, started, wait, None, &mut |_| {})
            .await
    }

    /// Waits for the global Maven permit and reports how long the wait took.
    async fn acquire_permit(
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
    async fn execute_permitted(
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
                ExecutedMaven {
                    result,
                    raw_stdout: String::new(),
                }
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

        let mut command = Command::new(&executable);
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
        let process_id = child.id();
        let mut process_group = ProcessGroupGuard::new(process_id);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let max_output = self.max_output_bytes;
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

        // The deadline is for Maven itself. The pipes are drained meanwhile, so Maven never
        // blocks on a full one.
        let mut pipe_results = None;
        let wait_result = tokio::time::timeout(self.timeout, async {
            let wait = child.wait();
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    status = &mut wait => break status,
                    results = &mut readers, if pipe_results.is_none() => {
                        pipe_results = Some(results);
                    }
                }
            }
        })
        .await
        .ok();
        let timed_out = wait_result.is_none();
        let mut output_cut_short = false;
        if !timed_out && pipe_results.is_none() {
            match tokio::time::timeout(PIPE_HOLDER_GRACE, &mut readers).await {
                Ok(results) => pipe_results = Some(results),
                Err(_) => output_cut_short = true,
            }
        }
        let _ = terminate_process_group(process_id);
        let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let wait_result = match wait_result {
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
        let (stdout_read, stderr_read) = match pipe_results {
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
        let (stdout, stderr) = (stdout_output, stderr_output);
        let failed = !matches!(&status, MavenRunStatus::Success);
        let stdout_truncated = stdout.truncated;
        let stderr_truncated = stderr.truncated;
        let raw_stdout = strip_ansi(&String::from_utf8_lossy(&stdout.bytes)).into_owned();
        let stream_tails = StreamTails {
            stdout: self.redacted_tail(&stdout, failed),
            stderr: self.redacted_tail(&stderr, failed),
        };
        let (stdout_text, stdout_redactions) = self.redact_output(stdout, failed);
        let (stderr_text, stderr_redactions) = self.redact_output(stderr, failed);
        Ok(ExecutedMaven {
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
        })
    }

    fn arguments(&self, invocation: &MavenInvocation) -> Result<Vec<OsString>> {
        let mut arguments =
            self.base_arguments(invocation.module.as_deref(), invocation.also_make)?;
        arguments.push(OsString::from(invocation.phase.argument()));
        Ok(arguments)
    }

    fn focused_test_arguments(
        &self,
        invocation: &FocusedTestInvocation,
        selector: &str,
    ) -> Result<Vec<OsString>> {
        let mut arguments =
            self.base_arguments(invocation.module.as_deref(), invocation.also_make)?;
        match invocation.kind {
            TestKind::Unit => {
                arguments.push(OsString::from("test"));
                arguments.push(OsString::from(format!("-Dtest={selector}")));
            }
            TestKind::Integration => {
                arguments.push(OsString::from("verify"));
                arguments.push(OsString::from(format!("-Dit.test={selector}")));
                // `surefire.skip` is not a Surefire user property; only a POM that maps it
                // honors it. Selecting a class that does not exist skips the unit tests of
                // every other project, without skipping Failsafe as `skipTests` would.
                // Failsafe before 3.0.0-M8 reads `it.failIfNoSpecifiedTests` instead of
                // `failsafe.failIfNoSpecifiedTests`, so both are passed.
                arguments.push(OsString::from("-Dsurefire.skip=true"));
                arguments.push(OsString::from(format!("-Dtest={NO_UNIT_TEST_SELECTOR}")));
                arguments.push(OsString::from("-Dfailsafe.failIfNoSpecifiedTests=false"));
                arguments.push(OsString::from("-Dit.failIfNoSpecifiedTests=false"));
            }
        }
        arguments.push(OsString::from("-Dsurefire.failIfNoSpecifiedTests=false"));
        Ok(arguments)
    }

    fn base_arguments(&self, module: Option<&str>, also_make: bool) -> Result<Vec<OsString>> {
        let mut arguments = vec![
            OsString::from("--batch-mode"),
            OsString::from("--no-transfer-progress"),
            // Overrides colors that `.mvn/maven.config` or `MAVEN_ARGS` force.
            OsString::from("-Dstyle.color=never"),
        ];
        arguments.extend(self.policy_arguments());
        if let Some(module) = module {
            self.require_module(module)?;
            arguments.push(OsString::from("--projects"));
            arguments.push(OsString::from(module));
            if also_make {
                arguments.push(OsString::from("--also-make"));
            }
        } else if also_make {
            bail!("also_make requires a selected module");
        }
        Ok(arguments)
    }

    /// The arguments that apply the host's network and repository settings to a Maven run.
    fn policy_arguments(&self) -> Vec<OsString> {
        let mut arguments = Vec::new();
        if !self.network_enabled {
            arguments.push(OsString::from("--offline"));
        }
        if let Some(repository) = &self.execution_repository {
            arguments.push(OsString::from(format!(
                "-Dmaven.repo.local={}",
                repository.display()
            )));
        }
        arguments
    }

    /// Fails unless `module` is the exact selector of a reactor module.
    pub fn require_module(&self, module: &str) -> Result<()> {
        let mut modules = self.project.modules.iter();
        if !modules.any(|candidate| candidate.selector == module) {
            bail!(
                "unknown reactor module: {module}; {}",
                self.available_modules()
            );
        }
        Ok(())
    }

    /// The module selectors a request may name, capped at `MAX_RESULTS`.
    fn available_modules(&self) -> String {
        let modules = &self.project.modules;
        if modules.is_empty() {
            return "the project has no reactor modules, so omit module".to_owned();
        }
        let listed = modules
            .iter()
            .take(self.max_results)
            .map(|module| module.selector.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let omitted = modules.len().saturating_sub(self.max_results);
        let more = if omitted > 0 {
            format!(" and {omitted} more (see inspect_maven_project)")
        } else {
            String::new()
        };
        format!("available module selectors: {listed}{more}")
    }

    /// Fails unless the project root is still the canonical project root that passed the
    /// trust check: a directory replaced by a symlink since then resolves elsewhere.
    fn require_unchanged_root(&self) -> Result<()> {
        match canonical_project_root(&self.root) {
            Ok(root) if root == self.root => Ok(()),
            _ => bail!(UNTRUSTED_PROJECT),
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

    fn redact(&self, bytes: &[u8]) -> (String, usize) {
        self.redact_text(&String::from_utf8_lossy(bytes))
    }

    /// Removes credentials first, so a secret value is replaced whole even when it contains
    /// a path, then replaces the repository, project and home paths with placeholders.
    fn redact_text(&self, text: &str) -> (String, usize) {
        let (mut output, mut count) = redact_sensitive_values(text);
        if let Some(repository) = &self.execution_repository {
            count += replace_path(
                &mut output,
                &repository.to_string_lossy(),
                "<MAVEN_REPOSITORY>",
            );
        }
        count += replace_path(&mut output, &self.root.to_string_lossy(), "<PROJECT_ROOT>");
        for (directory, relative) in &self.outside_directories {
            count += replace_path(
                &mut output,
                &directory.to_string_lossy(),
                &format!("<PROJECT_ROOT>/{relative}"),
            );
        }
        if let Some(home) = std::env::var_os("HOME") {
            count += replace_home_path(&mut output, &home.to_string_lossy());
        }
        (output, count)
    }

    fn redacted(&self, text: &str) -> String {
        self.redact_text(text).0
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
    /// capture limit, else the captured prefix.
    fn redact_output(&self, output: BoundedOutput, failed: bool) -> (String, usize) {
        if failed && output.truncated {
            self.redact_tail(&output.whole_lines_tail())
        } else {
            self.redact(&output.bytes)
        }
    }

    /// Like [`Self::redact`], for output whose start was cut off.
    fn redact_tail(&self, bytes: &[u8]) -> (String, usize) {
        let (text, cut) = redact_cut_start(&String::from_utf8_lossy(bytes));
        let (text, count) = self.redact_text(&text);
        (text, cut + count)
    }

    fn runner_error(&self, started: Instant, message: String) -> MavenRunResult {
        let (stderr, redaction_count) = self.redact(message.as_bytes());
        MavenRunResult {
            status: MavenRunStatus::RunnerError,
            exit_code: None,
            duration_ms: elapsed_ms(started),
            timed_out: false,
            output_cut_short: false,
            stdout: String::new(),
            stderr,
            stdout_truncated: false,
            stderr_truncated: false,
            redaction_count,
            stream_tails: StreamTails::default(),
        }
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

/// Runs blocking report work outside the async runtime while the caller holds the Maven permit.
/// The job owns the permit until it returns, also after its request was cancelled, so at most
/// one such job runs and no Maven run changes the reports under it.
async fn report_job<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<(OwnedSemaphorePermit, T)> {
    let token = CancellationToken::new();
    let cancel_on_drop = token.clone().drop_guard();
    let span = tracing::Span::current();
    let outcome = tokio::task::spawn_blocking(move || {
        let _entered = span.entered();
        let value = crate::blocking::scope(&token, work);
        (permit, value)
    })
    .await;
    cancel_on_drop.disarm();
    outcome.context("cannot read test reports: the report work failed unexpectedly")
}

struct ExecutedMaven {
    result: MavenRunResult,
    raw_stdout: String,
}

fn focused_test_result(
    build: MavenBuildResult,
    reports: TestReportOutcome,
    tests_executed: Option<usize>,
) -> FocusedTestResult {
    FocusedTestResult {
        report_status: reports.status,
        report_sources: reports.sources,
        tests_executed,
        summary: reports.summary,
        failures: reports.failures,
        report_error: reports.error,
        report_errors: reports.file_errors,
        incomplete: reports.skipped > 0,
        skipped_reports: reports.skipped,
        build,
    }
}

/// What the output of a focused run says about the goal that runs the selected tests:
/// `surefire:test` for unit tests, `failsafe:integration-test` for integration tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TestGoalOutput {
    /// The goal started.
    ran: bool,
    /// The plugin logged that a skip property is active.
    skipped: bool,
    /// The plugin counted at least one test, even without writing an XML report.
    counted_tests: bool,
}

/// Bytes of an output line that the scanner looks at; the lines it reads are shorter.
const MAX_SCANNED_LINE_BYTES: usize = 1024;

/// Reads `TestGoalOutput` from a stream as it arrives, holding at most one line.
struct TestGoalScanner {
    kind: TestKind,
    output: TestGoalOutput,
    inside_plugin: bool,
    line: Vec<u8>,
}

impl TestGoalScanner {
    fn new(kind: TestKind) -> Self {
        Self {
            kind,
            output: TestGoalOutput::default(),
            inside_plugin: false,
            line: Vec::new(),
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            let room = MAX_SCANNED_LINE_BYTES - self.line.len();
            self.line.extend_from_slice(&part[..part.len().min(room)]);
            if part.ends_with(b"\n") {
                self.read_line();
            }
        }
    }

    fn finish(mut self) -> TestGoalOutput {
        self.read_line();
        self.output
    }

    fn read_line(&mut self) {
        let (plugin, long_name, goal) = match self.kind {
            TestKind::Unit => ("surefire", "maven-surefire-plugin", "test"),
            TestKind::Integration => ("failsafe", "maven-failsafe-plugin", "integration-test"),
        };
        let line = strip_ansi(&String::from_utf8_lossy(&self.line)).into_owned();
        let line = line.trim_end();
        if let Some(header) = line.strip_prefix("[INFO] --- ") {
            let mut mojo = header.split_whitespace().next().unwrap_or("").split(':');
            let name = mojo.next().unwrap_or("");
            self.inside_plugin = name == plugin || name == long_name;
            self.output.ran |= self.inside_plugin && mojo.next_back() == Some(goal);
        } else if self.inside_plugin {
            self.output.skipped |= line == "[INFO] Tests are skipped.";
            self.output.counted_tests |= line
                .split_once("Tests run: ")
                .and_then(|(_, counts)| counts.split(',').next())
                .and_then(|count| count.trim().parse::<usize>().ok())
                .is_some_and(|count| count > 0);
        }
        self.line.clear();
    }
}

impl TestReportOutcome {
    /// Returns the number of tests that the run executed, or `None` when neither the reports
    /// nor the output tell. A run that executed no test gets the reason as its report error,
    /// and so does a successful run that nothing confirms, so that a successful build is not
    /// read as passed tests.
    fn account_for_executed_tests(
        &mut self,
        selector: &str,
        output: TestGoalOutput,
        succeeded: bool,
    ) -> Option<usize> {
        let counted = self.summary.as_ref().map_or(0, |summary| {
            [summary.failed, summary.errors, summary.skipped]
                .iter()
                .fold(summary.passed, |total, count| total.saturating_add(*count))
        });
        if counted > 0 {
            return Some(counted);
        }
        // An unreadable or skipped file, a crashed test JVM, or tests that only the output
        // counts leave open how many tests ran.
        if self.error.is_some()
            || !self.file_errors.is_empty()
            || self.skipped > 0
            || output.counted_tests
        {
            return None;
        }
        if output.skipped {
            self.error = Some(format!(
                "tests are skipped (-DskipTests, maven.test.skip or another skip setting is active), so the selector `{selector}` ran no test"
            ));
            return Some(0);
        }
        let reported = self.status == TestReportStatus::Available;
        if succeeded && (reported || output.ran) {
            self.status = TestReportStatus::NoTestsMatched;
            self.error = Some(format!(
                "no test matched the selector `{selector}`; check the class and method names, the module and the test kind"
            ));
            return Some(0);
        }
        if succeeded {
            self.error = Some(format!(
                "test execution could not be confirmed for the selector `{selector}`: the run wrote no report and the Maven output shows no started test goal; likely causes are quiet output (-q), an active skip setting such as -DskipTests or maven.test.skip, an unbound test goal or disabled XML reports"
            ));
        }
        reported.then_some(0)
    }
}

/// Payload bytes of a retained focused-test result plus a fixed share per heap string.
fn focused_test_result_bytes(result: &FocusedTestResult) -> u64 {
    const STRING_OVERHEAD: usize = std::mem::size_of::<String>() + 16;
    let build = &result.build;
    let total = std::mem::size_of::<FocusedTestResult>()
        + result.report_error.as_deref().map_or(0, str::len)
        + result
            .report_errors
            .iter()
            .map(|error| error.len() + STRING_OVERHEAD)
            .sum::<usize>()
        + result
            .failures
            .iter()
            .map(|failure| {
                std::mem::size_of::<TestFailureDetail>()
                    + failure.class_name.len()
                    + failure.test_name.len()
                    + failure.message.len()
                    + failure.exception_type.as_deref().map_or(0, str::len)
                    + failure.module.as_deref().map_or(0, str::len)
                    + failure
                        .location
                        .as_ref()
                        .map_or(0, |location| location.file.len())
                    + failure.stack_trace.as_deref().map_or(0, str::len)
                    + 7 * STRING_OVERHEAD
            })
            .sum::<usize>()
        + build.policy_notice.as_deref().map_or(0, str::len)
        + build
            .compiler_diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.len() + STRING_OVERHEAD)
            .sum::<usize>()
        + build
            .reactor_summary
            .iter()
            .map(|module| {
                module.module.len()
                    + std::mem::size_of::<ReactorModuleStatus>()
                    + 2 * STRING_OVERHEAD
            })
            .sum::<usize>()
        + build.run.stdout.len()
        + build.run.stderr.len()
        + 2 * STRING_OVERHEAD;
    total as u64
}

/// The one error of every `project_path` that does not resolve inside a trusted directory
/// tree. It is the same whether the path exists or not, so it reveals nothing about the host.
pub const UNTRUSTED_PROJECT: &str = "project_path is not a trusted project: it must be an existing directory inside a directory configured by MAVEN_TRUSTED_PROJECT_DIRECTORIES";

/// Resolves the absolute `path` like `canonicalize`, but returns `None` unless the result is
/// inside a `trusted` directory, and never looks up an entry that is neither inside one nor on
/// the way to one. Otherwise `<outside>/name/../..` would tell whether `name` exists.
pub fn resolve_trusted_path(path: &Path, trusted: &[PathBuf]) -> Option<PathBuf> {
    resolve_within(path, trusted).ok()
}

/// Why [`resolve_within`] cannot resolve a path.
#[derive(Debug)]
enum Unresolved {
    /// The path leaves the trusted directories, or a symbolic link in it leads nowhere, so
    /// that where it points stays unknown.
    Outside,
    Missing,
    Unreadable(std::io::Error),
}

/// Like [`resolve_trusted_path`], and tells why a path does not resolve.
fn resolve_within(path: &Path, trusted: &[PathBuf]) -> Result<PathBuf, Unresolved> {
    let reachable = |candidate: &Path| {
        trusted
            .iter()
            .any(|directory| candidate.starts_with(directory) || directory.starts_with(candidate))
    };
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            if !resolved.is_dir() {
                return Err(Unresolved::Missing);
            }
            resolved.pop();
            continue;
        }
        resolved.push(component);
        if !reachable(&resolved) {
            return Err(Unresolved::Outside);
        }
        resolved = match resolved.canonicalize() {
            Ok(canonical) => canonical,
            Err(_) if resolved.is_symlink() => return Err(Unresolved::Outside),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(Unresolved::Missing);
            }
            Err(error) => return Err(Unresolved::Unreadable(error)),
        };
        if !reachable(&resolved) {
            return Err(Unresolved::Outside);
        }
    }
    if trusted
        .iter()
        .any(|directory| resolved.starts_with(directory))
    {
        Ok(resolved)
    } else {
        Err(Unresolved::Outside)
    }
}

/// Whether the canonical `directory` still resolves to itself.
fn is_in_place(directory: &Path) -> bool {
    directory
        .canonicalize()
        .is_ok_and(|current| current == directory)
}

/// The directories of `locations` outside `root`, each with its spelling from `root`,
/// innermost first.
fn outside_directories(
    root: &Path,
    locations: &BTreeMap<String, ModuleLocation>,
) -> Vec<(PathBuf, String)> {
    let mut directories = locations
        .values()
        .map(|location| &location.directory)
        // A filesystem root or a top-level directory would match unrelated paths.
        .filter(|directory| !directory.starts_with(root) && directory.components().count() > 2)
        .map(|directory| {
            let relative = crate::index::relative_slash_path(root, directory);
            (directory.clone(), relative)
        })
        .collect::<Vec<_>>();
    directories.sort_by_key(|(directory, _)| std::cmp::Reverse(directory.components().count()));
    directories.dedup();
    directories
}

/// The project checks of `canonical_project_root` for a `root` that passed the trust check.
/// The root is never replaced by what it resolves to now: unless it still resolves to itself,
/// it is refused with `UNTRUSTED_PROJECT` and nothing is reported about where it leads.
pub fn recheck_project_root(root: PathBuf) -> Result<PathBuf> {
    let is_directory = root.is_dir();
    let has_pom = root.join("pom.xml").is_file();
    // Resolved after the probes, so their answers are only reported for a root still in place.
    if !root.canonicalize().is_ok_and(|current| current == root) {
        bail!(UNTRUSTED_PROJECT);
    }
    if !is_directory {
        bail!("project_path must be a directory");
    }
    if !has_pom {
        bail!("project_path must contain a pom.xml");
    }
    Ok(root)
}

pub fn canonical_project_root(project_path: &Path) -> Result<PathBuf> {
    if !project_path.is_absolute() {
        bail!("project_path must be an absolute path");
    }
    let root = project_path
        .canonicalize()
        .context("project_path must be a readable directory")?;
    if !root.is_dir() {
        bail!("project_path must be a directory");
    }
    if !root.join("pom.xml").is_file() {
        bail!("project_path must contain a pom.xml");
    }
    Ok(root)
}

/// `groupId:artifactId` of the root and every reactor module that declares or inherits a
/// `groupId`, with the version it declares or inherits, or `None` when that is not a literal.
pub type ReactorCoordinates = BTreeMap<String, Option<String>>;

const WRAPPER_NOT_EXECUTABLE: &str = "the Maven Wrapper `mvnw` in the project root is not executable; run `chmod +x mvnw` in that directory";

/// Neither the project's Maven Wrapper nor `MAVEN_EXECUTABLE` yields a Maven to run. Unlike
/// a rejected project path or POM, the request did not cause this.
#[derive(Debug)]
pub struct UnusableExecutable(anyhow::Error);

impl std::fmt::Display for UnusableExecutable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for UnusableExecutable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

fn select_executable(
    root: &Path,
    configured: Option<&Path>,
    network_enabled: bool,
    environment: &ChildEnvironment,
) -> Result<MavenExecutable> {
    let wrapper = root.join("mvnw");
    if wrapper.is_file() && root.join(".mvn/wrapper/maven-wrapper.properties").is_file() {
        // Never fall back to `MAVEN_EXECUTABLE`, which may be another Maven version.
        if !is_executable(&wrapper)? {
            bail!(WRAPPER_NOT_EXECUTABLE);
        }
        if !network_enabled {
            wrapper_distribution::require_cached(root, &WrapperEnvironment::of_child(environment))?;
        }
        return Ok(MavenExecutable::Wrapper(wrapper));
    }
    let configured = configured.context(
        "MAVEN_EXECUTABLE must be an absolute executable path when no Maven Wrapper is available",
    )?;
    if !configured.is_absolute() {
        bail!("MAVEN_EXECUTABLE must be absolute");
    }
    let configured = configured
        .canonicalize()
        .context("MAVEN_EXECUTABLE must exist")?;
    if !is_executable(&configured)? {
        bail!("MAVEN_EXECUTABLE is not executable");
    }
    Ok(MavenExecutable::System(configured))
}

/// Deepest installation below `wrapper/dists`: `<distribution>/<hash>/<home>` (newer
/// wrappers unpack one level higher).
const WRAPPER_DISTRIBUTION_DEPTH: usize = 3;
/// Upper bound of directories visited while looking for Maven Wrapper installations.
const MAX_WRAPPER_DISTRIBUTION_ENTRIES: usize = 4096;

/// Every Maven installation the Maven Wrapper has unpacked: a directory with `bin/mvn`.
fn wrapper_distribution_homes() -> Vec<PathBuf> {
    let user_home = std::env::var_os("MAVEN_USER_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".m2")));
    let Some(user_home) = user_home else {
        return Vec::new();
    };
    WalkDir::new(user_home.join("wrapper/dists"))
        .follow_links(false)
        .max_depth(WRAPPER_DISTRIBUTION_DEPTH)
        .into_iter()
        .filter_map(Result::ok)
        .take(MAX_WRAPPER_DISTRIBUTION_ENTRIES)
        .filter(|entry| entry.file_type().is_dir() && entry.path().join("bin/mvn").is_file())
        .map(walkdir::DirEntry::into_path)
        .collect()
}

fn is_executable(path: &Path) -> Result<bool> {
    let metadata = path.metadata()?;
    Ok(metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn canonicalize_directory(path: &Path, name: &str) -> Result<PathBuf> {
    // Checked at startup too, but the directory can disappear while the server runs.
    let path = path
        .canonicalize()
        .with_context(|| format!("{name} must name an existing directory; create it again"))?;
    if !path.is_dir() {
        bail!("{name} must be a directory");
    }
    Ok(path)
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

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn parse_reactor_summary(output: &str) -> Vec<ReactorModuleResult> {
    let mut in_summary = false;
    let mut results = Vec::new();
    for line in output.lines() {
        if line.contains("Reactor Summary") {
            in_summary = true;
            continue;
        }
        if !in_summary {
            continue;
        }
        let line = line.trim().trim_start_matches("[INFO]").trim();
        if line.starts_with("BUILD ") {
            break;
        }
        let Some((status_index, status)) = [
            ("SUCCESS", ReactorModuleStatus::Success),
            ("FAILURE", ReactorModuleStatus::Failure),
            ("SKIPPED", ReactorModuleStatus::Skipped),
        ]
        .iter()
        .find_map(|(label, status)| line.find(label).map(|index| (index, *status))) else {
            continue;
        };
        let module = line[..status_index].trim().trim_end_matches('.').trim();
        if !module.is_empty() {
            results.push(ReactorModuleResult {
                module: module.to_owned(),
                status,
            });
        }
    }
    results
}

const MAX_TEST_SELECTOR_BYTES: usize = 512;

/// One class or method name of a test selector, or a Surefire pattern of it.
fn is_selector_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '_' | '$' | '.' | '*' | '?' | '[' | ']')
        })
}

/// The value of `-Dtest` or `-Dit.test`. It is passed to Maven without a shell, and the
/// grammar is the subset of the Surefire filter syntax that selects tests:
///
/// ```text
/// selector = item *("," item)      only without test_method
/// item     = name ["#" name]
/// name     = 1*(ASCII letter / digit / "_" / "$" / "." / "*" / "?" / "[" / "]")
/// ```
///
/// With `test_method`, `test_class` and `test_method` are one `name` each. Whitespace, path
/// separators, NUL, `-`, exclusions (`!`) and `%regex[...]` are rejected.
fn focused_test_selector(invocation: &FocusedTestInvocation) -> Result<String> {
    let test_class = invocation.test_class.as_str();
    let method = invocation.test_method.as_deref();
    for (value, field) in [(Some(test_class), "test_class"), (method, "test_method")] {
        if value.is_some_and(|value| value.len() > MAX_TEST_SELECTOR_BYTES) {
            bail!("{field} must be at most {MAX_TEST_SELECTOR_BYTES} bytes");
        }
    }
    if let Some(method) = method {
        if !is_selector_name(test_class) {
            bail!(
                "test_class must be one class name or pattern without '#' or ',' when test_method is set"
            );
        }
        if !is_selector_name(method) {
            bail!("test_method must be one method name or pattern without shell syntax");
        }
        return Ok(format!("{test_class}#{method}"));
    }
    let valid = test_class
        .split(',')
        .all(|item| match item.split_once('#') {
            Some((class, method)) => is_selector_name(class) && is_selector_name(method),
            None => is_selector_name(item),
        });
    if !valid {
        bail!(
            "test_class must be a test selector (class, pattern, Class#method or a comma-separated list) without shell syntax"
        );
    }
    Ok(test_class.to_owned())
}

#[derive(Debug, Deserialize, Default)]
struct RawTestSuite {
    #[serde(rename = "@tests", default)]
    tests: usize,
    #[serde(rename = "@failures", default)]
    failures: usize,
    #[serde(rename = "@errors", default)]
    errors: usize,
    #[serde(rename = "@skipped", default)]
    skipped: usize,
    #[serde(rename = "testcase", default)]
    test_cases: Vec<RawTestCase>,
}

#[derive(Debug, Deserialize)]
struct RawTestCase {
    #[serde(rename = "@classname", default)]
    class_name: String,
    #[serde(rename = "@name", default)]
    name: String,
    /// Seconds, which old Surefire versions group as in `1,234.5`.
    #[serde(rename = "@time")]
    time: Option<String>,
    failure: Option<RawTestProblem>,
    error: Option<RawTestProblem>,
}

#[derive(Debug, Deserialize, Default)]
struct RawTestProblem {
    #[serde(rename = "@message")]
    message: Option<String>,
    #[serde(rename = "@type")]
    exception_type: Option<String>,
    #[serde(rename = "$text")]
    text: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RawFailsafeSummary {
    #[serde(default)]
    completed: usize,
    #[serde(default)]
    errors: usize,
    #[serde(default)]
    failures: usize,
    #[serde(default)]
    skipped: usize,
    #[serde(rename = "failureMessage")]
    failure_message: Option<String>,
}

#[derive(Debug, Default)]
struct ParsedTestReports {
    /// The report sets that contributed counts or a failure message.
    sources: BTreeSet<ReportSource>,
    summary: TestSummary,
    failures: Vec<TestFailureDetail>,
    failure_messages: Vec<String>,
    file_errors: Vec<String>,
}

impl ParsedTestReports {
    fn add_counts(
        &mut self,
        tests: usize,
        failed: usize,
        errors: usize,
        skipped: usize,
    ) -> Result<()> {
        let passed = tests.saturating_sub(checked_test_count(&[failed, errors, skipped])?);
        // The totals change only when every sum fits, so a rejected file leaves no trace.
        let summary = &self.summary;
        self.summary = TestSummary {
            passed: checked_test_count(&[summary.passed, passed])?,
            failed: checked_test_count(&[summary.failed, failed])?,
            errors: checked_test_count(&[summary.errors, errors])?,
            skipped: checked_test_count(&[summary.skipped, skipped])?,
        };
        Ok(())
    }

    fn into_outcome(self) -> TestReportOutcome {
        if self.sources.is_empty() {
            return match self.file_errors.first().cloned() {
                None => TestReportOutcome::missing(),
                Some(first) => TestReportOutcome {
                    file_errors: self.file_errors,
                    ..TestReportOutcome::invalid(first)
                },
            };
        }
        let error = (!self.failure_messages.is_empty()).then(|| {
            self.failure_messages
                .join("\n")
                .chars()
                .take(MAX_TEST_MESSAGE_CHARS)
                .collect()
        });
        TestReportOutcome {
            status: TestReportStatus::Available,
            sources: self.sources.into_iter().collect(),
            summary: Some(self.summary),
            failures: self.failures,
            error,
            file_errors: self.file_errors,
            skipped: 0,
        }
    }
}

fn out_of_range_report(path: &Path, source: ReportSource) -> String {
    format!(
        "test report counts are out of range in {}",
        report_label(path, source)
    )
}

fn checked_test_count(counts: &[usize]) -> Result<usize> {
    counts
        .iter()
        .try_fold(0_usize, |total, count| total.checked_add(*count))
        .context("test report counts are out of range")
}

/// The deserializer ignores the name of the root element, and every field of the reports is
/// optional, so any other document would otherwise read as an empty report.
fn require_report_root(xml: &str, expected: &str) -> Result<()> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    loop {
        match reader.read_event()? {
            Event::Start(root) | Event::Empty(root) => {
                if root.local_name().into_inner() != expected {
                    bail!("the root element is not {expected}");
                }
                return Ok(());
            }
            Event::Eof => bail!("the root element is missing"),
            _ => {}
        }
    }
}

fn parse_report_xml<T: serde::de::DeserializeOwned>(
    budget: &mut crate::config::XmlBudget,
    path: &Path,
    source: ReportSource,
) -> Result<T> {
    let xml = budget.read_report(path).map_err(|error| {
        let message = format!("cannot read {}: {error}", report_label(path, source));
        error.context(message)
    })?;
    let parse = || -> Result<T> {
        let root = if path
            .file_name()
            .is_some_and(|name| name == FAILSAFE_SUMMARY_FILE)
        {
            "failsafe-summary"
        } else {
            "testsuite"
        };
        require_report_root(&xml, root)?;
        Ok(quick_xml::de::from_str(&xml)?)
    };
    parse().with_context(|| format!("invalid {}", report_label(path, source)))
}

/// Names a report file without its directory, which would be a host path.
fn report_label(path: &Path, source: ReportSource) -> String {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("<unknown>");
    format!("{} XML report {file_name}", source.plugin_name())
}

/// `redact` applies to every reported failure string before it is truncated, so a truncated
/// message never ends in a partial secret or host path.
///
/// The counts come from the `TEST-*.xml` files. A `failsafe-summary.xml` adds its failure
/// message, and its counts only when its directory has no readable `TEST-*.xml` among
/// `paths`, as after a test JVM that crashed before it wrote one.
///
/// A file that cannot be read is listed in the file errors; the other files still count.
fn parse_test_reports(
    paths: &[PathBuf],
    sources: &mut ReactorSources<'_>,
    redact: impl Fn(&str) -> String,
) -> ParsedTestReports {
    let mut reports = ParsedTestReports::default();
    let mut detailed_directories = BTreeSet::new();
    // One budget per report set, so one set cannot use up the files of the other.
    let mut xml_budgets = [
        crate::config::XmlBudget::default(),
        crate::config::XmlBudget::default(),
    ];
    let (summaries, suites): (Vec<&PathBuf>, Vec<&PathBuf>) = paths.iter().partition(|path| {
        path.file_name()
            .is_some_and(|name| name == FAILSAFE_SUMMARY_FILE)
    });
    for path in suites {
        // The result of a cancelled request is discarded.
        if crate::blocking::is_cancelled() {
            break;
        }
        let failsafe = ReportSource::of_report(path) == Some(ReportSource::Failsafe);
        let budget = &mut xml_budgets[usize::from(failsafe)];
        match reports.add_suite(budget, path, sources, &redact) {
            Ok(()) => {
                detailed_directories.insert(path.parent());
            }
            Err(error) => reports.file_errors.push(redact(&error.to_string())),
        }
    }
    for path in summaries {
        let detailed = detailed_directories.contains(&path.parent());
        let budget = &mut xml_budgets[1];
        if let Err(error) = reports.add_failsafe_summary(budget, path, detailed, &redact) {
            reports.file_errors.push(redact(&error.to_string()));
        }
    }
    reports.failures.sort_by(|left, right| {
        (&left.class_name, &left.test_name, left.source).cmp(&(
            &right.class_name,
            &right.test_name,
            right.source,
        ))
    });
    reports
}

impl ParsedTestReports {
    fn add_suite(
        &mut self,
        budget: &mut crate::config::XmlBudget,
        path: &Path,
        sources: &mut ReactorSources<'_>,
        redact: impl Fn(&str) -> String,
    ) -> Result<()> {
        let source = ReportSource::of_report(path).unwrap_or(ReportSource::Surefire);
        let suite: RawTestSuite = parse_report_xml(budget, path, source)?;
        self.add_counts(suite.tests, suite.failures, suite.errors, suite.skipped)
            .with_context(|| out_of_range_report(path, source))?;
        self.sources.insert(source);
        for mut test_case in suite.test_cases {
            let problem = test_case
                .failure
                .take()
                .map(|problem| (TestFailureKind::Failure, problem))
                .or_else(|| {
                    test_case
                        .error
                        .take()
                        .map(|problem| (TestFailureKind::Error, problem))
                });
            if let Some((kind, problem)) = problem {
                // The frames are matched in the whole trace, before it is redacted and cut.
                let frame = problem
                    .text
                    .as_deref()
                    .and_then(|trace| sources.first_project_frame(trace, path));
                self.failures.push(test_failure_detail(
                    &test_case, kind, source, problem, frame, &redact,
                ));
            }
        }
        Ok(())
    }

    /// `detailed` says that `TEST-*.xml` files of the same directory already counted.
    fn add_failsafe_summary(
        &mut self,
        budget: &mut crate::config::XmlBudget,
        path: &Path,
        detailed: bool,
        redact: impl Fn(&str) -> String,
    ) -> Result<()> {
        let summary: RawFailsafeSummary = parse_report_xml(budget, path, ReportSource::Failsafe)?;
        let counted = checked_test_count(&[
            summary.completed,
            summary.failures,
            summary.errors,
            summary.skipped,
        ])
        .with_context(|| out_of_range_report(path, ReportSource::Failsafe))?;
        if let Some(message) = summary
            .failure_message
            .as_deref()
            .map(str::trim)
            .filter(|message| !message.is_empty())
        {
            self.sources.insert(ReportSource::Failsafe);
            self.failure_messages.push(redact(message));
        }
        if counted > 0 && !detailed {
            self.add_counts(
                summary.completed,
                summary.failures,
                summary.errors,
                summary.skipped,
            )
            .with_context(|| out_of_range_report(path, ReportSource::Failsafe))?;
            self.sources.insert(ReportSource::Failsafe);
        }
        Ok(())
    }
}

fn test_failure_detail(
    test_case: &RawTestCase,
    kind: TestFailureKind,
    source: ReportSource,
    problem: RawTestProblem,
    frame: Option<ProjectFrame>,
    redact: impl Fn(&str) -> String,
) -> TestFailureDetail {
    // Redacting before cutting never leaves a partial secret or host path at the end.
    let exception_type = problem
        .exception_type
        .filter(|exception_type| !exception_type.is_empty())
        .map(|exception_type| truncated_chars(&redact(&exception_type), MAX_TEST_MESSAGE_CHARS));
    let stack_trace = problem
        .text
        .as_deref()
        .filter(|trace| !trace.trim().is_empty())
        .map(|trace| bounded_stack_trace(&redact(trace)));
    let message = problem
        .message
        .or(problem.text)
        .unwrap_or_else(|| "test failed without a message".to_owned());
    let (module, location) = frame
        .map(|frame| {
            let location = TestFailureLocation {
                file: redact(&frame.file),
                line: frame.line,
            };
            (redact(&frame.module), location)
        })
        .unzip();
    TestFailureDetail {
        class_name: redact(&test_case.class_name),
        test_name: redact(&test_case.name),
        kind,
        source,
        exception_type,
        duration_ms: test_case.time.as_deref().and_then(seconds_to_ms),
        module,
        location,
        message: truncated_chars(&redact(&message), MAX_TEST_MESSAGE_CHARS),
        stack_trace,
    }
}

fn truncated_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn bounded_stack_trace(trace: &str) -> String {
    let lines = trace
        .lines()
        .take(MAX_STACK_TRACE_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    truncated_chars(&lines, MAX_STACK_TRACE_CHARS)
}

fn seconds_to_ms(seconds: &str) -> Option<u64> {
    let seconds = seconds.replace(',', "").parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1_000.0).round() as u64)
}

fn validate_coordinate_filter(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 512
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-' | ':' | '*')
        })
    {
        bail!("coordinate_filter contains unsupported characters");
    }
    Ok(())
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveProjects {
    #[serde(rename = "project", default)]
    projects: Vec<RawEffectiveProject>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveProject {
    group_id: Option<String>,
    #[serde(default)]
    artifact_id: String,
    version: Option<String>,
    packaging: Option<String>,
    parent: Option<RawEffectiveParent>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
    #[serde(default)]
    dependencies: RawEffectiveDependencies,
    #[serde(default)]
    dependency_management: RawEffectiveDependencyManagement,
    #[serde(default)]
    build: RawEffectiveBuild,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveParent {
    group_id: Option<String>,
    artifact_id: String,
    version: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveDependencies {
    #[serde(rename = "dependency", default)]
    dependencies: Vec<RawEffectiveDependency>,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveDependencyManagement {
    #[serde(default)]
    dependencies: RawEffectiveDependencies,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveDependency {
    group_id: String,
    artifact_id: String,
    version: Option<String>,
    scope: Option<String>,
    #[serde(rename = "type")]
    dependency_type: Option<String>,
    classifier: Option<String>,
    #[serde(default)]
    exclusions: RawEffectiveExclusions,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveExclusions {
    #[serde(rename = "exclusion", default)]
    exclusions: Vec<RawEffectiveExclusion>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveExclusion {
    group_id: String,
    artifact_id: String,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveBuild {
    #[serde(default)]
    plugins: RawEffectivePlugins,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectivePlugins {
    #[serde(rename = "plugin", default)]
    plugins: Vec<RawEffectivePlugin>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectivePlugin {
    group_id: Option<String>,
    artifact_id: String,
    version: Option<String>,
}

fn effective_pom_root(xml: &str) -> Result<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut root = None;
    let mut depth = 0usize;
    loop {
        let event = reader.read_event()?;
        let empty = matches!(&event, Event::Empty(_));
        match event {
            Event::Start(element) | Event::Empty(element) => {
                if depth == 0 {
                    if root.is_some() {
                        bail!("effective POM contains multiple root elements");
                    }
                    root = Some(element.local_name().into_inner().to_owned());
                }
                if !empty {
                    depth += 1;
                }
            }
            Event::End(_) => {
                depth = depth
                    .checked_sub(1)
                    .context("unexpected effective POM end tag")?;
            }
            Event::Text(text) if depth == 0 => {
                if !text
                    .as_ref()
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
                {
                    bail!("effective POM contains text outside the root element");
                }
            }
            Event::CData(_) | Event::GeneralRef(_) if depth == 0 => {
                bail!("effective POM contains content outside the root element");
            }
            Event::Eof => {
                if depth != 0 {
                    bail!("effective POM contains unclosed elements");
                }
                return root.context("effective POM contains no root element");
            }
            _ => {}
        }
    }
}

fn parse_effective_pom(path: &Path) -> Result<Vec<EffectiveProject>> {
    let xml = crate::config::read_bounded_xml(path)?;
    let mut raw_projects = match effective_pom_root(&xml)?.as_str() {
        "projects" => quick_xml::de::from_str::<RawEffectiveProjects>(&xml)?.projects,
        "project" => vec![quick_xml::de::from_str::<RawEffectiveProject>(&xml)?],
        other => bail!(
            "unexpected effective POM root element `{}`; expected `project` or `projects`",
            other
        ),
    };
    if raw_projects
        .iter()
        .any(|project| project.artifact_id.trim().is_empty())
    {
        bail!("effective POM project has an empty artifactId");
    }
    let mut projects = raw_projects
        .drain(..)
        .map(|raw| {
            let map_dependency = |dependency: RawEffectiveDependency| {
                let mut exclusions = dependency
                    .exclusions
                    .exclusions
                    .into_iter()
                    .map(|exclusion| EffectiveExclusion {
                        group_id: exclusion.group_id,
                        artifact_id: exclusion.artifact_id,
                    })
                    .collect::<Vec<_>>();
                exclusions.sort();
                EffectiveDependency {
                    group_id: dependency.group_id,
                    artifact_id: dependency.artifact_id,
                    version: dependency.version,
                    scope: dependency.scope,
                    r#type: dependency.dependency_type,
                    classifier: dependency.classifier,
                    exclusions,
                }
            };
            let mut dependencies = raw
                .dependencies
                .dependencies
                .into_iter()
                .map(&map_dependency)
                .collect::<Vec<_>>();
            dependencies.sort();
            let mut dependency_management = raw
                .dependency_management
                .dependencies
                .dependencies
                .into_iter()
                .map(map_dependency)
                .collect::<Vec<_>>();
            dependency_management.sort();
            let mut plugins = raw
                .build
                .plugins
                .plugins
                .into_iter()
                .map(|plugin| EffectivePlugin {
                    group_id: plugin.group_id,
                    artifact_id: plugin.artifact_id,
                    version: plugin.version,
                })
                .collect::<Vec<_>>();
            plugins.sort();
            EffectiveProject {
                coordinate: EffectiveCoordinate {
                    group_id: raw.group_id,
                    artifact_id: raw.artifact_id,
                    version: raw.version,
                },
                packaging: raw.packaging.unwrap_or_else(|| "jar".to_owned()),
                parent: raw.parent.map(|parent| EffectiveCoordinate {
                    group_id: parent.group_id,
                    artifact_id: parent.artifact_id,
                    version: parent.version,
                }),
                properties: redact_properties(raw.properties),
                dependencies,
                dependency_management,
                plugins,
            }
        })
        .collect::<Vec<_>>();
    projects.sort_by(|left, right| {
        (
            &left.coordinate.group_id,
            &left.coordinate.artifact_id,
            &left.coordinate.version,
        )
            .cmp(&(
                &right.coordinate.group_id,
                &right.coordinate.artifact_id,
                &right.coordinate.version,
            ))
    });
    Ok(projects)
}

#[derive(Debug)]
struct ParsedDependencyResolution {
    explanations: Vec<DependencyResolutionExplanation>,
    malformed: bool,
}

#[derive(Debug)]
struct ParsedDependencyCoordinate {
    identity: String,
    coordinate: String,
    version: String,
}

#[derive(Debug)]
struct ParsedDependencyLine {
    depth: usize,
    coordinate: ParsedDependencyCoordinate,
    status: DependencyPathStatus,
    annotations: Vec<String>,
    requested_version: String,
}

#[derive(Default)]
struct DependencyExplanationBuilder {
    selected_version: Option<String>,
    requested_versions: BTreeSet<String>,
    selection_reasons: BTreeSet<DependencySelectionReason>,
    paths: Vec<DependencyResolutionPath>,
}

fn invalid_dependency_resolution(
    build: MavenBuildResult,
    error: String,
) -> DependencyResolutionResult {
    DependencyResolutionResult {
        status: DependencyResolutionStatus::Invalid,
        explanations: Vec::new(),
        incomplete: false,
        error: Some(error),
        build,
    }
}

fn parse_dependency_resolution(output: &str, project: &MavenProject) -> ParsedDependencyResolution {
    let mut builders = BTreeMap::<String, DependencyExplanationBuilder>::new();
    let mut path_stack = Vec::<String>::new();
    let mut module = ".".to_owned();
    let mut malformed = false;

    for raw_line in output.lines() {
        let line = maven_log_message(raw_line);
        if let Some(artifact_id) = plugin_module_artifact(line) {
            module = module_selector(project, artifact_id);
            path_stack.clear();
            continue;
        }
        let marker = line.find("+- ").or_else(|| line.find("\\- "));
        let Some(marker_index) = marker else {
            if let Some(root) = parse_root_coordinate(line) {
                module = module_selector(project, root.0);
                path_stack.clear();
                path_stack.push(root.1);
            }
            continue;
        };
        let Some(parsed) = parse_dependency_line(line, marker_index) else {
            malformed = true;
            continue;
        };
        let parent_count = parsed.depth.min(path_stack.len());
        path_stack.truncate(parent_count);
        let mut nodes = path_stack
            .iter()
            .cloned()
            .map(|coordinate| DependencyPathNode { coordinate })
            .collect::<Vec<_>>();
        nodes.push(DependencyPathNode {
            coordinate: parsed.coordinate.coordinate.clone(),
        });
        path_stack.push(parsed.coordinate.coordinate.clone());

        let builder = builders
            .entry(parsed.coordinate.identity.clone())
            .or_default();
        builder
            .requested_versions
            .insert(parsed.requested_version.clone());
        if parsed.status == DependencyPathStatus::Selected {
            builder.selected_version = Some(parsed.coordinate.version.clone());
            if parsed.depth == 1 {
                builder
                    .selection_reasons
                    .insert(DependencySelectionReason::DirectDeclaration);
            }
        }
        if parsed
            .annotations
            .iter()
            .any(|annotation| annotation.to_ascii_lowercase().contains("managed"))
        {
            builder
                .selection_reasons
                .insert(DependencySelectionReason::DependencyManagement);
        }
        builder.paths.push(DependencyResolutionPath {
            module: module.clone(),
            nodes,
            requested_version: parsed.requested_version,
            status: parsed.status,
            annotations: parsed.annotations,
        });
    }

    let explanations = builders
        .into_iter()
        .map(|(artifact, mut builder)| {
            add_mediation_reason(&mut builder);
            DependencyResolutionExplanation {
                artifact,
                selected_version: builder.selected_version,
                requested_versions: builder.requested_versions.into_iter().collect(),
                selection_reasons: builder.selection_reasons.into_iter().collect(),
                paths: builder.paths,
            }
        })
        .collect();
    ParsedDependencyResolution {
        explanations,
        malformed,
    }
}

fn add_mediation_reason(builder: &mut DependencyExplanationBuilder) {
    let has_conflict = builder
        .paths
        .iter()
        .any(|path| path.status == DependencyPathStatus::ConflictOmitted);
    if has_conflict {
        if !builder
            .selection_reasons
            .contains(&DependencySelectionReason::DirectDeclaration)
        {
            builder
                .selection_reasons
                .insert(DependencySelectionReason::NearestDefinition);
        }
    } else if builder.requested_versions.len() == 1 {
        builder
            .selection_reasons
            .insert(DependencySelectionReason::OnlyCandidate);
    }
}

fn maven_log_message(line: &str) -> &str {
    let line = line.trim_start().trim_end();
    for level in ["[INFO]", "[WARNING]", "[WARN]", "[ERROR]"] {
        if let Some(message) = line.strip_prefix(level) {
            return message.strip_prefix(' ').unwrap_or(message).trim_end();
        }
    }
    line
}

fn plugin_module_artifact(line: &str) -> Option<&str> {
    let (_, remainder) = line.split_once(" @ ")?;
    let artifact = remainder.trim_end_matches('-').trim();
    (!artifact.is_empty()).then_some(artifact)
}

fn module_selector(project: &MavenProject, artifact_id: &str) -> String {
    project
        .modules
        .iter()
        .filter(|module| module.artifact_id == artifact_id)
        // A module that needs no profile wins over a profile's variant of it.
        .min_by_key(|module| module.profile.is_some())
        .map_or_else(|| ".".to_owned(), |module| module.selector.clone())
}

fn parse_root_coordinate(line: &str) -> Option<(&str, String)> {
    if line.contains(char::is_whitespace) || line.starts_with('(') {
        return None;
    }
    let parts = line.split(':').collect::<Vec<_>>();
    if !(4..=5).contains(&parts.len()) || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    Some((parts[1], normalize_coordinate(&parts)?))
}

fn parse_dependency_line(line: &str, marker_index: usize) -> Option<ParsedDependencyLine> {
    let depth = marker_index / 3 + 1;
    let value = line.get(marker_index + 3..)?.trim();
    let (coordinate_text, annotations) = split_dependency_annotations(value);
    let parts = coordinate_text
        .trim_matches(|character| character == '(' || character == ')')
        .split(':')
        .collect::<Vec<_>>();
    let coordinate = parse_dependency_coordinate(&parts)?;
    let annotation_text = annotations.join("; ").to_ascii_lowercase();
    let status = if annotation_text.contains("excluded") || annotation_text.contains("exclusion") {
        DependencyPathStatus::Excluded
    } else if annotation_text.contains("omitted for conflict") {
        DependencyPathStatus::ConflictOmitted
    } else if annotation_text.contains("omitted for duplicate") {
        DependencyPathStatus::DuplicateOmitted
    } else {
        DependencyPathStatus::Selected
    };
    let requested_version =
        managed_from_version(&annotations).unwrap_or_else(|| coordinate.version.clone());
    Some(ParsedDependencyLine {
        depth,
        coordinate,
        status,
        annotations,
        requested_version,
    })
}

fn split_dependency_annotations(value: &str) -> (&str, Vec<String>) {
    let trimmed = value.trim();
    if let Some(inner) = trimmed
        .strip_prefix('(')
        .and_then(|text| text.strip_suffix(')'))
        && let Some((coordinate, annotation)) = inner.split_once(" - ")
    {
        return (coordinate.trim(), vec![annotation.trim().to_owned()]);
    }
    if let Some((coordinate, annotation)) = trimmed.rsplit_once(" (") {
        return (
            coordinate.trim(),
            vec![annotation.trim_end_matches(')').trim().to_owned()],
        );
    }
    (trimmed, Vec::new())
}

fn parse_dependency_coordinate(parts: &[&str]) -> Option<ParsedDependencyCoordinate> {
    if !matches!(parts.len(), 5 | 6) || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let scope_index = parts.iter().position(|part| is_dependency_scope(part))?;
    let version_index = match (parts.len(), scope_index) {
        (5, 4) => 3,
        (5, 3) => 4,
        (6, 5) => 4,
        (6, 4) => 5,
        _ => return None,
    };
    let classifier = (parts.len() == 6).then_some(parts[3]);
    let identity = classifier.map_or_else(
        || format!("{}:{}:{}", parts[0], parts[1], parts[2]),
        |classifier| format!("{}:{}:{}:{classifier}", parts[0], parts[1], parts[2]),
    );
    let coordinate = classifier.map_or_else(
        || format!("{}:{}:{}", parts[0], parts[1], parts[version_index]),
        |classifier| {
            format!(
                "{}:{}:{}:{classifier}",
                parts[0], parts[1], parts[version_index]
            )
        },
    );
    Some(ParsedDependencyCoordinate {
        identity,
        coordinate,
        version: parts[version_index].to_owned(),
    })
}

fn normalize_coordinate(parts: &[&str]) -> Option<String> {
    match parts {
        [group, artifact, _kind, version] => Some(format!("{group}:{artifact}:{version}")),
        [group, artifact, _kind, classifier, version] => {
            Some(format!("{group}:{artifact}:{version}:{classifier}"))
        }
        _ => None,
    }
}

fn is_dependency_scope(value: &str) -> bool {
    matches!(
        value,
        "compile" | "provided" | "runtime" | "test" | "system" | "import"
    )
}

fn managed_from_version(annotations: &[String]) -> Option<String> {
    annotations.iter().find_map(|annotation| {
        let lowercase = annotation.to_ascii_lowercase();
        let start = lowercase.find("version managed from ")? + "version managed from ".len();
        annotation[start..]
            .split([';', ',', ' '])
            .next()
            .filter(|version| !version.is_empty())
            .map(str::to_owned)
    })
}

fn coordinate_matches(pattern: &str, explanation: &DependencyResolutionExplanation) -> bool {
    wildcard_matches(pattern, &explanation.artifact)
        || explanation.paths.iter().any(|path| {
            path.nodes
                .last()
                .is_some_and(|node| wildcard_matches(pattern, &node.coordinate))
        })
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut pattern_index, mut value_index) = (0, 0);
    let (mut star_index, mut star_value_index) = (None, 0);
    while value_index < value.len() {
        if pattern.get(pattern_index) == Some(&value[value_index]) {
            pattern_index += 1;
            value_index += 1;
        } else if pattern.get(pattern_index) == Some(&b'*') {
            star_index = Some(pattern_index);
            pattern_index += 1;
            star_value_index = value_index;
        } else if let Some(star) = star_index {
            pattern_index = star + 1;
            star_value_index += 1;
            value_index = star_value_index;
        } else {
            return false;
        }
    }
    pattern[pattern_index..]
        .iter()
        .all(|character| *character == b'*')
}

fn parse_dependency_tree(output: &str) -> Vec<DependencyNode> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches("[INFO]").trim();
            // Unmarked lines include the project root and Maven diagnostics.
            let marker = line.find("+- ").or_else(|| line.find("\\- "))?;
            let prefix = &line[..marker];
            if !prefix.len().is_multiple_of(3)
                || !prefix
                    .as_bytes()
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .all(|chunk| chunk == b"|  " || chunk == b"   ")
            {
                return None;
            }
            let depth = marker / 3 + 1;
            let coordinate = line[marker + 3..].trim();
            let coordinate = coordinate.split_whitespace().next()?.trim_end_matches(',');
            let parts = coordinate.split(':').collect::<Vec<_>>();
            if parts.iter().any(|part| part.is_empty())
                || !matches!(
                    parts.last().copied(),
                    Some("compile" | "provided" | "runtime" | "test" | "system" | "import")
                )
            {
                return None;
            }
            let (normalized, scope) = match parts.as_slice() {
                [group, artifact, _kind, version, scope] => (
                    format!("{group}:{artifact}:{version}"),
                    Some((*scope).to_owned()),
                ),
                [group, artifact, _kind, classifier, version, scope] => (
                    format!("{group}:{artifact}:{version}:{classifier}"),
                    Some((*scope).to_owned()),
                ),
                _ => return None,
            };
            Some(DependencyNode {
                depth,
                coordinate: normalized,
                scope,
            })
        })
        .collect()
}

/// The coordinates of the classpath `lines`; whether an entry is no repository artifact.
fn parse_classpath(lines: &[&str]) -> (Vec<String>, bool) {
    let mut incomplete = false;
    let mut artifacts = lines
        .iter()
        .flat_map(|classpath| classpath.split(':'))
        .filter(|item| !item.is_empty())
        .filter_map(|item| match coordinate_from_repository_path(item) {
            Some(coordinate) => Some(coordinate),
            None => {
                incomplete = true;
                None
            }
        })
        .collect::<Vec<_>>();
    artifacts.sort();
    artifacts.dedup();
    (artifacts, incomplete)
}

/// The files of the classpath `lines`; whether an entry is a relative path.
fn parse_classpath_paths(lines: &[&str]) -> (Vec<PathBuf>, bool) {
    let mut incomplete = false;
    let mut paths = lines
        .iter()
        .flat_map(|classpath| classpath.split(':'))
        .filter(|item| !item.is_empty())
        .filter_map(|item| {
            let path = PathBuf::from(item);
            if path.is_absolute() {
                Some(path)
            } else {
                incomplete = true;
                None
            }
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    (paths, incomplete)
}

fn classpath_lines(output: &str) -> (Vec<&str>, bool) {
    let mut lines = output.lines();
    let mut classpaths = Vec::new();
    let mut found_marker = false;
    let mut incomplete = false;
    while let Some(line) = lines.next() {
        if !line.contains("Dependencies classpath:") {
            continue;
        }
        found_marker = true;
        match lines.next() {
            Some(classpath) => classpaths.push(classpath.trim()),
            None => incomplete = true,
        }
    }
    (classpaths, incomplete || !found_marker)
}

fn coordinate_from_repository_path(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    let relative = normalized.strip_prefix("<MAVEN_REPOSITORY>/").or_else(|| {
        normalized
            .rsplit_once("/repository/")
            .map(|(_, value)| value)
    })?;
    let parts = relative.split('/').collect::<Vec<_>>();
    if parts.len() < 4 {
        return None;
    }
    let file_name = parts.last()?.strip_suffix(".jar")?;
    let version = parts[parts.len() - 2];
    let artifact = parts[parts.len() - 3];
    let group = parts[..parts.len() - 3].join(".");
    let prefix = format!("{artifact}-{version}");
    let suffix = file_name.strip_prefix(&prefix)?;
    let classifier = suffix.strip_prefix('-').filter(|value| !value.is_empty());
    Some(classifier.map_or_else(
        || format!("{group}:{artifact}:{version}"),
        |classifier| format!("{group}:{artifact}:{version}:{classifier}"),
    ))
}

#[derive(Debug, Deserialize, Default)]
struct RawJacocoReport {
    #[serde(rename = "group", default)]
    groups: Vec<RawJacocoGroup>,
    #[serde(rename = "package", default)]
    packages: Vec<RawJacocoPackage>,
    #[serde(rename = "counter", default)]
    counters: Vec<RawJacocoCounter>,
}

#[derive(Debug, Deserialize)]
struct RawJacocoGroup {
    #[serde(rename = "@name", default)]
    name: String,
    #[serde(rename = "group", default)]
    groups: Vec<RawJacocoGroup>,
    #[serde(rename = "package", default)]
    packages: Vec<RawJacocoPackage>,
    #[serde(rename = "counter", default)]
    counters: Vec<RawJacocoCounter>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawJacocoCounter {
    #[serde(rename = "@type")]
    kind: String,
    #[serde(rename = "@missed")]
    missed: u64,
    #[serde(rename = "@covered")]
    covered: u64,
}

#[derive(Debug, Deserialize)]
struct RawJacocoPackage {
    #[serde(rename = "@name", default)]
    name: String,
    #[serde(rename = "class", default)]
    classes: Vec<RawJacocoClass>,
    #[serde(rename = "sourcefile", default)]
    source_files: Vec<RawJacocoSourceFile>,
}

#[derive(Debug, Deserialize)]
struct RawJacocoSourceFile {
    #[serde(rename = "@name", default)]
    name: String,
    #[serde(rename = "line", default)]
    lines: Vec<RawJacocoLine>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct RawJacocoLine {
    #[serde(rename = "@nr")]
    number: u64,
    #[serde(rename = "@ci", default)]
    covered_instructions: u64,
}

#[derive(Debug, Deserialize)]
struct RawJacocoClass {
    #[serde(rename = "@name", default)]
    name: String,
    #[serde(rename = "counter", default)]
    counters: Vec<RawJacocoCounter>,
}

struct ParsedCoverageReport {
    owner: CoverageOwner,
    metrics: CoverageMetrics,
    classes: Vec<CoverageClass>,
    stale: bool,
}

struct ParsedCoverageReports {
    reports: Vec<ParsedCoverageReport>,
    missing_modules: Vec<String>,
    /// Reports beyond `MAX_XML_FILES`, which were not read.
    skipped: usize,
}

fn report_is_stale(report: &Path, module_root: &Path) -> Result<bool> {
    let report_modified = report.metadata()?.modified()?;
    for directory in ["target/classes", "target/test-classes"] {
        let directory = module_root.join(directory);
        if !directory.is_dir() {
            continue;
        }
        for entry in WalkDir::new(directory).follow_links(false) {
            crate::blocking::checkpoint()?;
            let entry = entry.context("cannot read compiled class directory")?;
            if entry.file_type().is_file() && entry.metadata()?.modified()? > report_modified {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn coverage_counter(counter: &RawJacocoCounter) -> CoverageCounter {
    let total = counter.missed + counter.covered;
    CoverageCounter {
        missed: counter.missed,
        covered: counter.covered,
        percent: (total > 0).then(|| counter.covered as f64 * 100.0 / total as f64),
    }
}

fn coverage_metrics(counters: &[RawJacocoCounter]) -> CoverageMetrics {
    let find = |kind: &str| {
        counters
            .iter()
            .find(|counter| counter.kind == kind)
            .map(coverage_counter)
    };
    CoverageMetrics {
        instructions: find("INSTRUCTION"),
        branches: find("BRANCH"),
        lines: find("LINE"),
        methods: find("METHOD"),
        classes: find("CLASS"),
    }
}

fn coverage_status(reports: &[ParsedCoverageReport]) -> CoverageStatus {
    if reports.is_empty() {
        CoverageStatus::Missing
    } else if reports.iter().any(|report| report.stale) {
        CoverageStatus::Stale
    } else {
        CoverageStatus::Available
    }
}

fn coverage_summary(parsed: ParsedCoverageReports) -> CoverageSummaryResult {
    let status = coverage_status(&parsed.reports);
    let project_metrics =
        aggregate_coverage_metrics(parsed.reports.iter().map(|report| &report.metrics));
    CoverageSummaryResult {
        status,
        project_metrics,
        reports: parsed
            .reports
            .into_iter()
            .map(|report| ModuleCoverage {
                module: report.owner.name,
                metrics: report.metrics,
                stale: report.stale,
            })
            .collect(),
        missing_modules: parsed.missing_modules,
        incomplete: parsed.skipped > 0,
        skipped_reports: parsed.skipped,
        error: None,
    }
}

fn aggregate_coverage_metrics<'a>(
    metrics: impl Iterator<Item = &'a CoverageMetrics>,
) -> CoverageMetrics {
    let metrics = metrics.collect::<Vec<_>>();
    let sum = |select: fn(&CoverageMetrics) -> &Option<CoverageCounter>| {
        let counters = metrics
            .iter()
            .filter_map(|metrics| select(metrics).as_ref())
            .collect::<Vec<_>>();
        (!counters.is_empty()).then(|| {
            let missed = counters.iter().map(|counter| counter.missed).sum();
            let covered = counters.iter().map(|counter| counter.covered).sum();
            let total = missed + covered;
            CoverageCounter {
                missed,
                covered,
                percent: (total > 0).then(|| covered as f64 * 100.0 / total as f64),
            }
        })
    };
    CoverageMetrics {
        instructions: sum(|metrics| &metrics.instructions),
        branches: sum(|metrics| &metrics.branches),
        lines: sum(|metrics| &metrics.lines),
        methods: sum(|metrics| &metrics.methods),
        classes: sum(|metrics| &metrics.classes),
    }
}

fn coverage_gaps(parsed: ParsedCoverageReports, limit: usize) -> CoverageGapResult {
    let status = coverage_status(&parsed.reports);
    let mut ranked = parsed
        .reports
        .iter()
        .flat_map(|report| {
            report.classes.iter().map(move |class| {
                let metrics = coverage_metrics(&class.counters);
                let score = metrics
                    .lines
                    .as_ref()
                    .or(metrics.instructions.as_ref())
                    .map_or(u64::MAX, coverage_basis_points);
                let missed = metrics
                    .lines
                    .as_ref()
                    .or(metrics.instructions.as_ref())
                    .map_or(0, |counter| counter.missed);
                (
                    score,
                    std::cmp::Reverse(missed),
                    CoverageGap {
                        module: report.owner.name.clone(),
                        package_name: class.package.replace('/', "."),
                        class_name: class.name.replace('/', "."),
                        line: metrics.lines,
                        branch: metrics.branches,
                        instruction: metrics.instructions,
                    },
                )
            })
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        (&left.0, &left.1, &left.2.module, &left.2.class_name).cmp(&(
            &right.0,
            &right.1,
            &right.2.module,
            &right.2.class_name,
        ))
    });
    let incomplete = ranked.len() > limit || parsed.skipped > 0;
    CoverageGapResult {
        status,
        gaps: ranked
            .into_iter()
            .take(limit)
            .map(|(_, _, gap)| gap)
            .collect(),
        missing_modules: parsed.missing_modules,
        incomplete,
        skipped_reports: parsed.skipped,
        error: None,
    }
}

fn coverage_basis_points(counter: &CoverageCounter) -> u64 {
    let total = counter.missed + counter.covered;
    counter
        .covered
        .saturating_mul(10_000)
        .checked_div(total)
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "../tests/unit/project.rs"]
mod tests;
