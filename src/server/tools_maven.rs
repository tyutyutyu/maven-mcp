//! The tools of the Maven project: its model, the Maven runs and the reports they leave.

use rmcp::{ErrorData, handler::server::wrapper::Parameters, tool, tool_router};

use super::MavenMcpServer;
use super::requests::{
    CoverageGapRequest, DependencyResolutionRequest, DependencyTreeRequest, FocusedTestRequest,
    Indexed, MavenArgumentsRequest, MavenClasspathRequest, MavenLifecycleRequest,
    ProjectModuleRequest, ProjectPathRequest, RefreshResult, RefreshStatus, TestClassListRequest,
};
use super::response_limit::Json;
use crate::project::{
    CoverageGapResult, CoverageSummaryResult, DependencyResolutionResult,
    DependencyResolutionStatus, DependencyTreeResult, EffectivePomResult, FocusedTestInvocation,
    FocusedTestResult, LastTestFailures, MavenClasspathResult, MavenInvocation,
    MavenLifecycleResult, MavenProject, MavenRunResult, TestClassList,
};

#[tool_router(router = maven_tool_router, vis = "pub(super)")]
impl MavenMcpServer {
    #[tool(
        description = "Return the validated root POM, packaging, Maven Wrapper, and reactor module model of the canonical project root without starting Maven. maven_executable_kind says what runs Maven: the project's wrapper or the configured MAVEN_EXECUTABLE. Profile modules carry their profile id; modules that are missing or outside every trusted directory tree are listed in skipped_modules",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn inspect_maven_project(
        &self,
        Parameters(request): Parameters<ProjectPathRequest>,
    ) -> Result<Json<MavenProject>, ErrorData> {
        Ok(Json(
            self.runner_for(&request.project_path)?.project().clone(),
        ))
    }

    #[tool(
        description = "Explicitly refresh one trusted project: drop its cached model and index, abandon any running build, re-read the POMs, wrapper and Maven configuration, and rebuild the index. Starts Maven for the classpath goal through the shared execution permit and the same offline/network policy as the first index-dependent request; the refresh itself never deletes or rewrites the local Maven repository, and other projects' caches are untouched. Returns status refreshed only after the rebuild succeeded; unbuilt_modules names unbuilt reactor modules that the rebuilt index lacks. A project_path that fails validation is an error that changes nothing; a failure after the invalidation is an error and the project stays invalidated, so the next request retries.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn refresh_maven_project(
        &self,
        Parameters(request): Parameters<ProjectPathRequest>,
    ) -> Result<Json<Indexed<RefreshResult>>, ErrorData> {
        let stats = self.refresh_project(&request.project_path).await?;
        Ok(Json(stats.map(|index| RefreshResult {
            status: RefreshStatus::Refreshed,
            invalidated: true,
            model_reloaded: true,
            index_rebuilt: true,
            index,
        })))
    }

    #[tool(
        description = "Run Maven goals and arguments in a project inside a trusted directory tree without shell interpretation. By default the server adds --offline unless MAVEN_EXECUTION_NETWORK=true and -Dmaven.repo.local when MAVEN_EXECUTION_REPO_PATH is set, and rejects arguments that change the POM, settings, toolchains, local repository, Maven extensions, Maven user home or working directory, or read options from a file (--at-file), and exec, antrun, install:install-file and deploy goals. MAVEN_ALLOW_ARBITRARY_EXECUTION=true passes every argument unchanged and adds none. Execution is not a sandbox. Returns bounded, redacted stdout/stderr and execution status.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn run_maven(
        &self,
        Parameters(request): Parameters<MavenArgumentsRequest>,
    ) -> Result<Json<MavenRunResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        let mut result = runner
            .run_arguments(&request.arguments)
            .await
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        // Arbitrary goals may change dependencies, sources or classpath.
        self.invalidate_project(runner.root()).await?;
        result.apply_output(request.output);
        Ok(Json(result))
    }

    #[tool(
        description = "Run an allowlisted Maven compile, test-compile, test, or verify phase in the requested trusted project with optional validated reactor selection; test and verify also return structured counts and bounded failure details (exception type, stack trace and the first project source location) from the Surefire and Failsafe reports of the run; use run_maven for arbitrary goals and arguments",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn run_maven_lifecycle(
        &self,
        Parameters(request): Parameters<MavenLifecycleRequest>,
    ) -> Result<Json<MavenLifecycleResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        let mut result = runner
            .run_lifecycle(&MavenInvocation {
                phase: request.phase,
                module: request.module,
                also_make: request.also_make,
            })
            .await;
        // Packaging and verification change the reactor outputs on the classpath.
        self.invalidate_project(runner.root()).await?;
        result.apply_output(request.output);
        Ok(Json(result))
    }

    #[tool(
        description = "List Java and Kotlin test classes under the canonical project root and its reactor modules, filtered by module and name; compiled test classes are preferred (tests Surefire recognises, nested classes included), source file names are the fallback, source says which was used and truncated marks a partial result",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn list_maven_test_classes(
        &self,
        Parameters(request): Parameters<TestClassListRequest>,
    ) -> Result<Json<TestClassList>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        if let Some(module) = request.module.as_deref() {
            runner
                .require_module(module)
                .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        }
        self.blocking(move || {
            runner.test_classes(
                request.module.as_deref(),
                request.query.as_deref(),
                request.limit,
            )
        })
        .await?
        .map(Json)
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))
    }

    #[tool(
        description = "Run the tests that a validated selector (class, method, pattern or list) picks, unit tests through Surefire or integration tests through Failsafe, and return structured counts and bounded failure details (exception type, stack trace and the first project source location); tests_executed and report_status tell a run that executed no test from a passed one",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn run_maven_test(
        &self,
        Parameters(request): Parameters<FocusedTestRequest>,
    ) -> Result<Json<FocusedTestResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        let mut result = runner
            .run_focused_test(&FocusedTestInvocation {
                test_class: request.test_class,
                test_method: request.test_method,
                module: request.module,
                also_make: request.also_make,
                kind: request.kind,
            })
            .await;
        // Compiling and testing change the reactor outputs on the classpath.
        self.invalidate_project(runner.root()).await?;
        result.build.apply_output(request.output);
        Ok(Json(result))
    }

    #[tool(
        description = "Return failures from the last focused Maven test run of the canonical project root in this server process",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn get_last_maven_test_failures(
        &self,
        Parameters(request): Parameters<ProjectPathRequest>,
    ) -> Result<Json<LastTestFailures>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        Ok(Json(runner.last_test_failures().await))
    }

    #[tool(
        description = "Resolve an effective Maven POM into structured project, parent, property, dependency, and plugin metadata",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn get_effective_pom(
        &self,
        Parameters(request): Parameters<ProjectModuleRequest>,
    ) -> Result<Json<EffectivePomResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        let mut result = runner.effective_pom(request.module.as_deref()).await;
        result.build.apply_output(request.output);
        Ok(Json(result))
    }

    #[tool(
        description = "Return a normalized Maven dependency tree with optional validated module, scope, and coordinate filters",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn get_dependency_tree(
        &self,
        Parameters(request): Parameters<DependencyTreeRequest>,
    ) -> Result<Json<DependencyTreeResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        let mut result = runner
            .dependency_tree(
                request.module.as_deref(),
                request.scope,
                request.coordinate_filter.as_deref(),
            )
            .await;
        result.build.apply_output(request.output);
        Ok(Json(result))
    }

    #[tool(
        description = "Explain selected and omitted Maven dependency versions with module-aware paths and mediation reasons",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn explain_dependency_resolution(
        &self,
        Parameters(request): Parameters<DependencyResolutionRequest>,
    ) -> Result<Json<DependencyResolutionResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        let mut result = runner
            .explain_dependency_resolution(
                request.module.as_deref(),
                request.scope,
                request.coordinate_filter.as_deref(),
            )
            .await;
        if matches!(&result.status, DependencyResolutionStatus::Invalid) {
            return Err(ErrorData::invalid_params(
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "invalid dependency resolution request".to_owned()),
                None,
            ));
        }
        result.build.apply_output(request.output);
        Ok(Json(result))
    }

    #[tool(
        description = "Return a build or test classpath normalized to Maven coordinates without local absolute paths",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn get_maven_classpath(
        &self,
        Parameters(request): Parameters<MavenClasspathRequest>,
    ) -> Result<Json<MavenClasspathResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        let mut result = runner
            .build_classpath(request.module.as_deref(), request.kind)
            .await;
        result.build.apply_output(request.output);
        Ok(Json(result))
    }

    #[tool(
        description = "Read existing JaCoCo XML reports without running Maven and return per-module counters with missing and stale state",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn get_jacoco_coverage(
        &self,
        Parameters(request): Parameters<ProjectPathRequest>,
    ) -> Result<Json<CoverageSummaryResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        Ok(Json(self.blocking(move || runner.jacoco_coverage()).await?))
    }

    #[tool(
        description = "Rank low-coverage classes from existing JaCoCo XML reports without running Maven",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn get_jacoco_coverage_gaps(
        &self,
        Parameters(request): Parameters<CoverageGapRequest>,
    ) -> Result<Json<CoverageGapResult>, ErrorData> {
        let runner = self.runner_for(&request.project_path)?;
        Ok(Json(
            self.blocking(move || runner.jacoco_coverage_gaps(request.limit))
                .await?,
        ))
    }
}
