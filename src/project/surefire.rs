//! Parsing of the Surefire and Failsafe XML reports.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{
    ProjectFrame, ReactorSources, ReportSource, TestFailureDetail, TestFailureKind,
    TestFailureLocation, TestReportOutcome, TestReportStatus, TestSummary,
};

pub(super) const FAILSAFE_SUMMARY_FILE: &str = "failsafe-summary.xml";

/// Longest reported test failure message, in characters.
const MAX_TEST_MESSAGE_CHARS: usize = 2_000;

/// Longest reported test stack trace, in lines and in characters.
pub(super) const MAX_STACK_TRACE_LINES: usize = 64;

pub(super) const MAX_STACK_TRACE_CHARS: usize = 8_000;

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
pub(super) struct ParsedTestReports {
    /// The report sets that contributed counts or a failure message.
    pub(super) sources: BTreeSet<ReportSource>,
    pub(super) summary: TestSummary,
    pub(super) failures: Vec<TestFailureDetail>,
    pub(super) failure_messages: Vec<String>,
    pub(super) file_errors: Vec<String>,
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

    pub(super) fn into_outcome(self) -> TestReportOutcome {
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
pub(super) fn parse_test_reports(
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
