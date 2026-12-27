//! The Maven runner layer: discovery of a trusted Maven project, the serialized Maven child
//! processes and the structured results that are read from their output and reports. Each
//! topic lives in its own module below `project/`; this file only declares them and names
//! what they share.

mod argument_policy;
mod build_result;
mod classpath;
mod classpath_output;
mod console_output;
mod coverage_selection;
mod dependencies;
mod discovery;
mod effective_pom;
mod focused_test;
mod jacoco;
mod model;
mod orphan_protection;
mod process;
mod reactor_modules;
mod report_files;
mod run_trace;
mod runner;
mod stack_frames;
mod surefire;
mod test_classes;
mod test_results;
mod test_runs;
mod wrapper_distribution;

pub use build_result::{
    CompilerDiagnostic, MavenBuildOutcome, MavenBuildResult, ReactorModuleResult,
    ReactorModuleStatus,
};
pub use classpath::{ClasspathKind, MavenClasspathPaths, MavenClasspathResult};
pub(crate) use console_output::strip_ansi;
pub(crate) use dependencies::validate_coordinate_filter;
pub use dependencies::{
    DependencyNode, DependencyPathNode, DependencyPathStatus, DependencyResolutionExplanation,
    DependencyResolutionPath, DependencyResolutionResult, DependencyResolutionStatus,
    DependencyScope, DependencySelectionReason, DependencyTreeResult,
};
pub use discovery::{
    UNTRUSTED_PROJECT, UnusableExecutable, canonical_project_root, recheck_project_root,
    resolve_trusted_path,
};
pub use effective_pom::{
    DiagnosticStatus, EffectiveCoordinate, EffectiveDependency, EffectiveExclusion,
    EffectivePlugin, EffectivePomResult, EffectiveProject,
};
pub use jacoco::{
    CoverageCounter, CoverageGap, CoverageGapResult, CoverageMetrics, CoverageStatus,
    CoverageSummaryResult, ModuleCoverage,
};
pub use model::{
    FocusedTestInvocation, LifecyclePhase, MAVEN_OUTPUT_TAIL_BYTES, MavenExecutableKind,
    MavenInvocation, MavenModule, MavenOutputMode, MavenProject, MavenRunResult, MavenRunStatus,
    ReactorCoordinates, SkippedModule, SkippedModuleReason, StreamTails, TestKind,
};
pub(crate) use process::{ProcessGroupGuard, terminate_process_group};
pub use runner::MavenRunner;
pub use test_classes::{TestClassList, TestClassSource};
pub use test_results::{
    FocusedTestResult, LastTestFailures, MavenLifecycleResult, ReportSource, TestFailureDetail,
    TestFailureKind, TestFailureLocation, TestReportStatus, TestSummary,
};

use classpath_output::{ClasspathFiles, ClasspathOutput, executed_modules};
use console_output::{compiler_diagnostics, reports_test_failures};
use coverage_selection::{CoverageClass, CoverageOwner, LoadedReport};
use dependencies::maven_log_message;
use discovery::{
    MavenExecutable, Unresolved, WRAPPER_NOT_EXECUTABLE, canonicalize_directory, is_executable,
    is_in_place, outside_directories, resolve_within, select_executable,
    wrapper_distribution_homes,
};
use focused_test::{TestGoalScanner, focused_test_result_bytes, focused_test_selector};
use jacoco::{
    RawJacocoCounter, RawJacocoGroup, RawJacocoPackage, RawJacocoReport, RawJacocoSourceFile,
};
use model::whole_lines_start;
use process::{ProjectOutput, elapsed_ms};
use reactor_modules::{ModuleLocation, discover_project};
use stack_frames::{ProjectFrame, ReactorSources};
use surefire::{FAILSAFE_SUMMARY_FILE, parse_test_reports};
use test_results::{TestReportOutcome, is_zero};
use wrapper_distribution::WrapperEnvironment;

// The names that the unit tests below `tests/unit/project/` take through `use super::*`.
#[cfg(test)]
use {
    crate::config::{
        ChildEnvironment, JavaEnvironment, MavenExecutionConfig, ProjectExecutionConfig,
    },
    dependencies::{parse_dependency_resolution, parse_dependency_tree},
    effective_pom::parse_effective_pom,
    focused_test::{MAX_SCANNED_LINE_BYTES, MAX_TEST_SELECTOR_BYTES, TestGoalOutput},
    nix::{sys::signal::Signal, unistd::Pid},
    std::{
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::Arc,
        time::{Duration, SystemTime},
    },
    surefire::{MAX_STACK_TRACE_CHARS, MAX_STACK_TRACE_LINES},
    tokio::sync::Semaphore,
};

#[cfg(test)]
#[path = "../tests/unit/project.rs"]
mod tests;
