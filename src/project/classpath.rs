//! The classpath of the project or of one reactor module.

use std::{ffi::OsString, path::PathBuf, time::Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    ClasspathFiles, ClasspathOutput, MavenBuildResult, MavenRunResult, MavenRunStatus, MavenRunner,
    ProjectOutput, executed_modules, run_trace::MavenOperation, strip_ansi,
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Which classpath to resolve: build (compile) or test")]
pub enum ClasspathKind {
    Build,
    Test,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MavenClasspathResult {
    pub artifacts: Vec<String>,
    #[schemars(
        description = "The classpath may be partial (Maven output was truncated or missing, or an entry is not a Maven-repository coordinate, such as a reactor output)"
    )]
    pub incomplete: bool,
    pub build: MavenBuildResult,
}

#[derive(Debug, Clone)]
pub struct MavenClasspathPaths {
    pub artifacts: Vec<String>,
    pub paths: Vec<PathBuf>,
    pub incomplete: bool,
    /// Set when the classpath file list itself is unreliable (truncated stdout, a missing
    /// classpath marker, or a relative entry), unlike `incomplete`, which also reports
    /// entries that are not Maven-repository coordinates, such as reactor outputs.
    pub paths_incomplete: bool,
    pub build: MavenBuildResult,
}

impl MavenRunner {
    pub async fn build_classpath(
        &self,
        module: Option<&str>,
        kind: ClasspathKind,
    ) -> MavenClasspathResult {
        let result = self.build_classpath_paths(module, kind).await;
        MavenClasspathResult {
            artifacts: result.artifacts,
            incomplete: result.incomplete,
            build: result.build,
        }
    }

    pub async fn build_classpath_paths(
        &self,
        module: Option<&str>,
        kind: ClasspathKind,
    ) -> MavenClasspathPaths {
        let started = Instant::now();
        let refused = |error: String| MavenClasspathPaths {
            artifacts: Vec::new(),
            paths: Vec::new(),
            incomplete: false,
            paths_incomplete: false,
            build: self.failed(started, error),
        };
        let mut arguments = match self.base_arguments(module, false) {
            Ok(arguments) => arguments,
            Err(error) => return refused(error.to_string()),
        };
        arguments.push(OsString::from("dependency:build-classpath"));
        arguments.push(OsString::from(match kind {
            ClasspathKind::Build => "-DincludeScope=compile",
            ClasspathKind::Test => "-DincludeScope=test",
        }));
        arguments.push(OsString::from("-Dmdep.outputAbsoluteArtifactFilename=true"));
        let (_permit, wait) = match self.acquire_permit(MavenOperation::Classpath).await {
            Ok(acquired) => acquired,
            Err(error) => return refused(error.to_string()),
        };
        // The project is only written after the permit wait, which it may have changed in.
        // Without a usable output directory the classpath is read from stdout.
        let output = ClasspathOutput::prepare(self).ok();
        arguments.extend(output.as_ref().map(ClasspathOutput::argument));
        let executed = self
            .execute_permitted(
                MavenOperation::Classpath,
                arguments,
                Instant::now(),
                wait,
                output.as_ref().map(|output| output as &dyn ProjectOutput),
                &mut |_| {},
            )
            .await;
        let run = executed.result;
        // A run that ended in `runner_error` has no output of its own to read.
        let files = match &output {
            Some(output) if run.status != MavenRunStatus::RunnerError => output.read(),
            _ => ClasspathFiles::default(),
        };
        drop(output);
        self.classpath_of_run(run, &executed.raw_stdout, &files)
    }

    /// The classpath of the files that the run wrote. A dependency plugin that ignores the
    /// output file property writes none and prints every classpath to stdout instead.
    fn classpath_of_run(
        &self,
        run: MavenRunResult,
        raw_stdout: &str,
        files: &ClasspathFiles,
    ) -> MavenClasspathPaths {
        let stdout = strip_ansi(&run.stdout);
        let redacted: Vec<String>;
        // `raw` holds the paths to index, `shown` the same lines as the result may name them.
        let (raw, shown, missing) = if files.count == 0 && !files.unreadable {
            let (raw, missing) = classpath_lines(raw_stdout);
            (raw, classpath_lines(&stdout).0, missing)
        } else {
            let raw: Vec<&str> = files
                .contents
                .iter()
                .map(|content| content.trim())
                .collect();
            redacted = raw.iter().map(|line| self.redacted(line)).collect();
            // A log without goal lines, such as with `-q`, cannot show that a file is missing.
            let executed = executed_modules(raw_stdout);
            let missing = files.unreadable || executed == 0 || files.count < executed;
            (raw, redacted.iter().map(String::as_str).collect(), missing)
        };
        let (artifacts, not_coordinates) = parse_classpath(&shown);
        let (paths, relative) = parse_classpath_paths(&raw);
        let paths_incomplete = run.stdout_truncated || missing || relative;
        MavenClasspathPaths {
            artifacts,
            paths,
            incomplete: paths_incomplete || not_coordinates,
            paths_incomplete,
            build: MavenBuildResult::from_run(run),
        }
    }
}

/// The coordinates of the classpath `lines`; whether an entry is no repository artifact.
fn parse_classpath(lines: &[&str]) -> (Vec<String>, bool) {
    let mut incomplete = false;
    let mut artifacts = lines
        .iter()
        .flat_map(|classpath| classpath.split(':'))
        .filter(|item| !item.is_empty())
        .filter_map(|item| match coordinate_from_repository_path(item) {
            Some(coordinate) => Some(coordinate),
            None => {
                incomplete = true;
                None
            }
        })
        .collect::<Vec<_>>();
    artifacts.sort();
    artifacts.dedup();
    (artifacts, incomplete)
}

/// The files of the classpath `lines`; whether an entry is a relative path.
fn parse_classpath_paths(lines: &[&str]) -> (Vec<PathBuf>, bool) {
    let mut incomplete = false;
    let mut paths = lines
        .iter()
        .flat_map(|classpath| classpath.split(':'))
        .filter(|item| !item.is_empty())
        .filter_map(|item| {
            let path = PathBuf::from(item);
            if path.is_absolute() {
                Some(path)
            } else {
                incomplete = true;
                None
            }
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    (paths, incomplete)
}

fn classpath_lines(output: &str) -> (Vec<&str>, bool) {
    let mut lines = output.lines();
    let mut classpaths = Vec::new();
    let mut found_marker = false;
    let mut incomplete = false;
    while let Some(line) = lines.next() {
        if !line.contains("Dependencies classpath:") {
            continue;
        }
        found_marker = true;
        match lines.next() {
            Some(classpath) => classpaths.push(classpath.trim()),
            None => incomplete = true,
        }
    }
    (classpaths, incomplete || !found_marker)
}

fn coordinate_from_repository_path(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    let relative = normalized.strip_prefix("<MAVEN_REPOSITORY>/").or_else(|| {
        normalized
            .rsplit_once("/repository/")
            .map(|(_, value)| value)
    })?;
    let parts = relative.split('/').collect::<Vec<_>>();
    if parts.len() < 4 {
        return None;
    }
    let file_name = parts.last()?.strip_suffix(".jar")?;
    let version = parts[parts.len() - 2];
    let artifact = parts[parts.len() - 3];
    let group = parts[..parts.len() - 3].join(".");
    let prefix = format!("{artifact}-{version}");
    let suffix = file_name.strip_prefix(&prefix)?;
    let classifier = suffix.strip_prefix('-').filter(|value| !value.is_empty());
    Some(classifier.map_or_else(
        || format!("{group}:{artifact}:{version}"),
        |classifier| format!("{group}:{artifact}:{version}:{classifier}"),
    ))
}
