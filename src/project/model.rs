//! The project model that discovery reads and the arguments and raw result of a Maven run.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::redaction::redact_sensitive_values;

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

/// `groupId:artifactId` of the root and every reactor module that declares or inherits a
/// `groupId`, with the version it declares or inherits, or `None` when that is not a literal.
pub type ReactorCoordinates = BTreeMap<String, Option<String>>;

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
    pub(super) fn argument(self) -> &'static str {
        match self {
            Self::Compile => "compile",
            Self::TestCompile => "test-compile",
            Self::Test => "test",
            Self::Verify => "verify",
        }
    }

    pub(super) fn runs_tests(self) -> bool {
        matches!(self, Self::Test | Self::Verify)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct MavenInvocation {
    pub phase: LifecyclePhase,
    pub module: Option<String>,
    pub also_make: bool,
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
pub(super) fn whole_lines_start(bytes: &[u8]) -> usize {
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
