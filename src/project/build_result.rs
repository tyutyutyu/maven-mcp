//! The classification of one Maven run: outcome, diagnostics and reactor summary.

use schemars::JsonSchema;
use serde::Serialize;

use super::{
    MavenOutputMode, MavenRunResult, MavenRunStatus, compiler_diagnostics, reports_test_failures,
    strip_ansi,
};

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
