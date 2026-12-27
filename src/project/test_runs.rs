//! The runner's structured test runs: lifecycle phases, focused tests and test classes.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::PathBuf,
    sync::atomic::Ordering,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

use super::{
    FocusedTestInvocation, FocusedTestResult, LastTestFailures, MavenBuildOutcome,
    MavenBuildResult, MavenInvocation, MavenLifecycleResult, MavenRunStatus, MavenRunner,
    ReactorSources, ReportSource, TestClassList, TestGoalScanner, TestKind, TestReportOutcome,
    focused_test_result_bytes, focused_test_selector, is_in_place, parse_test_reports,
    report_files, run_trace::MavenOperation, test_classes,
};

/// A `-Dtest` value that matches no class, so an integration-test run executes no unit test.
const NO_UNIT_TEST_SELECTOR: &str = "MavenMcpNoUnitTest";

impl MavenRunner {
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
                self.failed(started, error),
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
                let build = self.failed(requested, error);
                return (build, TestReportOutcome::missing(), None);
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
    pub(super) fn report_modules(&self) -> Vec<(String, PathBuf)> {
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
                self.failed(started, error),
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
