//! The runner of one discovered project: its model, the Maven arguments, the general run and the
//! redaction of everything a result quotes.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt::Display,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use tokio::sync::{RwLock, Semaphore};

use super::{
    FocusedTestResult, MavenBuildResult, MavenExecutable, MavenInvocation, MavenProject,
    MavenRunResult, MavenRunStatus, ModuleLocation, ReactorCoordinates, StreamTails,
    UNTRUSTED_PROJECT, UnusableExecutable, argument_policy, canonical_project_root,
    canonicalize_directory, discover_project, elapsed_ms, is_executable, outside_directories,
    run_trace::MavenOperation, select_executable, wrapper_distribution_homes,
};
use crate::config::{
    ChildEnvironment, JavaEnvironment, MavenExecutionConfig, ProjectExecutionConfig,
};
use crate::redaction::{redact_sensitive_values, replace_home_path, replace_path};

#[derive(Debug, Clone)]
pub struct MavenRunner {
    pub(super) root: PathBuf,
    pub(super) executable: MavenExecutable,
    pub(super) project: MavenProject,
    pub(super) reactor_coordinates: ReactorCoordinates,
    pub(super) module_locations: BTreeMap<String, ModuleLocation>,
    pub(super) missing_module_paths: Vec<PathBuf>,
    /// Canonical module directories outside the root and their project-relative spelling,
    /// innermost first, which output redaction replaces.
    pub(super) outside_directories: Vec<(PathBuf, String)>,
    pub(super) timeout: Duration,
    pub(super) max_output_bytes: usize,
    pub(super) max_results: usize,
    pub(super) network_enabled: bool,
    pub(super) java_environment: JavaEnvironment,
    pub(super) child_environment: ChildEnvironment,
    pub(super) execution_repository: Option<PathBuf>,
    pub(super) allow_arbitrary_execution: bool,
    pub(super) permit: Arc<Semaphore>,
    pub(super) last_test_result: Arc<RwLock<Option<FocusedTestResult>>>,
    /// Estimated heap size of `last_test_result`, readable without awaiting its lock.
    pub(super) last_test_result_bytes: Arc<AtomicU64>,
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

    /// The selector of the reactor module with the POM `pom` of [`Self::module_layout`];
    /// `.` for the root project.
    pub fn module_selector(&self, pom: &Path) -> String {
        let layout_path = match pom.file_name() {
            Some(name) if name == "pom.xml" => pom.parent(),
            _ => Some(pom),
        };
        self.module_locations
            .iter()
            .find(|(_, location)| Some(location.layout_path().as_path()) == layout_path)
            .map_or_else(|| ".".to_owned(), |(selector, _)| selector.clone())
    }

    /// The directory of the root project (`.`) or of a reactor module.
    pub(super) fn module_directory(&self, selector: &str) -> PathBuf {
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

    pub(super) fn arguments(&self, invocation: &MavenInvocation) -> Result<Vec<OsString>> {
        let mut arguments =
            self.base_arguments(invocation.module.as_deref(), invocation.also_make)?;
        arguments.push(OsString::from(invocation.phase.argument()));
        Ok(arguments)
    }

    pub(super) fn base_arguments(
        &self,
        module: Option<&str>,
        also_make: bool,
    ) -> Result<Vec<OsString>> {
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
    pub(super) fn require_unchanged_root(&self) -> Result<()> {
        match canonical_project_root(&self.root) {
            Ok(root) if root == self.root => Ok(()),
            _ => bail!(UNTRUSTED_PROJECT),
        }
    }

    /// Creates `target/maven-mcp` one level at a time, so that nothing is created through a
    /// symlink that leads outside the project.
    pub(super) fn maven_output_directory(&self, label: &str) -> Result<PathBuf> {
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

    pub(super) fn redact(&self, bytes: &[u8]) -> (String, usize) {
        self.redact_text(&String::from_utf8_lossy(bytes))
    }

    /// Removes credentials first, so a secret value is replaced whole even when it contains
    /// a path, then replaces the repository, project and home paths with placeholders.
    pub(super) fn redact_text(&self, text: &str) -> (String, usize) {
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

    pub(super) fn redacted(&self, text: &str) -> String {
        self.redact_text(text).0
    }

    /// The build result of a request that ends before its Maven run: a `runner_error` that
    /// carries `error`. Every early failure of a structured request is built from it.
    pub(super) fn failed(&self, started: Instant, error: impl Display) -> MavenBuildResult {
        MavenBuildResult::from_run(self.runner_error(started, error.to_string()))
    }

    pub(super) fn runner_error(&self, started: Instant, message: String) -> MavenRunResult {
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
