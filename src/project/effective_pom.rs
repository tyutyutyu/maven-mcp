//! The effective POM: its Maven run, its output file and its parsing.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    MavenBuildResult, MavenRunStatus, MavenRunner, ProjectOutput, run_trace::MavenOperation,
};
use crate::redaction::redact_properties;

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct EffectiveCoordinate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct EffectiveDependency {
    pub group_id: String,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    pub exclusions: Vec<EffectiveExclusion>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct EffectiveExclusion {
    pub group_id: String,
    pub artifact_id: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct EffectivePlugin {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct EffectiveProject {
    pub coordinate: EffectiveCoordinate,
    pub packaging: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<EffectiveCoordinate>,
    pub properties: BTreeMap<String, String>,
    pub dependencies: Vec<EffectiveDependency>,
    pub dependency_management: Vec<EffectiveDependency>,
    pub plugins: Vec<EffectivePlugin>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Diagnostic result state: available, missing (Maven wrote no effective POM) or invalid (the effective POM or Maven run was unusable)"
)]
pub enum DiagnosticStatus {
    Available,
    Missing,
    Invalid,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct EffectivePomResult {
    #[schemars(description = "Whether the effective POM could be produced and parsed")]
    pub status: DiagnosticStatus,
    pub projects: Vec<EffectiveProject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub build: MavenBuildResult,
}

/// Created and dropped while the global Maven permit is held. The output is only written, read
/// or deleted while it is still inside the project: a directory may be replaced meanwhile.
struct EffectivePomOutput<'a> {
    runner: &'a MavenRunner,
    path: PathBuf,
}

impl<'a> EffectivePomOutput<'a> {
    /// Creates the output directory and removes the output of a previous run.
    fn prepare(runner: &'a MavenRunner) -> Result<Self> {
        let directory = runner.maven_output_directory("effective POM")?;
        let path = directory.join("effective-pom.xml");
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("cannot clear previous effective POM output"),
        }
        Ok(Self { runner, path })
    }
}

impl ProjectOutput for EffectivePomOutput<'_> {
    /// Fails unless the project root is unchanged, the output directory still resolves to
    /// itself inside it and the output is not a symlink.
    fn require_contained(&self) -> Result<()> {
        self.runner.require_unchanged_root()?;
        let unmoved = self.path.parent().is_some_and(|directory| {
            directory
                .canonicalize()
                .is_ok_and(|current| current == directory)
        });
        if !unmoved || self.path.is_symlink() {
            bail!("effective POM output escaped project root");
        }
        Ok(())
    }
}

impl Drop for EffectivePomOutput<'_> {
    fn drop(&mut self) {
        if self.require_contained().is_ok() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl MavenRunner {
    pub async fn effective_pom(&self, module: Option<&str>) -> EffectivePomResult {
        let started = Instant::now();
        let refused = |error: String| {
            let build = self.failed(started, &error);
            effective_pom_without_projects(DiagnosticStatus::Invalid, Some(error), build)
        };
        let (_permit, wait) = match self.acquire_permit(MavenOperation::EffectivePom).await {
            Ok(acquired) => acquired,
            Err(error) => return refused(error.to_string()),
        };
        let mut arguments = match self.base_arguments(module, false) {
            Ok(arguments) => arguments,
            Err(error) => return refused(error.to_string()),
        };
        // The project is only written after the permit wait, which it may have changed in.
        let output = match EffectivePomOutput::prepare(self) {
            Ok(output) => output,
            Err(error) => return refused(self.redacted(&error.to_string())),
        };
        arguments.push(OsString::from("help:effective-pom"));
        arguments.push(OsString::from(format!(
            "-Doutput={}",
            output.path.display()
        )));
        let build = MavenBuildResult::from_run(
            self.execute_permitted(
                MavenOperation::EffectivePom,
                arguments,
                Instant::now(),
                wait,
                Some(&output),
                &mut |_| {},
            )
            .await
            .result,
        );
        self.effective_pom_of_run(&output, build)
    }

    fn effective_pom_of_run(
        &self,
        output: &EffectivePomOutput<'_>,
        build: MavenBuildResult,
    ) -> EffectivePomResult {
        // A run that ended in `runner_error` has no output of its own to read.
        let ran = !matches!(build.run.status, MavenRunStatus::RunnerError);
        if ran && let Err(error) = output.require_contained() {
            let error = self.redacted(&error.to_string());
            return effective_pom_without_projects(DiagnosticStatus::Invalid, Some(error), build);
        }
        if !ran || !output.path.exists() {
            return effective_pom_without_projects(DiagnosticStatus::Missing, None, build);
        }
        match parse_effective_pom(&output.path) {
            Ok(projects) => EffectivePomResult {
                status: DiagnosticStatus::Available,
                projects,
                error: None,
                build,
            },
            Err(error) => {
                let error = self.redacted(&error.to_string());
                effective_pom_without_projects(DiagnosticStatus::Invalid, Some(error), build)
            }
        }
    }
}

fn effective_pom_without_projects(
    status: DiagnosticStatus,
    error: Option<String>,
    build: MavenBuildResult,
) -> EffectivePomResult {
    EffectivePomResult {
        status,
        projects: Vec::new(),
        error,
        build,
    }
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveProjects {
    #[serde(rename = "project", default)]
    projects: Vec<RawEffectiveProject>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveProject {
    group_id: Option<String>,
    #[serde(default)]
    artifact_id: String,
    version: Option<String>,
    packaging: Option<String>,
    parent: Option<RawEffectiveParent>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
    #[serde(default)]
    dependencies: RawEffectiveDependencies,
    #[serde(default)]
    dependency_management: RawEffectiveDependencyManagement,
    #[serde(default)]
    build: RawEffectiveBuild,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveParent {
    group_id: Option<String>,
    artifact_id: String,
    version: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveDependencies {
    #[serde(rename = "dependency", default)]
    dependencies: Vec<RawEffectiveDependency>,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveDependencyManagement {
    #[serde(default)]
    dependencies: RawEffectiveDependencies,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveDependency {
    group_id: String,
    artifact_id: String,
    version: Option<String>,
    scope: Option<String>,
    #[serde(rename = "type")]
    dependency_type: Option<String>,
    classifier: Option<String>,
    #[serde(default)]
    exclusions: RawEffectiveExclusions,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveExclusions {
    #[serde(rename = "exclusion", default)]
    exclusions: Vec<RawEffectiveExclusion>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectiveExclusion {
    group_id: String,
    artifact_id: String,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectiveBuild {
    #[serde(default)]
    plugins: RawEffectivePlugins,
}

#[derive(Debug, Deserialize, Default)]
struct RawEffectivePlugins {
    #[serde(rename = "plugin", default)]
    plugins: Vec<RawEffectivePlugin>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEffectivePlugin {
    group_id: Option<String>,
    artifact_id: String,
    version: Option<String>,
}

fn effective_pom_root(xml: &str) -> Result<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut root = None;
    let mut depth = 0usize;
    loop {
        let event = reader.read_event()?;
        let empty = matches!(&event, Event::Empty(_));
        match event {
            Event::Start(element) | Event::Empty(element) => {
                if depth == 0 {
                    if root.is_some() {
                        bail!("effective POM contains multiple root elements");
                    }
                    root = Some(element.local_name().into_inner().to_owned());
                }
                if !empty {
                    depth += 1;
                }
            }
            Event::End(_) => {
                depth = depth
                    .checked_sub(1)
                    .context("unexpected effective POM end tag")?;
            }
            Event::Text(text) if depth == 0 => {
                if !text
                    .as_ref()
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
                {
                    bail!("effective POM contains text outside the root element");
                }
            }
            Event::CData(_) | Event::GeneralRef(_) if depth == 0 => {
                bail!("effective POM contains content outside the root element");
            }
            Event::Eof => {
                if depth != 0 {
                    bail!("effective POM contains unclosed elements");
                }
                return root.context("effective POM contains no root element");
            }
            _ => {}
        }
    }
}

pub(super) fn parse_effective_pom(path: &Path) -> Result<Vec<EffectiveProject>> {
    let xml = crate::config::read_bounded_xml(path)?;
    let raw_projects = match effective_pom_root(&xml)?.as_str() {
        "projects" => quick_xml::de::from_str::<RawEffectiveProjects>(&xml)?.projects,
        "project" => vec![quick_xml::de::from_str::<RawEffectiveProject>(&xml)?],
        other => bail!(
            "unexpected effective POM root element `{}`; expected `project` or `projects`",
            other
        ),
    };
    if raw_projects
        .iter()
        .any(|project| project.artifact_id.trim().is_empty())
    {
        bail!("effective POM project has an empty artifactId");
    }
    let mut projects = raw_projects
        .into_iter()
        .map(effective_project)
        .collect::<Vec<_>>();
    projects.sort_by(|left, right| {
        (
            &left.coordinate.group_id,
            &left.coordinate.artifact_id,
            &left.coordinate.version,
        )
            .cmp(&(
                &right.coordinate.group_id,
                &right.coordinate.artifact_id,
                &right.coordinate.version,
            ))
    });
    Ok(projects)
}

fn effective_project(raw: RawEffectiveProject) -> EffectiveProject {
    let mut plugins = raw
        .build
        .plugins
        .plugins
        .into_iter()
        .map(|plugin| EffectivePlugin {
            group_id: plugin.group_id,
            artifact_id: plugin.artifact_id,
            version: plugin.version,
        })
        .collect::<Vec<_>>();
    plugins.sort();
    EffectiveProject {
        coordinate: EffectiveCoordinate {
            group_id: raw.group_id,
            artifact_id: raw.artifact_id,
            version: raw.version,
        },
        packaging: raw.packaging.unwrap_or_else(|| "jar".to_owned()),
        parent: raw.parent.map(|parent| EffectiveCoordinate {
            group_id: parent.group_id,
            artifact_id: parent.artifact_id,
            version: parent.version,
        }),
        properties: redact_properties(raw.properties),
        dependencies: effective_dependencies(raw.dependencies),
        dependency_management: effective_dependencies(raw.dependency_management.dependencies),
        plugins,
    }
}

fn effective_dependencies(raw: RawEffectiveDependencies) -> Vec<EffectiveDependency> {
    let mut dependencies = raw
        .dependencies
        .into_iter()
        .map(effective_dependency)
        .collect::<Vec<_>>();
    dependencies.sort();
    dependencies
}

fn effective_dependency(dependency: RawEffectiveDependency) -> EffectiveDependency {
    let mut exclusions = dependency
        .exclusions
        .exclusions
        .into_iter()
        .map(|exclusion| EffectiveExclusion {
            group_id: exclusion.group_id,
            artifact_id: exclusion.artifact_id,
        })
        .collect::<Vec<_>>();
    exclusions.sort();
    EffectiveDependency {
        group_id: dependency.group_id,
        artifact_id: dependency.artifact_id,
        version: dependency.version,
        scope: dependency.scope,
        r#type: dependency.dependency_type,
        classifier: dependency.classifier,
        exclusions,
    }
}
