use std::{
    env,
    ffi::OsString,
    fs::File,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nix::unistd::{AccessFlags, access};

pub const DEFAULT_MAX_RESULTS: usize = 100;
pub const DEFAULT_MAX_SOURCE_BYTES: usize = 1_048_576;
pub const DEFAULT_MAVEN_TIMEOUT_SECONDS: usize = 300;
pub const DEFAULT_MAX_MAVEN_OUTPUT_BYTES: usize = 1_048_576;
pub const DEFAULT_MAX_PROJECT_INDEXES: usize = 4;
pub const DEFAULT_MAX_PROJECT_INDEX_BYTES: usize = 1_073_741_824;
pub const DEFAULT_MAX_HEAVY_JOBS: usize = 2;
pub const DEFAULT_MAX_QUEUED_HEAVY_JOBS: usize = 16;
/// Upper bound of the default `MAX_INDEX_WORKERS`, which follows the available parallelism.
pub const DEFAULT_MAX_INDEX_WORKERS_CAP: usize = 4;
/// Upper bound of `MAX_INDEX_WORKERS`.
pub const MAX_CONFIGURABLE_INDEX_WORKERS: usize = 64;
pub const DEFAULT_MAX_XML_BYTES: usize = 16_777_216;
pub const DEFAULT_MAX_JAR_ENTRIES: usize = 200_000;
pub const DEFAULT_MAX_INDEX_ENTRIES: usize = 20_000_000;
pub const DEFAULT_MAX_INDEX_NAME_BYTES: usize = 2_147_483_648;
pub const DEFAULT_MAX_INDEX_CACHE_BYTES: usize = 1_073_741_824;
pub const DEFAULT_MAX_JAR_INFLATED_BYTES: usize = 2_147_483_648;
pub const DEFAULT_MAX_INDEX_INFLATED_BYTES: usize = 8_589_934_592;
/// Upper bound of `MAX_JAR_INFLATED_BYTES` and `MAX_INDEX_INFLATED_BYTES`.
pub const MAX_CONFIGURABLE_INFLATED_BYTES: usize = 1_099_511_627_776;
/// Conservative default below the size at which MCP hosts such as VS Code Copilot move a tool
/// result into host-side storage the model may not be able to read back.
pub const DEFAULT_MAX_MCP_RESPONSE_BYTES: usize = 12_288;
pub const DEFAULT_MAX_MCP_RESULT_CACHE_BYTES: usize = 67_108_864;
pub const MAX_ENTRY_NAME_BYTES: usize = 4096;

static MAX_XML_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_XML_BYTES);
static MAX_JAR_ENTRIES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_JAR_ENTRIES);
static MAX_INDEX_ENTRIES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_INDEX_ENTRIES);
static MAX_INDEX_NAME_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_INDEX_NAME_BYTES);
static MAX_JAR_INFLATED_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_JAR_INFLATED_BYTES);
static MAX_INDEX_INFLATED_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_INDEX_INFLATED_BYTES);
/// Zero until configured, which stands for [`default_index_workers`].
static MAX_INDEX_WORKERS: AtomicUsize = AtomicUsize::new(0);

pub fn default_index_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(DEFAULT_MAX_INDEX_WORKERS_CAP)
}

/// Threads that one project-index build may read archives with.
pub fn max_index_workers() -> usize {
    match MAX_INDEX_WORKERS.load(Ordering::Relaxed) {
        0 => default_index_workers(),
        workers => workers,
    }
}

pub fn max_xml_bytes() -> usize {
    MAX_XML_BYTES.load(Ordering::Relaxed)
}

pub fn max_jar_entries() -> usize {
    MAX_JAR_ENTRIES.load(Ordering::Relaxed)
}

pub fn max_index_entries() -> usize {
    MAX_INDEX_ENTRIES.load(Ordering::Relaxed)
}

pub fn max_index_name_bytes() -> usize {
    MAX_INDEX_NAME_BYTES.load(Ordering::Relaxed)
}

pub fn max_jar_inflated_bytes() -> u64 {
    u64::try_from(MAX_JAR_INFLATED_BYTES.load(Ordering::Relaxed)).unwrap_or(u64::MAX)
}

pub fn max_index_inflated_bytes() -> u64 {
    u64::try_from(MAX_INDEX_INFLATED_BYTES.load(Ordering::Relaxed)).unwrap_or(u64::MAX)
}

pub fn set_inflation_limits(jar: usize, index: usize) {
    MAX_JAR_INFLATED_BYTES.store(jar, Ordering::Relaxed);
    MAX_INDEX_INFLATED_BYTES.store(index, Ordering::Relaxed);
}

pub fn set_resource_limits(xml: usize, jar: usize, index: usize, names: usize) {
    MAX_XML_BYTES.store(xml, Ordering::Relaxed);
    MAX_JAR_ENTRIES.store(jar, Ordering::Relaxed);
    MAX_INDEX_ENTRIES.store(index, Ordering::Relaxed);
    MAX_INDEX_NAME_BYTES.store(names, Ordering::Relaxed);
}

/// Reads an XML file as UTF-8 text, failing deterministically when it exceeds
/// the configured `MAX_XML_BYTES` limit instead of truncating it.
pub fn read_bounded_xml(path: &Path) -> Result<String> {
    read_bounded_xml_with_limit(path, max_xml_bytes())
}

fn read_bounded_xml_with_limit(path: &Path, limit: usize) -> Result<String> {
    read_xml(File::open(path)?, limit)
}

fn read_xml(source: impl Read, limit: usize) -> Result<String> {
    let mut bytes = Vec::new();
    source
        .take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("XML file exceeds configured MAX_XML_BYTES limit of {limit} bytes");
    }
    let xml = String::from_utf8(bytes).context("XML file is not valid UTF-8")?;
    validate_xml_structure(&xml)?;
    Ok(xml)
}

pub const MAX_XML_DEPTH: usize = 128;
pub const MAX_XML_ELEMENTS: usize = 200_000;
pub const MAX_XML_TOTAL_BYTES: usize = 67_108_864;
pub const MAX_XML_FILES: usize = 4096;

fn validate_xml_structure(xml: &str) -> Result<()> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let (mut depth, mut elements) = (0usize, 0usize);
    loop {
        match reader.read_event()? {
            Event::Start(_) => {
                depth += 1;
                elements += 1;
            }
            Event::Empty(_) => {
                if depth >= MAX_XML_DEPTH {
                    bail!("XML exceeds MAX_XML_DEPTH limit of {MAX_XML_DEPTH}");
                }
                elements += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
        if depth > MAX_XML_DEPTH {
            bail!("XML exceeds MAX_XML_DEPTH limit of {MAX_XML_DEPTH}");
        }
        if elements > MAX_XML_ELEMENTS {
            bail!("XML exceeds MAX_XML_ELEMENTS limit of {MAX_XML_ELEMENTS}");
        }
    }
    Ok(())
}

/// How long the report reads of one [`XmlBudget`] wait for named pipes, all of them together.
pub const REPORT_PIPE_TIMEOUT: Duration = Duration::from_secs(10);
const REPORT_PIPE_POLL: Duration = Duration::from_millis(10);

/// A report file that never blocks its reader for good. A Maven run can leave a named pipe at a
/// report location: it is opened without waiting for a writer and then polled until it is
/// closed, the job is cancelled or the deadline passes.
struct ReportReader {
    file: File,
    /// Set for anything but a regular file.
    deadline: Option<Instant>,
    /// Until a writer opened a pipe, it reads as ended.
    writer_seen: bool,
}

impl ReportReader {
    fn open(path: &Path, pipe_deadline: &mut Option<Instant>) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path)?;
        let deadline = (!file.metadata()?.is_file())
            .then(|| *pipe_deadline.get_or_insert_with(|| Instant::now() + REPORT_PIPE_TIMEOUT));
        Ok(Self {
            file,
            deadline,
            writer_seen: false,
        })
    }
}

impl Read for ReportReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(deadline) = self.deadline else {
            return self.file.read(buffer);
        };
        loop {
            crate::blocking::checkpoint().map_err(io::Error::other)?;
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the named pipe was not written and closed in time",
                ));
            }
            match self.file.read(buffer) {
                Ok(0) if !self.writer_seen => {}
                Ok(read) => {
                    self.writer_seen = true;
                    return Ok(read);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.writer_seen = true,
                Err(error) => return Err(error),
            }
            std::thread::sleep(REPORT_PIPE_POLL);
        }
    }
}

#[derive(Default)]
pub struct XmlBudget {
    bytes: usize,
    files: usize,
    pipe_deadline: Option<Instant>,
}

impl XmlBudget {
    pub fn read(&mut self, path: &Path) -> Result<String> {
        self.charge(|limit| read_bounded_xml_with_limit(path, limit))
    }

    /// Like [`Self::read`], for a test or coverage report, which may be a named pipe.
    pub fn read_report(&mut self, path: &Path) -> Result<String> {
        let report = ReportReader::open(path, &mut self.pipe_deadline);
        self.charge(|limit| read_xml(report?, limit))
    }

    fn charge(&mut self, read: impl FnOnce(usize) -> Result<String>) -> Result<String> {
        if self.files >= MAX_XML_FILES {
            bail!("XML set exceeds MAX_XML_FILES limit of {MAX_XML_FILES}");
        }
        let remaining = MAX_XML_TOTAL_BYTES - self.bytes;
        let xml = read(max_xml_bytes().min(remaining)).map_err(|error| {
            let message = format!(
                "XML read failed within MAX_XML_BYTES and MAX_XML_TOTAL_BYTES budgets: {error:#}"
            );
            error.context(message)
        })?;
        self.bytes += xml.len();
        self.files += 1;
        Ok(xml)
    }
}

fn resource_env(name: &str, default: usize, maximum: usize) -> Result<usize> {
    validate_resource_limit(name, positive_env(name, default)?, maximum)
}

fn validate_resource_limit(name: &str, value: usize, maximum: usize) -> Result<usize> {
    if value == 0 || value > maximum {
        bail!("{name} must be between 1 and {maximum}");
    }
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JavaEnvironment {
    Inherit,
    Jenv { root: PathBuf },
}

/// The variables a Maven or jenv child inherits by default.
pub const DEFAULT_CHILD_ENVIRONMENT_NAMES: [&str; 21] = [
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "LANG",
    "TZ",
    "TMPDIR",
    "JAVA_HOME",
    "JAVA_TOOL_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "MAVEN_OPTS",
    "MAVEN_ARGS",
    "MAVEN_USER_HOME",
    "MAVEN_CONFIG",
    "M2_HOME",
    "MAVEN_HOME",
    "JENV_ROOT",
    "NO_PROXY",
    "no_proxy",
    "TERM",
    "CI",
];
/// The locale category variables (`LC_ALL`, `LC_CTYPE`, ...), inherited by default.
pub const DEFAULT_CHILD_ENVIRONMENT_PREFIXES: [&str; 1] = ["LC_"];
/// Proxy variables (`HTTP_PROXY`, `https_proxy`, ...), inherited by default.
pub const PROXY_SUFFIXES: [&str; 2] = ["_PROXY", "_proxy"];

/// Which variables of the server a Maven or jenv child receives. The [`SERVER_ONLY_ENVIRONMENT`]
/// ones are never passed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEnvironment {
    /// The default variables plus the `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST` entries, each a
    /// name or a `NAME*` prefix.
    Allowlist(Vec<String>),
    /// Every variable, selected with `MAVEN_MCP_CHILD_ENVIRONMENT=inherit`.
    Inherit,
}

impl Default for ChildEnvironment {
    fn default() -> Self {
        Self::Allowlist(Vec::new())
    }
}

impl ChildEnvironment {
    /// The variables of this process that a child receives.
    pub fn variables(&self) -> Vec<(OsString, OsString)> {
        self.select(env::vars_os())
    }

    /// The entries of `variables` that a child receives.
    pub fn select(
        &self,
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        variables
            .into_iter()
            .filter(|(name, _)| self.passes(name))
            .collect()
    }

    fn passes(&self, name: &std::ffi::OsStr) -> bool {
        // A name that is not UTF-8 matches no entry of an allowlist.
        let Some(name) = name.to_str() else {
            return matches!(self, Self::Inherit);
        };
        if SERVER_ONLY_ENVIRONMENT.contains(&name) {
            return false;
        }
        let Self::Allowlist(additional) = self else {
            return true;
        };
        DEFAULT_CHILD_ENVIRONMENT_NAMES.contains(&name)
            || DEFAULT_CHILD_ENVIRONMENT_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
            || PROXY_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
            || additional
                .iter()
                .any(|entry| match entry.strip_suffix('*') {
                    Some(prefix) => name.starts_with(prefix),
                    None => name == entry,
                })
    }
}

#[derive(Debug, Clone)]
pub struct MavenExecutionConfig {
    pub trusted_project_directories: Vec<PathBuf>,
    pub maven_executable: Option<PathBuf>,
    pub execution_repository: Option<PathBuf>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub max_results: usize,
    pub network_enabled: bool,
    /// Whether `run_maven` forwards its arguments unchanged, without the restrictions.
    pub allow_arbitrary_execution: bool,
    pub java_environment: JavaEnvironment,
    pub child_environment: ChildEnvironment,
}

#[derive(Debug, Clone)]
pub struct ProjectExecutionConfig {
    pub project_root: PathBuf,
    pub maven_executable: Option<PathBuf>,
    pub execution_repository: Option<PathBuf>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub max_results: usize,
    pub network_enabled: bool,
    /// Whether `run_maven` forwards its arguments unchanged, without the restrictions.
    pub allow_arbitrary_execution: bool,
    pub java_environment: JavaEnvironment,
    pub child_environment: ChildEnvironment,
}

impl ProjectExecutionConfig {
    pub fn from_root(project_root: PathBuf, config: &MavenExecutionConfig) -> Self {
        Self {
            project_root,
            maven_executable: config.maven_executable.clone(),
            execution_repository: config.execution_repository.clone(),
            timeout: config.timeout,
            max_output_bytes: config.max_output_bytes,
            max_results: config.max_results,
            network_enabled: config.network_enabled,
            allow_arbitrary_execution: config.allow_arbitrary_execution,
            java_environment: config.java_environment.clone(),
            child_environment: config.child_environment.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub max_results: usize,
    pub max_source_bytes: usize,
    pub max_project_indexes: usize,
    pub max_project_index_bytes: usize,
    /// Heavy index, archive and file jobs that may execute at the same time.
    pub max_heavy_jobs: usize,
    /// Heavy jobs that may wait for a running slot; further jobs are rejected.
    pub max_queued_heavy_jobs: usize,
    /// Threads that one project-index build, itself one heavy job, may use.
    pub max_index_workers: usize,
    /// Largest complete serialized `tools/call` result; larger results become pageable.
    pub max_mcp_response_bytes: usize,
    /// Aggregate retained bytes of every stored oversized result, and the serialization
    /// budget of one result.
    pub max_mcp_result_cache_bytes: usize,
    pub execution: MavenExecutionConfig,
    /// The on-disk index cache, or `None` when it is disabled or has no location.
    pub index_cache: Option<IndexCacheConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexCacheConfig {
    pub directory: PathBuf,
    pub max_bytes: u64,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_env_with_jenv(false)
    }

    pub fn from_env_with_jenv(use_jenv: bool) -> Result<Self> {
        set_resource_limits(
            resource_env("MAX_XML_BYTES", DEFAULT_MAX_XML_BYTES, MAX_XML_TOTAL_BYTES)?,
            resource_env("MAX_JAR_ENTRIES", DEFAULT_MAX_JAR_ENTRIES, 1_000_000)?,
            resource_env(
                "MAX_INDEX_ENTRIES",
                DEFAULT_MAX_INDEX_ENTRIES,
                DEFAULT_MAX_INDEX_ENTRIES,
            )?,
            resource_env(
                "MAX_INDEX_NAME_BYTES",
                DEFAULT_MAX_INDEX_NAME_BYTES,
                DEFAULT_MAX_INDEX_NAME_BYTES,
            )?,
        );
        set_inflation_limits(
            resource_env(
                "MAX_JAR_INFLATED_BYTES",
                DEFAULT_MAX_JAR_INFLATED_BYTES,
                MAX_CONFIGURABLE_INFLATED_BYTES,
            )?,
            resource_env(
                "MAX_INDEX_INFLATED_BYTES",
                DEFAULT_MAX_INDEX_INFLATED_BYTES,
                MAX_CONFIGURABLE_INFLATED_BYTES,
            )?,
        );
        let max_index_workers = resource_env(
            "MAX_INDEX_WORKERS",
            default_index_workers(),
            MAX_CONFIGURABLE_INDEX_WORKERS,
        )?;
        MAX_INDEX_WORKERS.store(max_index_workers, Ordering::Relaxed);
        Ok(Self {
            max_results: positive_env("MAX_RESULTS", DEFAULT_MAX_RESULTS)?,
            max_source_bytes: positive_env("MAX_SOURCE_BYTES", DEFAULT_MAX_SOURCE_BYTES)?,
            max_project_indexes: positive_env("MAX_PROJECT_INDEXES", DEFAULT_MAX_PROJECT_INDEXES)?,
            max_project_index_bytes: positive_env(
                "MAX_PROJECT_INDEX_BYTES",
                DEFAULT_MAX_PROJECT_INDEX_BYTES,
            )?,
            max_heavy_jobs: positive_env("MAX_HEAVY_JOBS", DEFAULT_MAX_HEAVY_JOBS)?,
            max_queued_heavy_jobs: positive_env(
                "MAX_QUEUED_HEAVY_JOBS",
                DEFAULT_MAX_QUEUED_HEAVY_JOBS,
            )?,
            max_index_workers,
            max_mcp_response_bytes: positive_env(
                "MAX_MCP_RESPONSE_BYTES",
                DEFAULT_MAX_MCP_RESPONSE_BYTES,
            )?,
            max_mcp_result_cache_bytes: positive_env(
                "MAX_MCP_RESULT_CACHE_BYTES",
                DEFAULT_MAX_MCP_RESULT_CACHE_BYTES,
            )?,
            execution: maven_execution_from_env(use_jenv)?,
            index_cache: index_cache_from_env()?,
        })
    }
}

/// Variables that configure only this server's own limits, logging, cache, stats and child
/// environment. No Maven or jenv child receives them, so they cannot change a Maven result and
/// never take part in the persisted classpath identity.
pub const SERVER_ONLY_ENVIRONMENT: [&str; 25] = [
    "MAX_RESULTS",
    "MAX_SOURCE_BYTES",
    "MAX_PROJECT_INDEXES",
    "MAX_PROJECT_INDEX_BYTES",
    "MAX_HEAVY_JOBS",
    "MAX_QUEUED_HEAVY_JOBS",
    "MAX_INDEX_WORKERS",
    "MAX_XML_BYTES",
    "MAX_JAR_ENTRIES",
    "MAX_INDEX_ENTRIES",
    "MAX_INDEX_NAME_BYTES",
    "MAX_INDEX_CACHE_BYTES",
    "MAX_JAR_INFLATED_BYTES",
    "MAX_INDEX_INFLATED_BYTES",
    "MAX_MAVEN_OUTPUT_BYTES",
    "MAX_MCP_RESPONSE_BYTES",
    "MAX_MCP_RESULT_CACHE_BYTES",
    "MAVEN_TIMEOUT_SECONDS",
    "MAVEN_ALLOW_ARBITRARY_EXECUTION",
    "MAVEN_CHILD_ENVIRONMENT_ALLOWLIST",
    "MAVEN_MCP_CHILD_ENVIRONMENT",
    "MAVEN_MCP_INDEX_CACHE",
    "MAVEN_MCP_CACHE_DIR",
    "MAVEN_MCP_RUNTIME_DIR",
    "RUST_LOG",
];

fn index_cache_from_env() -> Result<Option<IndexCacheConfig>> {
    let max_bytes = positive_env("MAX_INDEX_CACHE_BYTES", DEFAULT_MAX_INDEX_CACHE_BYTES)?;
    if !boolean_env_or("MAVEN_MCP_INDEX_CACHE", true)? {
        return Ok(None);
    }
    let directory = index_cache_directory(
        env::var_os("MAVEN_MCP_CACHE_DIR"),
        env::var_os("XDG_CACHE_HOME"),
        env::var_os("HOME"),
    )?;
    Ok(directory.map(|directory| IndexCacheConfig {
        directory,
        max_bytes: u64::try_from(max_bytes).unwrap_or(u64::MAX),
    }))
}

/// `MAVEN_MCP_CACHE_DIR` when set (it must be absolute), otherwise `maven-mcp/index` below
/// an absolute `XDG_CACHE_HOME` or `~/.cache`; `None` when no location is known.
fn index_cache_directory(
    configured: Option<OsString>,
    xdg_cache_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<Option<PathBuf>> {
    if let Some(configured) = configured {
        let directory = PathBuf::from(configured);
        if !directory.is_absolute() {
            bail!("MAVEN_MCP_CACHE_DIR must be an absolute path");
        }
        return Ok(Some(directory));
    }
    let base = xdg_cache_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| PathBuf::from(home).join(".cache")));
    Ok(base.map(|base| base.join("maven-mcp/index")))
}

fn maven_execution_from_env(use_jenv: bool) -> Result<MavenExecutionConfig> {
    let timeout_seconds = positive_env("MAVEN_TIMEOUT_SECONDS", DEFAULT_MAVEN_TIMEOUT_SECONDS)?;
    let timeout_seconds =
        u64::try_from(timeout_seconds).context("MAVEN_TIMEOUT_SECONDS is too large")?;
    Ok(MavenExecutionConfig {
        trusted_project_directories: trusted_project_directories_from_env()?,
        maven_executable: env::var_os("MAVEN_EXECUTABLE")
            .map(parse_maven_executable)
            .transpose()?,
        execution_repository: env::var_os("MAVEN_EXECUTION_REPO_PATH")
            .map(parse_execution_repository)
            .transpose()?,
        timeout: Duration::from_secs(timeout_seconds),
        max_output_bytes: positive_env("MAX_MAVEN_OUTPUT_BYTES", DEFAULT_MAX_MAVEN_OUTPUT_BYTES)?,
        max_results: positive_env("MAX_RESULTS", DEFAULT_MAX_RESULTS)?,
        network_enabled: boolean_env("MAVEN_EXECUTION_NETWORK")?,
        allow_arbitrary_execution: boolean_env("MAVEN_ALLOW_ARBITRARY_EXECUTION")?,
        java_environment: java_environment_from_env(use_jenv)?,
        child_environment: parse_child_environment(
            env::var_os("MAVEN_MCP_CHILD_ENVIRONMENT").as_deref(),
            env::var_os("MAVEN_CHILD_ENVIRONMENT_ALLOWLIST").as_deref(),
        )?,
    })
}

/// `MAVEN_EXECUTABLE`, which must be an absolute path of an executable file. The configured
/// spelling is kept, so a symbolic link is followed again when a project is discovered.
fn parse_maven_executable(value: OsString) -> Result<PathBuf> {
    const FIX: &str = "set it to the absolute path of the mvn binary, or unset it";
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        bail!("MAVEN_EXECUTABLE must be an absolute path; {FIX}");
    }
    let metadata = path
        .metadata()
        .with_context(|| format!("MAVEN_EXECUTABLE must name an existing file; {FIX}"))?;
    if !metadata.is_file() {
        bail!("MAVEN_EXECUTABLE must name a file; {FIX}");
    }
    access(&path, AccessFlags::X_OK).with_context(
        || "MAVEN_EXECUTABLE is not executable; run `chmod +x` on that file, or unset it",
    )?;
    Ok(path)
}

/// `MAVEN_EXECUTION_REPO_PATH`, which must be an absolute path of a writable directory. The
/// check creates nothing, because the server never writes the Maven repository itself.
fn parse_execution_repository(value: OsString) -> Result<PathBuf> {
    const FIX: &str = "create the directory, or unset the variable";
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        bail!("MAVEN_EXECUTION_REPO_PATH must be an absolute path; {FIX}");
    }
    let metadata = path.metadata().with_context(|| {
        format!("MAVEN_EXECUTION_REPO_PATH must name an existing directory; {FIX}")
    })?;
    if !metadata.is_dir() {
        bail!("MAVEN_EXECUTION_REPO_PATH must name a directory; {FIX}");
    }
    access(&path, AccessFlags::W_OK | AccessFlags::X_OK).with_context(
        || "MAVEN_EXECUTION_REPO_PATH must be a writable directory; correct its permissions, or unset the variable",
    )?;
    Ok(path)
}

/// The mode of `MAVEN_MCP_CHILD_ENVIRONMENT` with the `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST`
/// entries. The allowlist is validated also when `inherit` makes it irrelevant.
fn parse_child_environment(
    mode: Option<&std::ffi::OsStr>,
    allowlist: Option<&std::ffi::OsStr>,
) -> Result<ChildEnvironment> {
    let additional = allowlist
        .map(parse_child_environment_allowlist)
        .transpose()?
        .unwrap_or_default();
    let Some(mode) = mode else {
        return Ok(ChildEnvironment::Allowlist(additional));
    };
    match mode.to_str() {
        Some(mode) if mode.eq_ignore_ascii_case("allowlist") => {
            Ok(ChildEnvironment::Allowlist(additional))
        }
        Some(mode) if mode.eq_ignore_ascii_case("inherit") => Ok(ChildEnvironment::Inherit),
        _ => bail!("MAVEN_MCP_CHILD_ENVIRONMENT must be allowlist or inherit"),
    }
}

/// Comma-separated variable names or `NAME*` prefixes. The error never quotes the value, which
/// could be a secret pasted into the wrong variable.
fn parse_child_environment_allowlist(value: &std::ffi::OsStr) -> Result<Vec<String>> {
    let invalid = "MAVEN_CHILD_ENVIRONMENT_ALLOWLIST must be comma-separated variable names or NAME* prefixes of ASCII letters, digits and underscores";
    let value = value.to_str().context(invalid)?;
    value
        .split(',')
        .map(|entry| {
            let entry = entry.trim();
            let name = entry.strip_suffix('*').unwrap_or(entry);
            let valid = name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
            if !valid {
                bail!(invalid);
            }
            Ok(entry.to_owned())
        })
        .collect()
}

fn java_environment_from_env(use_jenv: bool) -> Result<JavaEnvironment> {
    if !use_jenv {
        return Ok(JavaEnvironment::Inherit);
    }
    let root = env::var_os("JENV_ROOT")
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".jenv").into()))
        .map(PathBuf::from)
        .context("--jenv requires JENV_ROOT or HOME")?;
    if !root.is_absolute() {
        bail!("JENV_ROOT must be an absolute path when --jenv is enabled");
    }
    Ok(JavaEnvironment::Jenv { root })
}

fn trusted_project_directories_from_env() -> Result<Vec<PathBuf>> {
    let Some(value) = env::var_os("MAVEN_TRUSTED_PROJECT_DIRECTORIES") else {
        return Ok(Vec::new());
    };
    parse_trusted_project_directories(value)
}

fn parse_trusted_project_directories(value: OsString) -> Result<Vec<PathBuf>> {
    let mut directories = env::split_paths(&value)
        .map(|path| canonicalize_absolute_directory(&path))
        .collect::<Result<Vec<_>>>()?;
    if directories.is_empty() {
        bail!("MAVEN_TRUSTED_PROJECT_DIRECTORIES must contain at least one directory");
    }
    directories.sort();
    directories.dedup();
    Ok(directories)
}

fn canonicalize_absolute_directory(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("MAVEN_TRUSTED_PROJECT_DIRECTORIES entries must be absolute paths");
    }
    let canonical = path
        .canonicalize()
        .with_context(|| "MAVEN_TRUSTED_PROJECT_DIRECTORIES contains an unreadable directory")?;
    if !canonical.is_dir() {
        bail!("MAVEN_TRUSTED_PROJECT_DIRECTORIES entries must be directories");
    }
    Ok(canonical)
}

fn boolean_env(name: &str) -> Result<bool> {
    boolean_env_or(name, false)
}

fn boolean_env_or(name: &str, default: bool) -> Result<bool> {
    parse_boolean(name, env::var_os(name).as_deref(), default)
}

/// `default` when the variable is unset, otherwise its value, which must be a boolean.
fn parse_boolean(name: &str, value: Option<&std::ffi::OsStr>, default: bool) -> Result<bool> {
    let Some(value) = value else {
        return Ok(default);
    };
    match value.to_str() {
        Some(value) if value.eq_ignore_ascii_case("true") || value == "1" => Ok(true),
        Some(value) if value.eq_ignore_ascii_case("false") || value == "0" => Ok(false),
        _ => bail!("{name} must be true, false, 1, or 0"),
    }
}

fn positive_env(name: &str, default: usize) -> Result<usize> {
    parse_positive(name, env::var_os(name).as_deref(), default)
}

/// `default` when the variable is unset, otherwise its value, which must be a positive integer.
fn parse_positive(name: &str, value: Option<&std::ffi::OsStr>, default: usize) -> Result<usize> {
    let Some(value) = value else {
        return Ok(default);
    };
    let parsed = value
        .to_string_lossy()
        .parse::<usize>()
        .with_context(|| format!("{name} must be a positive integer"))?;
    if parsed == 0 {
        bail!("{name} must be greater than zero");
    }
    Ok(parsed)
}

#[cfg(test)]
#[path = "../tests/unit/config.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/config_resource_limit_tests.rs"]
mod resource_limit_tests;
