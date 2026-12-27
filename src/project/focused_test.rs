//! The selector of a focused test run and what its output says about the executed tests.

use anyhow::{Result, bail};

use super::{
    FocusedTestInvocation, FocusedTestResult, ReactorModuleStatus, TestFailureDetail, TestKind,
    TestReportOutcome, TestReportStatus, strip_ansi,
};

pub(super) const MAX_TEST_SELECTOR_BYTES: usize = 512;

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
pub(super) fn focused_test_selector(invocation: &FocusedTestInvocation) -> Result<String> {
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

/// What the output of a focused run says about the goal that runs the selected tests:
/// `surefire:test` for unit tests, `failsafe:integration-test` for integration tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TestGoalOutput {
    /// The goal started.
    pub(super) ran: bool,
    /// The plugin logged that a skip property is active.
    pub(super) skipped: bool,
    /// The plugin counted at least one test, even without writing an XML report.
    pub(super) counted_tests: bool,
}

/// Bytes of an output line that the scanner looks at; the lines it reads are shorter.
pub(super) const MAX_SCANNED_LINE_BYTES: usize = 1024;

/// Reads `TestGoalOutput` from a stream as it arrives, holding at most one line.
pub(super) struct TestGoalScanner {
    pub(super) kind: TestKind,
    pub(super) output: TestGoalOutput,
    pub(super) inside_plugin: bool,
    pub(super) line: Vec<u8>,
}

impl TestGoalScanner {
    pub(super) fn new(kind: TestKind) -> Self {
        Self {
            kind,
            output: TestGoalOutput::default(),
            inside_plugin: false,
            line: Vec::new(),
        }
    }

    pub(super) fn feed(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            let room = MAX_SCANNED_LINE_BYTES - self.line.len();
            self.line.extend_from_slice(&part[..part.len().min(room)]);
            if part.ends_with(b"\n") {
                self.read_line();
            }
        }
    }

    pub(super) fn finish(mut self) -> TestGoalOutput {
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
    pub(super) fn account_for_executed_tests(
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
pub(super) fn focused_test_result_bytes(result: &FocusedTestResult) -> u64 {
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
