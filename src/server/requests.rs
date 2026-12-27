//! The argument types of the tools and the response types that only the server defines.

use std::ops::Deref;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::index::{
    ClassReferenceKind, IndexStats, MavenIndex, ProviderDescriptorKind, ReferenceDirection,
};
use crate::project::{ClasspathKind, DependencyScope, LifecyclePhase, MavenOutputMode, TestKind};

/// The `project_path` argument of a tool call as the client sent it, not yet resolved or
/// trusted. Every request type shares it, so all tools describe the argument the same way.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(
    inline,
    description = "Absolute Maven project root containing pom.xml; its canonical path must be inside a trusted directory tree"
)]
pub(super) struct ProjectPath(String);

impl Deref for ProjectPath {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Results<T> {
    pub results: Vec<T>,
}

impl<T> From<Vec<T>> for Results<T> {
    fn from(results: Vec<T>) -> Self {
        Self { results }
    }
}

/// A response built from the project index, with what that index lacks.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Indexed<T> {
    #[serde(flatten)]
    pub result: T,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "Selectors of the reactor modules that are not built, so the project index lacks their classes and resources: the response is a partial result and an empty one does not prove absence. Omitted when empty"
    )]
    pub unbuilt_modules: Vec<String>,
}

impl<T> Indexed<T> {
    /// `result`, which was read from `index`.
    pub(super) fn new(index: &MavenIndex, result: T) -> Self {
        Self {
            result,
            unbuilt_modules: index.unbuilt_modules().to_vec(),
        }
    }

    pub(super) fn map<U>(self, convert: impl FnOnce(T) -> U) -> Indexed<U> {
        Indexed {
            result: convert(self.result),
            unbuilt_modules: self.unbuilt_modules,
        }
    }
}

impl<T, E> Indexed<Result<T, E>> {
    pub(super) fn transpose(self) -> Result<Indexed<T>, E> {
        let unbuilt_modules = self.unbuilt_modules;
        self.result.map(|result| Indexed {
            result,
            unbuilt_modules,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectPathRequest {
    pub(super) project_path: ProjectPath,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TestClassListRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(
        description = "Optional exact selector from inspect_maven_project.modules; lists that module's own test classes, not those of its child modules"
    )]
    pub(super) module: Option<String>,
    #[schemars(description = "Optional case-insensitive substring of the class name")]
    pub(super) query: Option<String>,
    #[schemars(
        description = "Maximum number of classes; defaults to and is capped by MAX_RESULTS"
    )]
    pub(super) limit: Option<usize>,
}

/// Outcome of a completed refresh. Failures are MCP errors, never this type.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RefreshResult {
    #[schemars(description = "Always refreshed: the model was re-read and the index rebuilt")]
    pub(super) status: RefreshStatus,
    #[schemars(
        description = "The cached model and index were dropped and running builds abandoned"
    )]
    pub(super) invalidated: bool,
    #[schemars(description = "The POMs, wrapper and Maven configuration were read again")]
    pub(super) model_reloaded: bool,
    #[schemars(
        description = "A new index was built from a Maven classpath resolved after the refresh"
    )]
    pub(super) index_rebuilt: bool,
    #[schemars(description = "Statistics of the rebuilt index")]
    pub(super) index: IndexStats,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Outcome of a completed refresh; always refreshed")]
pub enum RefreshStatus {
    Refreshed,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResultPageRequest {
    #[schemars(
        description = "project_path of the call that returned the deferred_result; it must resolve to the same canonical project root"
    )]
    pub(super) project_path: String,
    #[schemars(description = "The result_id of a deferred_result marker")]
    pub(super) result_id: String,
    #[schemars(description = "Omit for the first page; then the next_cursor of the previous page")]
    pub(super) cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Case-insensitive substring to search for")]
    pub(super) query: String,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EntrySearchRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Case-insensitive substring matched against JAR entry paths")]
    pub(super) query: String,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClassListRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Exact coordinate, repository-relative path, or JAR filename")]
    pub(super) jar: String,
    #[schemars(description = "Zero-based result offset")]
    pub(super) offset: Option<usize>,
    #[schemars(description = "Maximum class count per matching JAR; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SourceRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Fully-qualified class name; inner classes may use $")]
    pub(super) class_name: String,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Optional Maven artifact version")]
    pub(super) version: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JarEntryRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Exact coordinate, repository-relative path, or JAR filename")]
    pub(super) jar: String,
    #[schemars(description = "Exact case-sensitive path of the entry inside the selected JAR")]
    pub(super) entry: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PomDescriptorRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Exact Maven coordinate in groupId:artifactId:version form")]
    pub(super) coordinate: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArtifactHealthRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Exact Maven coordinate in groupId:artifactId:version form")]
    pub(super) coordinate: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClassMemberSearchRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(
        description = "Case-insensitive substring matched against member or annotation names"
    )]
    pub(super) query: String,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArtifactApiDiffRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Exact Maven groupId")]
    pub(super) group_id: String,
    #[schemars(description = "Exact Maven artifactId")]
    pub(super) artifact_id: String,
    #[schemars(description = "Baseline version present in the local Maven repository")]
    pub(super) previous_version: String,
    #[schemars(description = "Comparison version present in the local Maven repository")]
    pub(super) current_version: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JarContentSearchRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Case-insensitive substring matched inside supported text resources")]
    pub(super) query: String,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TypeHierarchyRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Fully-qualified interface or base class name")]
    pub(super) type_name: String,
    #[schemars(description = "Include indirect implementations and subclasses")]
    #[serde(default)]
    pub(super) transitive: bool,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SourceSearchRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(
        description = "Substring or regular expression matched in Java/Kotlin sources, ignoring letter case unless case_sensitive is true"
    )]
    pub(super) query: String,
    #[schemars(description = "Interpret query as a Rust regular expression")]
    #[serde(default)]
    pub(super) regex: bool,
    #[schemars(
        description = "Match letter case exactly, for a substring and a regular expression; default false"
    )]
    #[serde(default)]
    pub(super) case_sensitive: bool,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Context lines before and after each match; capped at 10")]
    #[serde(default)]
    pub(super) context_lines: usize,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeclarationSourceRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Fully-qualified class name; inner classes may use $")]
    pub(super) class_name: String,
    #[schemars(
        description = "Optional exact field or method name; omit for the class declaration"
    )]
    pub(super) member_name: Option<String>,
    #[schemars(description = "Optional exact JVM field or method descriptor")]
    pub(super) descriptor: Option<String>,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Optional Maven artifact version")]
    pub(super) version: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClassReferenceRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Fully-qualified class name used as source or target owner")]
    pub(super) class_name: String,
    #[schemars(description = "Inbound or outbound reference direction")]
    pub(super) direction: ReferenceDirection,
    #[schemars(description = "Optional class, field, method, or interface_method filter")]
    pub(super) kind: Option<ClassReferenceKind>,
    #[schemars(description = "Optional exact referenced member name")]
    pub(super) member_name: Option<String>,
    #[schemars(description = "Optional exact JVM member descriptor")]
    pub(super) descriptor: Option<String>,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProviderSearchRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Optional case-insensitive service or extension-point filter")]
    pub(super) service: Option<String>,
    #[schemars(description = "Optional case-insensitive provider implementation filter")]
    pub(super) provider: Option<String>,
    #[schemars(description = "Optional descriptor family")]
    pub(super) descriptor_kind: Option<ProviderDescriptorKind>,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MavenArgumentsRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(
        description = "Exact ordered Maven argument list, including any lifecycle phases, plugin goals and options. Each item is one argument; no shell parsing. See the tool description for the added flags and the rejected arguments."
    )]
    pub(super) arguments: Vec<String>,
    #[schemars(
        description = "Raw Maven output to return: none, tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; failures, timeouts and runner errors keep their full bounded output) or full"
    )]
    #[serde(default)]
    pub(super) output: MavenOutputMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MavenLifecycleRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Allowed lifecycle phase: compile, test_compile, test, or verify")]
    pub(super) phase: LifecyclePhase,
    #[schemars(description = "Optional exact selector from inspect_maven_project.modules")]
    pub(super) module: Option<String>,
    #[schemars(description = "Build required reactor dependencies; valid only with module")]
    #[serde(default)]
    pub(super) also_make: bool,
    #[schemars(
        description = "Raw Maven output to return: none, tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; failures, timeouts and runner errors keep their full bounded output) or full"
    )]
    #[serde(default)]
    pub(super) output: MavenOutputMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FocusedTestRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(
        description = "Test selector: a class name, a Surefire pattern (*IT, com.acme.*Test, Outer$*), Class#method, or a comma-separated list of these; only ASCII letters, digits and _ $ . * ? [ ] # , are accepted"
    )]
    pub(super) test_class: String,
    #[schemars(
        description = "Optional test method name or pattern; test_class must then be one class name or pattern without # or ,"
    )]
    pub(super) test_method: Option<String>,
    #[schemars(
        description = "unit (default): Surefire in the test phase with -Dtest; integration: Failsafe in the verify phase with -Dit.test, skipping the Surefire unit tests"
    )]
    #[serde(default)]
    pub(super) kind: TestKind,
    #[schemars(description = "Optional exact selector from inspect_maven_project.modules")]
    pub(super) module: Option<String>,
    #[schemars(description = "Build required reactor dependencies; valid only with module")]
    #[serde(default)]
    pub(super) also_make: bool,
    #[schemars(
        description = "Raw Maven output to return: none, tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; failures, timeouts and runner errors keep their full bounded output) or full"
    )]
    #[serde(default)]
    pub(super) output: MavenOutputMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectModuleRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Optional exact selector from inspect_maven_project.modules")]
    pub(super) module: Option<String>,
    #[schemars(
        description = "Raw Maven output to return: none, tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; failures, timeouts and runner errors keep their full bounded output) or full"
    )]
    #[serde(default)]
    pub(super) output: MavenOutputMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DependencyTreeRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Optional exact selector from inspect_maven_project.modules")]
    pub(super) module: Option<String>,
    #[schemars(description = "Optional Maven dependency scope")]
    pub(super) scope: Option<DependencyScope>,
    #[schemars(
        description = "Optional Maven coordinate pattern using alphanumeric, . _ - : and *"
    )]
    pub(super) coordinate_filter: Option<String>,
    #[schemars(
        description = "Raw Maven output to return: none, tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; failures, timeouts and runner errors keep their full bounded output) or full"
    )]
    #[serde(default)]
    pub(super) output: MavenOutputMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DependencyResolutionRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Optional exact selector from inspect_maven_project.modules")]
    pub(super) module: Option<String>,
    #[schemars(description = "Optional Maven dependency scope")]
    pub(super) scope: Option<DependencyScope>,
    #[schemars(
        description = "Optional Maven coordinate pattern using alphanumeric, . _ - : and *"
    )]
    pub(super) coordinate_filter: Option<String>,
    #[schemars(
        description = "Raw Maven output to return: none, tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; failures, timeouts and runner errors keep their full bounded output) or full"
    )]
    #[serde(default)]
    pub(super) output: MavenOutputMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MavenClasspathRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Optional exact selector from inspect_maven_project.modules")]
    pub(super) module: Option<String>,
    #[schemars(description = "Build or test classpath")]
    pub(super) kind: ClasspathKind,
    #[schemars(
        description = "Raw Maven output to return: none, tail (default: the whole lines within the last 4096 bytes of each stream of a successful run; failures, timeouts and runner errors keep their full bounded output) or full"
    )]
    #[serde(default)]
    pub(super) output: MavenOutputMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CoverageGapRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Maximum result count; capped by MAX_RESULTS")]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Which classes to include: public only or all")]
pub enum ClassVisibility {
    Public,
    All,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClassDescriptionRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Fully-qualified class name; inner classes may use $")]
    pub(super) class_name: String,
    #[schemars(
        description = "Optional exact coordinate, repository-relative path, or JAR filename"
    )]
    pub(super) jar: Option<String>,
    #[schemars(description = "Optional Maven artifact version")]
    pub(super) version: Option<String>,
    #[schemars(description = "Member visibility: public (default) or all")]
    pub(super) visibility: Option<ClassVisibility>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VersionsRequest {
    pub(super) project_path: ProjectPath,
    #[schemars(description = "Maven artifactId")]
    pub(super) artifact_id: String,
    #[schemars(description = "Optional groupId used to disambiguate artifacts")]
    pub(super) group_id: Option<String>,
}
