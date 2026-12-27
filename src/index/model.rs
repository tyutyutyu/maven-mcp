//! The public results and arguments of the index operations.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, JsonSchema, PartialEq, Eq)]
pub struct JarSummary {
    pub coordinate: String,
    pub group_id: String,
    pub artifact_id: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    pub path: String,
    pub class_count: usize,
    pub entry_count: usize,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ClassLocation {
    pub class_name: String,
    pub jar: JarSummary,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct EntryMatch {
    pub entry: String,
    pub jar: JarSummary,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ClassList {
    pub jar: JarSummary,
    pub total: usize,
    pub offset: usize,
    pub classes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct SourceResult {
    pub class_name: String,
    pub source_jar: JarSummary,
    pub entry: String,
    pub source: String,
    #[schemars(
        description = "The source was cut at MAX_SOURCE_BYTES; the content is a partial result"
    )]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "How a JAR entry is returned: text (UTF-8 in text) or binary (byte values in bytes)"
)]
pub enum JarEntryContentKind {
    Text,
    Binary,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct JarEntryContent {
    pub jar: JarSummary,
    pub entry: String,
    pub content_kind: JarEntryContentKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<Vec<u8>>,
    pub original_size: u64,
    #[schemars(
        description = "The content was cut at MAX_SOURCE_BYTES; original_size holds the full size"
    )]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct PomCoordinate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct PomExclusion {
    pub group_id: String,
    pub artifact_id: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct PomDependency {
    pub group_id: String,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub optional: bool,
    pub exclusions: Vec<PomExclusion>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct PomDescriptor {
    pub coordinate: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub packaging: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<PomCoordinate>,
    pub properties: BTreeMap<String, String>,
    pub dependencies: Vec<PomDependency>,
    pub dependency_management: Vec<PomDependency>,
    pub bom_imports: Vec<PomDependency>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct PomDescriptorLookup {
    pub coordinate: String,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<PomDescriptor>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ClassMemberDescription {
    pub name: String,
    pub descriptor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic_signature: Option<String>,
    pub visibility: String,
    pub modifiers: Vec<String>,
    pub annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(description = "Exception types of the throws clause of a method or constructor")]
    pub throws: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Kind of a class: class, interface, enum, record or annotation")]
pub enum ClassKind {
    Class,
    Interface,
    Enum,
    Record,
    Annotation,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct RecordComponentDescription {
    pub name: String,
    pub descriptor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic_signature: Option<String>,
    pub annotations: Vec<String>,
}

/// A member class declared by the described class, with the modifiers of its declaration.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct InnerClassDescription {
    pub class_name: String,
    pub visibility: String,
    pub modifiers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ClassDescription {
    pub class_name: String,
    pub jar: JarSummary,
    pub class_file_version: u16,
    pub kind: ClassKind,
    pub visibility: String,
    pub modifiers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub super_class: Option<String>,
    pub interfaces: Vec<String>,
    #[schemars(description = "Components of a record in declaration order")]
    pub record_components: Vec<RecordComponentDescription>,
    #[schemars(description = "Permitted direct subtypes of a sealed class or interface")]
    pub permitted_subclasses: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Host class of the nest (Java 11 or newer) of a nested class")]
    pub nest_host: Option<String>,
    #[schemars(description = "Member classes declared by this class")]
    pub inner_classes: Vec<InnerClassDescription>,
    pub constructors: Vec<ClassMemberDescription>,
    pub methods: Vec<ClassMemberDescription>,
    pub fields: Vec<ClassMemberDescription>,
    pub annotations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct ArtifactFileStatus {
    pub file_name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Class files of a binary JAR above MAX_SOURCE_BYTES, which the index skips; omitted for other files and for a JAR that cannot be read within the archive limits"
    )]
    pub skipped_oversized_classes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ArtifactHealth {
    pub coordinate: String,
    pub found: bool,
    pub snapshot: bool,
    pub files: Vec<ArtifactFileStatus>,
    pub checksums: Vec<String>,
    pub last_updated_markers: Vec<String>,
    pub repository_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Kind of a matching class member: method, field or annotation")]
pub enum ClassMemberMatchKind {
    Method,
    Field,
    Annotation,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ClassMemberMatch {
    pub class_name: String,
    pub kind: ClassMemberMatchKind,
    pub name: String,
    pub signature: String,
    pub jar: JarSummary,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ClassApiChange {
    pub class_name: String,
    pub added_members: Vec<String>,
    pub removed_members: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_super_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_super_class: Option<String>,
    pub added_interfaces: Vec<String>,
    pub removed_interfaces: Vec<String>,
    pub changes: Vec<ApiChange>,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "What changed: class_modifiers_changed or member_modifiers_changed (visibility, static, final, abstract), permitted_subclasses_changed (sealed permits list) or throws_changed"
)]
pub enum ApiChangeKind {
    ClassModifiersChanged,
    PermittedSubclassesChanged,
    MemberModifiersChanged,
    ThrowsChanged,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ApiChange {
    pub change_kind: ApiChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "The changed member, spelled as in added_members; omitted for a change of the class itself"
    )]
    pub member: Option<String>,
    pub previous: Vec<String>,
    pub current: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ArtifactApiDiff {
    pub group_id: String,
    pub artifact_id: String,
    pub previous_version: String,
    pub current_version: String,
    pub added_classes: Vec<String>,
    pub removed_classes: Vec<String>,
    pub changed_classes: Vec<ClassApiChange>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct JarContentMatch {
    pub jar: JarSummary,
    pub entry: String,
    pub line: usize,
    pub context: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct JarContentSearch {
    pub results: Vec<JarContentMatch>,
    #[schemars(
        description = "The search skipped an entry above MAX_SOURCE_BYTES or stopped at the result limit or the aggregate size budget, or the index lacks unbuilt_modules; the results are a partial result and an empty list does not prove absence"
    )]
    pub incomplete: bool,
    pub scanned_bytes: usize,
}

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Relation of a type to the queried one: extends (superclass) or implements (interface)"
)]
pub enum TypeRelation {
    Extends,
    Implements,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct TypeHierarchyMatch {
    pub type_name: String,
    pub jar: JarSummary,
    pub relation: TypeRelation,
    pub depth: usize,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct SourceMatch {
    pub source_jar: JarSummary,
    pub entry: String,
    pub line: usize,
    pub context: String,
    #[schemars(
        description = "The matched source was only partly read because of MAX_SOURCE_BYTES; the match is a partial result"
    )]
    pub truncated: bool,
    #[schemars(
        description = "The sources JAR of this match was not searched completely (result limit, its share of the size budget, or a partly read source); it may hold further matches"
    )]
    pub incomplete: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct SourceSearch {
    pub results: Vec<SourceMatch>,
    #[schemars(
        description = "Some sources JAR was not searched completely (result limit, size budget, or a partly read source), also one without a match, or the index lacks unbuilt_modules; the results are a partial result and an empty list does not prove absence"
    )]
    pub incomplete: bool,
    pub scanned_bytes: usize,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Kind of a declaration: class, field or method")]
pub enum DeclarationKind {
    Class,
    Field,
    Method,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
pub struct DeclarationCandidate {
    pub kind: DeclarationKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DeclarationSource {
    pub class_name: String,
    pub kind: DeclarationKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<String>,
    pub source_jar: JarSummary,
    pub entry: String,
    pub start_line: usize,
    pub end_line: usize,
    pub source: String,
    #[schemars(
        description = "The source was cut at MAX_SOURCE_BYTES; the content is a partial result"
    )]
    pub truncated: bool,
}

/// Why a classfile declaration has no source slice although its artifact has a sources JAR.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[schemars(description = "Why the exact source fragment of a declaration could not be proven")]
pub enum UnresolvedDeclarationReason {
    /// The source has no declaration of this kind and name in the expected type.
    NotFound,
    /// Several source declarations match equally; `candidate_lines` lists them.
    Ambiguous,
    /// Same-named declarations exist, but none provably matches the descriptor;
    /// `candidate_lines` lists them.
    Unproven,
    /// The sources JAR has no entry that declares the class; `entry` is the expected one.
    SourceEntryMissing,
}

/// A classfile declaration whose exact source fragment cannot be proven.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct UnresolvedDeclaration {
    pub class_name: String,
    pub kind: DeclarationKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<String>,
    pub source_jar: JarSummary,
    pub entry: String,
    pub reason: UnresolvedDeclarationReason,
    /// One-based start lines of the source declarations that could not be told apart.
    pub candidate_lines: Vec<usize>,
    #[schemars(
        description = "The source was only partly read because of MAX_SOURCE_BYTES; the candidates are a partial result"
    )]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DeclarationSourceLookup {
    pub results: Vec<DeclarationSource>,
    pub ambiguous_candidates: Vec<DeclarationCandidate>,
    pub unresolved: Vec<UnresolvedDeclaration>,
}

/// Where the documentation of a declaration was read from.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "sources_jar holds the documentation comment of the source; javadoc_jar holds the text of the generated class page, read when the artifact has no sources JAR"
)]
pub enum DocumentationOrigin {
    SourcesJar,
    JavadocJar,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DeclarationDoc {
    pub class_name: String,
    pub kind: DeclarationKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<String>,
    pub source: DocumentationOrigin,
    /// The sources or Javadoc JAR that was read.
    pub jar: JarSummary,
    pub entry: String,
    #[schemars(
        description = "false when the declaration has no documentation comment (sources_jar) or the class page has no text (javadoc_jar)"
    )]
    pub documented: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "First line of the declaration; absent for javadoc_jar")]
    pub declaration_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "First line of the documentation comment")]
    pub start_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Last line of the documentation comment")]
    pub end_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "The comment as written in the source, or the tag-stripped text of the class page"
    )]
    pub doc: Option<String>,
    #[schemars(
        description = "The source or class page was cut at MAX_SOURCE_BYTES; the content is a partial result"
    )]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct DeclarationDocLookup {
    pub results: Vec<DeclarationDoc>,
    pub ambiguous_candidates: Vec<DeclarationCandidate>,
    pub unresolved: Vec<UnresolvedDeclaration>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "inbound lists classes that reference the queried class; outbound lists classes it references"
)]
pub enum ReferenceDirection {
    Inbound,
    Outbound,
}

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Kind of a class reference: class (type reference), field, method or interface_method"
)]
pub enum ClassReferenceKind {
    Class,
    Field,
    Method,
    InterfaceMethod,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ClassReference {
    pub source_class: String,
    pub source_jar: JarSummary,
    pub target_owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_descriptor: Option<String>,
    pub kind: ClassReferenceKind,
    pub target_artifacts: Vec<String>,
}

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Ord, PartialOrd,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Descriptor that declares a provider: service_loader, module_uses, module_provides, spring_factories or spring_imports"
)]
pub enum ProviderDescriptorKind {
    ServiceLoader,
    ModuleUses,
    ModuleProvides,
    SpringFactories,
    SpringImports,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ProviderFact {
    pub service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub descriptor_kind: ProviderDescriptorKind,
    pub entry: String,
    pub jar: JarSummary,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IndexStats {
    pub jar_count: usize,
    pub source_jar_count: usize,
    pub class_count: usize,
    pub unique_class_count: usize,
    pub artifact_count: usize,
    #[serde(default)]
    #[schemars(
        description = "Class files of binary JARs that could not be read or parsed; they are missing from hierarchy, reference and provider search"
    )]
    pub skipped_classes: usize,
    #[serde(default)]
    #[schemars(
        description = "The part of skipped_classes that was skipped because the class file exceeds MAX_SOURCE_BYTES"
    )]
    pub skipped_oversized_classes: usize,
    #[serde(default)]
    #[schemars(
        description = "Entries of indexed JARs, sources JARs included, that another entry of the same name replaces; only the replacing entry is listed and read"
    )]
    pub duplicate_entries: usize,
    #[serde(default)]
    #[schemars(
        description = "Entries of indexed JARs and class directories that are not listed because their name cannot be addressed: an empty or white-space-only name, a class file whose class name starts or ends with white space, or in a class directory a name that is not UTF-8 or contains a backslash"
    )]
    pub unaddressable_entries: usize,
    #[serde(default)]
    #[schemars(
        description = "Reactor class directories kept changing while the index was built, so results for them may be outdated or incomplete; the next request builds the index again"
    )]
    pub stale_reactor_outputs: bool,
}
