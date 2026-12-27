//! The public results of the structured test runs.

use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    CompilerDiagnostic, MavenBuildOutcome, MavenBuildResult, MavenOutputMode, MavenRunResult,
    ReactorModuleResult,
};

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
    pub(super) fn of_report(path: &Path) -> Option<Self> {
        match path.parent()?.file_name()?.to_str()? {
            "surefire-reports" => Some(Self::Surefire),
            "failsafe-reports" => Some(Self::Failsafe),
            _ => None,
        }
    }

    pub(super) fn plugin_name(self) -> &'static str {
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
    pub(super) fn new(build: MavenBuildResult, reports: Option<TestReportOutcome>) -> Self {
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
pub(super) struct TestReportOutcome {
    pub(super) status: TestReportStatus,
    pub(super) sources: Vec<ReportSource>,
    pub(super) summary: Option<TestSummary>,
    pub(super) failures: Vec<TestFailureDetail>,
    pub(super) error: Option<String>,
    /// One entry per report file that could not be read.
    pub(super) file_errors: Vec<String>,
    /// Report files of this run beyond the limit of their report set, which were not read.
    pub(super) skipped: usize,
}

pub(super) fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl TestReportOutcome {
    pub(super) fn missing() -> Self {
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

    pub(super) fn invalid(error: String) -> Self {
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
