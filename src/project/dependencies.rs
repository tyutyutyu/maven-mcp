//! The dependency tree and the explanation of dependency resolution.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    time::Instant,
};

use anyhow::{Result, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    MavenBuildOutcome, MavenBuildResult, MavenProject, MavenRunner, run_trace::MavenOperation,
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Maven dependency scope")]
pub enum DependencyScope {
    Compile,
    Provided,
    Runtime,
    Test,
    System,
}

impl DependencyScope {
    fn argument(self) -> &'static str {
        match self {
            Self::Compile => "compile",
            Self::Provided => "provided",
            Self::Runtime => "runtime",
            Self::Test => "test",
            Self::System => "system",
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyNode {
    pub depth: usize,
    pub coordinate: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyTreeResult {
    pub dependencies: Vec<DependencyNode>,
    #[schemars(
        description = "The dependency list may be partial because Maven stdout was truncated (MAX_MAVEN_OUTPUT_BYTES); an empty or short list does not prove absence"
    )]
    pub incomplete: bool,
    pub build: MavenBuildResult,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Resolution result state: available, empty (no matching dependency), incomplete (partial result), resolution_failed (Maven did not resolve the dependencies, see build.outcome) or invalid (output could not be parsed)"
)]
pub enum DependencyResolutionStatus {
    Available,
    Empty,
    Incomplete,
    ResolutionFailed,
    Invalid,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "How Maven treated one dependency path: selected, conflict_omitted (another version won), duplicate_omitted or excluded"
)]
pub enum DependencyPathStatus {
    Selected,
    ConflictOmitted,
    DuplicateOmitted,
    Excluded,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Why Maven selected a version: direct_declaration, nearest_definition, dependency_management or only_candidate"
)]
pub enum DependencySelectionReason {
    DirectDeclaration,
    NearestDefinition,
    DependencyManagement,
    OnlyCandidate,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyPathNode {
    pub coordinate: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyResolutionPath {
    pub module: String,
    pub nodes: Vec<DependencyPathNode>,
    pub requested_version: String,
    pub status: DependencyPathStatus,
    pub annotations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyResolutionExplanation {
    pub artifact: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_version: Option<String>,
    pub requested_versions: Vec<String>,
    pub selection_reasons: Vec<DependencySelectionReason>,
    pub paths: Vec<DependencyResolutionPath>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DependencyResolutionResult {
    #[schemars(description = "Resolution state of the explanation request")]
    pub status: DependencyResolutionStatus,
    pub explanations: Vec<DependencyResolutionExplanation>,
    #[schemars(
        description = "The explanations may be partial (Maven output was truncated or malformed or the result limit was reached); an empty result does not prove absence"
    )]
    pub incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub build: MavenBuildResult,
}

impl MavenRunner {
    pub async fn dependency_tree(
        &self,
        module: Option<&str>,
        scope: Option<DependencyScope>,
        coordinate_filter: Option<&str>,
    ) -> DependencyTreeResult {
        let started = Instant::now();
        let mut arguments = match self.dependency_tree_arguments(module, coordinate_filter) {
            Ok(arguments) => arguments,
            Err(error) => {
                return DependencyTreeResult {
                    dependencies: Vec::new(),
                    incomplete: false,
                    build: self.failed(started, error),
                };
            }
        };
        if let Some(scope) = scope {
            arguments.push(OsString::from(format!("-Dscope={}", scope.argument())));
        }
        if let Some(filter) = coordinate_filter {
            arguments.push(OsString::from(format!("-Dincludes={filter}")));
        }
        let executed = self
            .execute_with_raw_stdout(MavenOperation::DependencyTree, arguments)
            .await;
        let run = executed.result;
        let incomplete = run.stdout_truncated;
        let dependencies = parse_dependency_tree(&executed.raw_stdout);
        DependencyTreeResult {
            dependencies,
            incomplete,
            build: MavenBuildResult::from_run(run),
        }
    }

    pub async fn explain_dependency_resolution(
        &self,
        module: Option<&str>,
        scope: Option<DependencyScope>,
        coordinate_filter: Option<&str>,
    ) -> DependencyResolutionResult {
        let started = Instant::now();
        let mut arguments = match self.dependency_tree_arguments(module, coordinate_filter) {
            Ok(arguments) => arguments,
            Err(error) => {
                let build = self.failed(started, &error);
                return unstarted_dependency_resolution(build, self.redacted(&error.to_string()));
            }
        };
        arguments.push(OsString::from("-Dverbose"));
        if let Some(scope) = scope {
            arguments.push(OsString::from(format!("-Dscope={}", scope.argument())));
        }

        let executed = self
            .execute_with_raw_stdout(MavenOperation::DependencyResolution, arguments)
            .await;
        let run = executed.result;
        let output_truncated = run.stdout_truncated;
        let build = MavenBuildResult::from_run(run);
        if build.outcome != MavenBuildOutcome::Success {
            return DependencyResolutionResult {
                status: DependencyResolutionStatus::ResolutionFailed,
                explanations: Vec::new(),
                incomplete: output_truncated,
                error: None,
                build,
            };
        }
        let parsed = parse_dependency_resolution(&executed.raw_stdout, &self.project);
        let mut explanations = parsed.explanations;
        if let Some(filter) = coordinate_filter {
            explanations.retain(|explanation| coordinate_matches(filter, explanation));
        }
        let result_limit_reached = explanations.len() > self.max_results;
        explanations.truncate(self.max_results);
        let incomplete = output_truncated || result_limit_reached;
        let status = if parsed.malformed {
            DependencyResolutionStatus::Invalid
        } else if incomplete {
            DependencyResolutionStatus::Incomplete
        } else if explanations.is_empty() {
            DependencyResolutionStatus::Empty
        } else {
            DependencyResolutionStatus::Available
        };
        DependencyResolutionResult {
            status,
            explanations,
            incomplete: incomplete || parsed.malformed,
            error: parsed
                .malformed
                .then(|| "Maven dependency tree contained malformed dependency entries".to_owned()),
            build,
        }
    }

    /// The arguments of a `dependency:tree` run, after the coordinate filter was validated.
    fn dependency_tree_arguments(
        &self,
        module: Option<&str>,
        coordinate_filter: Option<&str>,
    ) -> Result<Vec<OsString>> {
        if let Some(filter) = coordinate_filter {
            validate_coordinate_filter(filter)?;
        }
        let mut arguments = self.base_arguments(module, false)?;
        arguments.push(OsString::from("dependency:tree"));
        arguments.push(OsString::from("-DoutputType=text"));
        Ok(arguments)
    }
}

pub(crate) fn validate_coordinate_filter(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 512
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-' | ':' | '*')
        })
    {
        bail!("coordinate_filter contains unsupported characters");
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct ParsedDependencyResolution {
    pub(super) explanations: Vec<DependencyResolutionExplanation>,
    pub(super) malformed: bool,
}

#[derive(Debug)]
struct ParsedDependencyCoordinate {
    identity: String,
    coordinate: String,
    version: String,
}

#[derive(Debug)]
struct ParsedDependencyLine {
    depth: usize,
    coordinate: ParsedDependencyCoordinate,
    status: DependencyPathStatus,
    annotations: Vec<String>,
    requested_version: String,
}

#[derive(Default)]
struct DependencyExplanationBuilder {
    selected_version: Option<String>,
    requested_versions: BTreeSet<String>,
    selection_reasons: BTreeSet<DependencySelectionReason>,
    paths: Vec<DependencyResolutionPath>,
}

/// The result of a request that ends before its Maven run, such as for an unknown module.
fn unstarted_dependency_resolution(
    build: MavenBuildResult,
    error: String,
) -> DependencyResolutionResult {
    DependencyResolutionResult {
        status: DependencyResolutionStatus::ResolutionFailed,
        explanations: Vec::new(),
        incomplete: false,
        error: Some(error),
        build,
    }
}

pub(super) fn parse_dependency_resolution(
    output: &str,
    project: &MavenProject,
) -> ParsedDependencyResolution {
    let mut builders = BTreeMap::<String, DependencyExplanationBuilder>::new();
    let mut path_stack = Vec::<String>::new();
    let mut module = ".".to_owned();
    let mut malformed = false;

    for raw_line in output.lines() {
        let line = maven_log_message(raw_line);
        if let Some(artifact_id) = plugin_module_artifact(line) {
            module = module_selector(project, artifact_id);
            path_stack.clear();
            continue;
        }
        let marker = line.find("+- ").or_else(|| line.find("\\- "));
        let Some(marker_index) = marker else {
            if let Some(root) = parse_root_coordinate(line) {
                module = module_selector(project, root.0);
                path_stack.clear();
                path_stack.push(root.1);
            }
            continue;
        };
        let Some(parsed) = parse_dependency_line(line, marker_index) else {
            malformed = true;
            continue;
        };
        record_dependency(&mut builders, &mut path_stack, &module, parsed);
    }

    let explanations = builders
        .into_iter()
        .map(|(artifact, builder)| explanation(artifact, builder))
        .collect();
    ParsedDependencyResolution {
        explanations,
        malformed,
    }
}

/// Adds one line of the dependency tree below the lines that `path_stack` holds.
fn record_dependency(
    builders: &mut BTreeMap<String, DependencyExplanationBuilder>,
    path_stack: &mut Vec<String>,
    module: &str,
    parsed: ParsedDependencyLine,
) {
    let parent_count = parsed.depth.min(path_stack.len());
    path_stack.truncate(parent_count);
    let mut nodes = path_stack
        .iter()
        .cloned()
        .map(|coordinate| DependencyPathNode { coordinate })
        .collect::<Vec<_>>();
    nodes.push(DependencyPathNode {
        coordinate: parsed.coordinate.coordinate.clone(),
    });
    path_stack.push(parsed.coordinate.coordinate.clone());

    let builder = builders
        .entry(parsed.coordinate.identity.clone())
        .or_default();
    builder
        .requested_versions
        .insert(parsed.requested_version.clone());
    if parsed.status == DependencyPathStatus::Selected {
        builder.selected_version = Some(parsed.coordinate.version.clone());
        if parsed.depth == 1 {
            builder
                .selection_reasons
                .insert(DependencySelectionReason::DirectDeclaration);
        }
    }
    if parsed
        .annotations
        .iter()
        .any(|annotation| annotation.to_ascii_lowercase().contains("managed"))
    {
        builder
            .selection_reasons
            .insert(DependencySelectionReason::DependencyManagement);
    }
    builder.paths.push(DependencyResolutionPath {
        module: module.to_owned(),
        nodes,
        requested_version: parsed.requested_version,
        status: parsed.status,
        annotations: parsed.annotations,
    });
}

fn explanation(
    artifact: String,
    mut builder: DependencyExplanationBuilder,
) -> DependencyResolutionExplanation {
    add_mediation_reason(&mut builder);
    DependencyResolutionExplanation {
        artifact,
        selected_version: builder.selected_version,
        requested_versions: builder.requested_versions.into_iter().collect(),
        selection_reasons: builder.selection_reasons.into_iter().collect(),
        paths: builder.paths,
    }
}

fn add_mediation_reason(builder: &mut DependencyExplanationBuilder) {
    let has_conflict = builder
        .paths
        .iter()
        .any(|path| path.status == DependencyPathStatus::ConflictOmitted);
    if has_conflict {
        if !builder
            .selection_reasons
            .contains(&DependencySelectionReason::DirectDeclaration)
        {
            builder
                .selection_reasons
                .insert(DependencySelectionReason::NearestDefinition);
        }
    } else if builder.requested_versions.len() == 1 {
        builder
            .selection_reasons
            .insert(DependencySelectionReason::OnlyCandidate);
    }
}

pub(super) fn maven_log_message(line: &str) -> &str {
    let line = line.trim_start().trim_end();
    for level in ["[INFO]", "[WARNING]", "[WARN]", "[ERROR]"] {
        if let Some(message) = line.strip_prefix(level) {
            return message.strip_prefix(' ').unwrap_or(message).trim_end();
        }
    }
    line
}

fn plugin_module_artifact(line: &str) -> Option<&str> {
    let (_, remainder) = line.split_once(" @ ")?;
    let artifact = remainder.trim_end_matches('-').trim();
    (!artifact.is_empty()).then_some(artifact)
}

fn module_selector(project: &MavenProject, artifact_id: &str) -> String {
    project
        .modules
        .iter()
        .filter(|module| module.artifact_id == artifact_id)
        // A module that needs no profile wins over a profile's variant of it.
        .min_by_key(|module| module.profile.is_some())
        .map_or_else(|| ".".to_owned(), |module| module.selector.clone())
}

fn parse_root_coordinate(line: &str) -> Option<(&str, String)> {
    if line.contains(char::is_whitespace) || line.starts_with('(') {
        return None;
    }
    let parts = line.split(':').collect::<Vec<_>>();
    if !(4..=5).contains(&parts.len()) || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    Some((parts[1], normalize_coordinate(&parts)?))
}

fn parse_dependency_line(line: &str, marker_index: usize) -> Option<ParsedDependencyLine> {
    let depth = marker_index / 3 + 1;
    let value = line.get(marker_index + 3..)?.trim();
    let (coordinate_text, annotations) = split_dependency_annotations(value);
    let parts = coordinate_text
        .trim_matches(|character| character == '(' || character == ')')
        .split(':')
        .collect::<Vec<_>>();
    let coordinate = parse_dependency_coordinate(&parts)?;
    let annotation_text = annotations.join("; ").to_ascii_lowercase();
    let status = if annotation_text.contains("excluded") || annotation_text.contains("exclusion") {
        DependencyPathStatus::Excluded
    } else if annotation_text.contains("omitted for conflict") {
        DependencyPathStatus::ConflictOmitted
    } else if annotation_text.contains("omitted for duplicate") {
        DependencyPathStatus::DuplicateOmitted
    } else {
        DependencyPathStatus::Selected
    };
    let requested_version =
        managed_from_version(&annotations).unwrap_or_else(|| coordinate.version.clone());
    Some(ParsedDependencyLine {
        depth,
        coordinate,
        status,
        annotations,
        requested_version,
    })
}

fn split_dependency_annotations(value: &str) -> (&str, Vec<String>) {
    let trimmed = value.trim();
    if let Some(inner) = trimmed
        .strip_prefix('(')
        .and_then(|text| text.strip_suffix(')'))
        && let Some((coordinate, annotation)) = inner.split_once(" - ")
    {
        return (coordinate.trim(), vec![annotation.trim().to_owned()]);
    }
    if let Some((coordinate, annotation)) = trimmed.rsplit_once(" (") {
        return (
            coordinate.trim(),
            vec![annotation.trim_end_matches(')').trim().to_owned()],
        );
    }
    (trimmed, Vec::new())
}

fn parse_dependency_coordinate(parts: &[&str]) -> Option<ParsedDependencyCoordinate> {
    if !matches!(parts.len(), 5 | 6) || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let scope_index = parts.iter().position(|part| is_dependency_scope(part))?;
    let version_index = match (parts.len(), scope_index) {
        (5, 4) => 3,
        (5, 3) => 4,
        (6, 5) => 4,
        (6, 4) => 5,
        _ => return None,
    };
    let classifier = (parts.len() == 6).then_some(parts[3]);
    let identity = classifier.map_or_else(
        || format!("{}:{}:{}", parts[0], parts[1], parts[2]),
        |classifier| format!("{}:{}:{}:{classifier}", parts[0], parts[1], parts[2]),
    );
    let coordinate = classifier.map_or_else(
        || format!("{}:{}:{}", parts[0], parts[1], parts[version_index]),
        |classifier| {
            format!(
                "{}:{}:{}:{classifier}",
                parts[0], parts[1], parts[version_index]
            )
        },
    );
    Some(ParsedDependencyCoordinate {
        identity,
        coordinate,
        version: parts[version_index].to_owned(),
    })
}

fn normalize_coordinate(parts: &[&str]) -> Option<String> {
    match parts {
        [group, artifact, _kind, version] => Some(format!("{group}:{artifact}:{version}")),
        [group, artifact, _kind, classifier, version] => {
            Some(format!("{group}:{artifact}:{version}:{classifier}"))
        }
        _ => None,
    }
}

fn is_dependency_scope(value: &str) -> bool {
    matches!(
        value,
        "compile" | "provided" | "runtime" | "test" | "system" | "import"
    )
}

fn managed_from_version(annotations: &[String]) -> Option<String> {
    annotations.iter().find_map(|annotation| {
        let lowercase = annotation.to_ascii_lowercase();
        let start = lowercase.find("version managed from ")? + "version managed from ".len();
        annotation[start..]
            .split([';', ',', ' '])
            .next()
            .filter(|version| !version.is_empty())
            .map(str::to_owned)
    })
}

fn coordinate_matches(pattern: &str, explanation: &DependencyResolutionExplanation) -> bool {
    wildcard_matches(pattern, &explanation.artifact)
        || explanation.paths.iter().any(|path| {
            path.nodes
                .last()
                .is_some_and(|node| wildcard_matches(pattern, &node.coordinate))
        })
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut pattern_index, mut value_index) = (0, 0);
    let (mut star_index, mut star_value_index) = (None, 0);
    while value_index < value.len() {
        if pattern.get(pattern_index) == Some(&value[value_index]) {
            pattern_index += 1;
            value_index += 1;
        } else if pattern.get(pattern_index) == Some(&b'*') {
            star_index = Some(pattern_index);
            pattern_index += 1;
            star_value_index = value_index;
        } else if let Some(star) = star_index {
            pattern_index = star + 1;
            star_value_index += 1;
            value_index = star_value_index;
        } else {
            return false;
        }
    }
    pattern[pattern_index..]
        .iter()
        .all(|character| *character == b'*')
}

pub(super) fn parse_dependency_tree(output: &str) -> Vec<DependencyNode> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches("[INFO]").trim();
            // Unmarked lines include the project root and Maven diagnostics.
            let marker = line.find("+- ").or_else(|| line.find("\\- "))?;
            let prefix = &line[..marker];
            if !prefix.len().is_multiple_of(3)
                || !prefix
                    .as_bytes()
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .all(|chunk| chunk == b"|  " || chunk == b"   ")
            {
                return None;
            }
            let depth = marker / 3 + 1;
            let coordinate = line[marker + 3..].trim();
            let coordinate = coordinate.split_whitespace().next()?.trim_end_matches(',');
            let parts = coordinate.split(':').collect::<Vec<_>>();
            if parts.iter().any(|part| part.is_empty())
                || !matches!(
                    parts.last().copied(),
                    Some("compile" | "provided" | "runtime" | "test" | "system" | "import")
                )
            {
                return None;
            }
            let (normalized, scope) = match parts.as_slice() {
                [group, artifact, _kind, version, scope] => (
                    format!("{group}:{artifact}:{version}"),
                    Some((*scope).to_owned()),
                ),
                [group, artifact, _kind, classifier, version, scope] => (
                    format!("{group}:{artifact}:{version}:{classifier}"),
                    Some((*scope).to_owned()),
                ),
                _ => return None,
            };
            Some(DependencyNode {
                depth,
                coordinate: normalized,
                scope,
            })
        })
        .collect()
}
