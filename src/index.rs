use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet},
    fs::{self, File},
    io::Read,
    mem::size_of,
    num::NonZeroU32,
    os::unix::ffi::OsStrExt,
    panic::AssertUnwindSafe,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use cafebabe::{
    ClassAccessFlags, ClassFile, FieldAccessFlags, MethodAccessFlags, ParseOptions,
    attributes::{
        Annotation, AttributeData, AttributeInfo, InnerClassAccessFlags, InnerClassEntry,
    },
    constant_pool::ConstantPoolItem,
};
use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;
use zip::ZipArchive;

mod archive_scan;
mod bounded_read;
mod declaration_source;
mod entry_names;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;
mod index_workers;
mod javadoc_jar;
mod memory;
mod persisted;
pub(crate) use index_workers::extra_worker_bytes;
use memory::Claim;
pub use memory::{BuildMemory, MemoryBudgetExceeded, UnlimitedMemory};
#[cfg(test)]
#[path = "../tests/unit/index_probe.rs"]
mod probe;
pub(crate) mod repository_root;

use crate::blocking::Cancelled;
#[cfg(test)]
use archive_scan::MAX_CENTRAL_DIRECTORY_BYTES;
use archive_scan::{ArchiveFile, ENTRIES_PER_CHECKPOINT, entry_name_limit, preflight_archive};
pub(crate) use bounded_read::ArchiveLimit;
use bounded_read::{BoundedEntryReader, InflateBudget, take, total_with};
use declaration_source::{SliceOutcome, SourceLanguage, SourceOutline};
use entry_names::{EntryNames, NamedArchive, is_addressable};
pub use persisted::{
    FreshRecord, PersistableRecord, PersistedRecords, SETTLED_AGE, is_settled, was_settled_at,
};

/// How many classes, hierarchy edges or JAR entries a search over the in-memory facts visits
/// between two cancellation checkpoints; one unit costs a few comparisons. A search that reads class
/// files checks before every one.
const SCAN_CHECKPOINT_INTERVAL: usize = 256;

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
struct ArtifactKey {
    group_id: String,
    artifact_id: String,
    version: String,
}

/// Where a JAR is located and which Maven artifact it represents.
#[derive(Debug, Clone)]
struct JarIdentity {
    key: ArtifactKey,
    classifier: Option<String>,
    relative_path: String,
}

#[derive(Debug, Clone)]
struct JarRecord {
    key: ArtifactKey,
    classifier: Option<String>,
    relative_path: String,
    path: PathBuf,
    classes: Vec<String>,
    entries: Vec<String>,
    /// Effective physical classfile entry per logical entry path
    /// (see [`effective_class_entries`]).
    class_entries: BTreeMap<String, String>,
    /// Whether the manifest declares `Multi-Release: true`; `class_entries` follows from it.
    multi_release: bool,
    fact_strings: Vec<Arc<str>>,
    class_facts: Vec<IndexedClassFacts>,
    providers: Vec<IndexedProvider>,
    /// Effective class files of this binary JAR that could not be read or parsed, so they
    /// contribute no hierarchy, reference, or provider facts.
    skipped_classes: usize,
    /// The part of `skipped_classes` that exceeds `MAX_SOURCE_BYTES`.
    skipped_oversized_classes: usize,
    /// Entries that another entry of the same name replaces.
    duplicate_entries: usize,
    /// Entries left out because no request could address their name.
    unaddressable_entries: usize,
}

impl JarRecord {
    /// Whether this record is a sources JAR rather than a binary JAR.
    fn is_source(&self) -> bool {
        documented_classifier(self.classifier.as_deref()).is_some()
    }

    /// Drops the spare capacity that building the lists left, so that the record holds what
    /// its size estimate counts.
    fn compact(&mut self) {
        for list in [&mut self.classes, &mut self.entries] {
            list.iter_mut().for_each(String::shrink_to_fit);
            list.shrink_to_fit();
        }
        self.fact_strings.shrink_to_fit();
        for facts in &mut self.class_facts {
            facts.parents.shrink_to_fit();
            facts.references.shrink_to_fit();
        }
        self.class_facts.shrink_to_fit();
        self.providers.shrink_to_fit();
    }

    fn coordinate(&self) -> String {
        match &self.classifier {
            Some(classifier) => format!(
                "{}:{}:{}:{}",
                self.key.group_id, self.key.artifact_id, self.key.version, classifier
            ),
            None => format!(
                "{}:{}:{}",
                self.key.group_id, self.key.artifact_id, self.key.version
            ),
        }
    }

    fn fact_string(&self, id: FactStringId) -> &str {
        &self.fact_strings[(id.0.get() - 1) as usize]
    }

    /// The recorded `SourceFile` attribute of the indexed class `class_name`.
    fn source_file_of(&self, class_name: &str) -> Option<&str> {
        self.class_facts
            .iter()
            .find(|facts| self.fact_string(facts.source_class) == class_name)
            .and_then(|facts| facts.source_file)
            .map(|id| self.fact_string(id))
    }

    /// The source entry names that may declare the indexed class `class_name`.
    fn source_entry_names(&self, class_name: &str) -> SourceEntryNames {
        SourceEntryNames::new(class_name, self.source_file_of(class_name))
    }

    fn summary(&self) -> JarSummary {
        JarSummary {
            coordinate: self.coordinate(),
            group_id: self.key.group_id.clone(),
            artifact_id: self.key.artifact_id.clone(),
            version: self.key.version.clone(),
            classifier: self.classifier.clone(),
            path: self.relative_path.clone(),
            class_count: self.classes.len(),
            entry_count: self.entries.len(),
        }
    }
}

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
        description = "The search skipped an entry above MAX_SOURCE_BYTES or stopped at the result limit or the aggregate size budget; the results are a partial result and an empty list does not prove absence"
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
        description = "Some sources JAR was not searched completely (result limit, size budget, or a partly read source), also one without a match; the results are a partial result and an empty list does not prove absence"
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

/// The arguments that select declarations.
#[derive(Debug, Clone, Copy)]
struct DeclarationQuery<'a> {
    class_name: &'a str,
    member_name: Option<&'a str>,
    descriptor: Option<&'a str>,
    jar_selector: Option<&'a str>,
    version: Option<&'a str>,
}

/// The selected declarations: what was made of each located one, and what was not located.
struct LocatedDeclarations<T> {
    results: Vec<T>,
    ambiguous_candidates: Vec<DeclarationCandidate>,
    unresolved: Vec<UnresolvedDeclaration>,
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

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct IndexedClassFacts {
    source_class: FactStringId,
    /// The classfile `SourceFile` attribute when it names a Java or Kotlin file
    /// (see [`source_file_name`]).
    source_file: Option<FactStringId>,
    parents: Vec<IndexedTypeParent>,
    references: Vec<IndexedReference>,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct IndexedTypeParent {
    parent: FactStringId,
    relation: TypeRelation,
}

/// One class of one binary JAR: `jars[jar].classes[class]`.
#[derive(Debug, Clone, Copy)]
struct ClassEntry {
    jar: usize,
    class: usize,
}

/// Position of one child-to-parent fact: `jars[jar].class_facts[class].parents[parent]`.
#[derive(Debug, Clone, Copy)]
struct HierarchyEdge {
    jar: usize,
    class: usize,
    parent: usize,
}

/// One step of a hierarchy walk: a type and the node it was reached from.
struct HierarchyNode<'a> {
    name: &'a str,
    previous: Option<usize>,
}

/// The type names from the root of the walk down to `nodes[node]`, starting with that node.
fn hierarchy_ancestry<'a, 'n>(
    nodes: &'n [HierarchyNode<'a>],
    node: usize,
) -> impl Iterator<Item = &'a str> + 'n {
    std::iter::successors(Some(&nodes[node]), |node| {
        node.previous.map(|previous| &nodes[previous])
    })
    .map(|node| node.name)
}

/// A member match without its JAR summary. The derived order is the result order;
/// `sequence`, the position in the scan, is unique and keeps equal matches in scan order.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct MemberCandidate<'a> {
    coordinate: &'a str,
    class_name: String,
    kind: ClassMemberMatchKind,
    name: String,
    signature: String,
    sequence: usize,
    /// Index of the matching JAR in the scanned list.
    jar: usize,
}

/// The first `limit` member matches in result order among those offered so far. A max-heap
/// keeps them, so a scan retains no more candidates however many members match.
struct FirstMemberMatches<'a> {
    limit: usize,
    offered: usize,
    kept: BinaryHeap<MemberCandidate<'a>>,
}

impl<'a> FirstMemberMatches<'a> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            offered: 0,
            kept: BinaryHeap::new(),
        }
    }

    /// Copies the strings of a match only if it is among the first `limit` so far.
    fn offer(
        &mut self,
        (coordinate, jar): (&'a str, usize),
        class_name: &str,
        kind: ClassMemberMatchKind,
        name: &str,
        signature: &str,
    ) {
        self.offered += 1;
        if self.kept.len() >= self.limit {
            // An equal match stays behind the one that was scanned first.
            let precedes_last = self.kept.peek().is_some_and(|last| {
                (coordinate, class_name, kind, name, signature)
                    < (
                        last.coordinate,
                        last.class_name.as_str(),
                        last.kind,
                        last.name.as_str(),
                        last.signature.as_str(),
                    )
            });
            if !precedes_last {
                return;
            }
            self.kept.pop();
        }
        self.kept.push(MemberCandidate {
            coordinate,
            class_name: class_name.to_owned(),
            kind,
            name: name.to_owned(),
            signature: signature.to_owned(),
            sequence: self.offered,
            jar,
        });
        #[cfg(test)]
        MEMBER_CANDIDATES_PEAK.with(|peak| peak.set(peak.get().max(self.kept.len())));
    }

    fn into_ordered(self) -> Vec<MemberCandidate<'a>> {
        self.kept.into_sorted_vec()
    }
}

/// Position of one reference fact: `jars[jar].class_facts[class].references[reference]`.
/// The derived order is the order in which the facts are scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReferencePosition {
    jar: usize,
    class: usize,
    reference: usize,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct IndexedReference {
    target_owner: FactStringId,
    target_name: Option<FactStringId>,
    target_descriptor: Option<FactStringId>,
    kind: ClassReferenceKind,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
struct FactStringId(NonZeroU32);

#[derive(Default)]
struct FactStringPool {
    ids: HashMap<Arc<str>, FactStringId>,
    values: Vec<Arc<str>>,
    /// Estimated heap bytes of the pooled strings.
    string_bytes: usize,
}

impl FactStringPool {
    fn intern(&mut self, value: &str) -> FactStringId {
        if let Some(id) = self.ids.get(value) {
            return *id;
        }
        let raw_id = u32::try_from(self.values.len() + 1)
            .expect("one JAR cannot contain u32::MAX distinct fact strings");
        let id = FactStringId(
            NonZeroU32::new(raw_id).expect("fact string IDs start at one by construction"),
        );
        let value: Arc<str> = Arc::from(value);
        self.string_bytes += memory::fact_string_bytes(&value);
        self.ids.insert(Arc::clone(&value), id);
        self.values.push(value);
        id
    }

    /// Estimated heap bytes of the pooled strings, the lookup map and the value list.
    fn held_bytes(&self) -> usize {
        self.string_bytes
            + memory::hash_table::<(Arc<str>, FactStringId)>(self.ids.len())
            + memory::array::<Arc<str>>(self.values.capacity())
    }

    fn into_values(self) -> Vec<Arc<str>> {
        self.values
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct IndexedProvider {
    service: String,
    provider: Option<String>,
    descriptor_kind: ProviderDescriptorKind,
    entry: String,
}

/// The providers collected from one artifact with their estimated heap bytes.
#[derive(Default)]
struct ProviderPool {
    values: BTreeSet<IndexedProvider>,
    bytes: usize,
}

impl ProviderPool {
    /// Adds `provider` unless it is already there, and returns what the pool holds then.
    fn insert(&mut self, provider: IndexedProvider) -> usize {
        let bytes = memory::provider_bytes(&provider);
        if self.values.insert(provider) {
            self.bytes += bytes;
        }
        self.bytes
    }
}

/// Takes each provider as soon as it is parsed, so it is charged before the next one.
type AddProvider<'a> = dyn FnMut(IndexedProvider) -> Result<(), MemoryBudgetExceeded> + 'a;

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

/// What one build works with besides the classpath and the result limits.
#[derive(Clone, Copy)]
pub struct BuildResources<'a> {
    /// Records of earlier builds to reuse; without them nothing is stamped or persisted.
    pub persisted: Option<&'a dyn PersistedRecords>,
    /// Most threads that read artifacts.
    pub workers: usize,
    /// Charged with the upper bound of what an artifact adds to the index before it is read,
    /// and with its measured size afterwards.
    pub memory: &'a dyn BuildMemory,
}

impl BuildResources<'_> {
    /// A build from the artifacts alone, on the configured workers and without a budget.
    fn standalone() -> Self {
        Self {
            persisted: None,
            workers: crate::config::max_index_workers(),
            memory: &UnlimitedMemory,
        }
    }
}

#[derive(Debug)]
pub struct MavenIndex {
    root: PathBuf,
    jars: Vec<JarRecord>,
    /// Sources JAR per artifact, keyed by the binary classifier it documents
    /// (see [`documented_classifier`]).
    source_jars: HashMap<ArtifactKey, HashMap<Option<String>, usize>>,
    /// Lower-cased class name to every binary JAR class with that name, ordered by exact
    /// name, then JAR. Names that differ only in letter case share a key.
    class_locations: HashMap<String, Vec<ClassEntry>>,
    /// Exact class names among all `class_locations` entries.
    unique_class_count: usize,
    /// ASCII-lowercased parent type name to its direct children in the deterministic search
    /// order (child name, JAR path, relation); see [`build_children_by_parent`].
    children_by_parent: HashMap<String, Vec<HierarchyEdge>>,
    artifacts: BTreeMap<(String, String), BTreeSet<String>>,
    max_results: usize,
    max_source_bytes: usize,
    /// Set when reactor class directories changed while this index was built from them.
    stale_reactor_outputs: bool,
}

impl MavenIndex {
    pub fn build(root: &Path, max_results: usize, max_source_bytes: usize) -> Result<Self> {
        let jars = collect_repository_jars(root)
            .into_iter()
            .filter_map(|path| repository_identity(root, &path).map(|identity| (path, identity)))
            .collect::<Vec<_>>();
        Self::build_from_jars(
            root,
            jars,
            max_results,
            max_source_bytes,
            BuildResources::standalone(),
        )
        .map(|(index, _)| index)
    }

    /// Builds an index limited to the effective classpath of one project: artifacts below
    /// `repository_root` and the outputs of the reactor modules in `reactor.modules`, both
    /// packaged JARs and class directories such as `target/classes`. A selected entry that
    /// is missing, outside both, or a reactor output without resolvable module coordinates
    /// is not indexed and is reported in [`ScopedIndex::unindexed`], never dropped silently.
    pub fn build_scoped(
        repository_root: Option<&Path>,
        reactor: &ReactorLayout<'_>,
        classpath: &[PathBuf],
        max_results: usize,
        max_source_bytes: usize,
    ) -> Result<ScopedIndex> {
        Self::build_scoped_with(
            repository_root,
            reactor,
            classpath,
            max_results,
            max_source_bytes,
            BuildResources::standalone(),
        )
    }

    /// Like [`Self::build_scoped`], but reuses every record in `resources.persisted` that was
    /// derived from exactly the current artifact, and returns the freshly read artifacts that
    /// may be persisted.
    pub fn build_scoped_with(
        repository_root: Option<&Path>,
        reactor: &ReactorLayout<'_>,
        classpath: &[PathBuf],
        max_results: usize,
        max_source_bytes: usize,
        resources: BuildResources<'_>,
    ) -> Result<ScopedIndex> {
        // Entries are canonical below, so the root must be too.
        let repository_root = repository_root.map(repository_root::canonicalize_lenient);
        let repository_root = repository_root.as_deref();
        let mut jars = BTreeMap::new();
        let mut unindexed = Vec::new();
        for path in classpath {
            crate::blocking::checkpoint()?;
            let path = match path.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    unindexed.push(UnindexedClasspathEntry {
                        path: path.clone(),
                        reason: UnindexedReason::Missing,
                    });
                    continue;
                }
            };
            let identity = match scoped_identity(repository_root, reactor, &path) {
                Ok(identity) => identity,
                Err(reason) => {
                    unindexed.push(UnindexedClasspathEntry { path, reason });
                    continue;
                }
            };
            if let Some((source_path, source_identity)) =
                source_jar_candidates(&path, identity.classifier.as_deref())
                    .into_iter()
                    .filter(|candidate| candidate.is_file())
                    .find_map(|candidate| {
                        scoped_identity(repository_root, reactor, &candidate)
                            .ok()
                            .map(|source_identity| (candidate, source_identity))
                    })
            {
                jars.insert(source_path, source_identity);
            }
            jars.insert(path, identity);
        }
        let root = repository_root.unwrap_or(reactor.root);
        let (index, records) = Self::build_from_jars(
            root,
            jars.into_iter().collect(),
            max_results,
            max_source_bytes,
            resources,
        )?;
        Ok(ScopedIndex {
            index,
            unindexed,
            records,
        })
    }

    fn build_from_jars(
        root: &Path,
        jars: Vec<(PathBuf, JarIdentity)>,
        max_results: usize,
        max_source_bytes: usize,
        resources: BuildResources<'_>,
    ) -> Result<(Self, RecordReuse)> {
        let BuildResources {
            persisted,
            workers,
            memory,
        } = resources;
        let mut index = Self {
            root: root.to_owned(),
            jars: Vec::new(),
            source_jars: HashMap::new(),
            class_locations: HashMap::new(),
            unique_class_count: 0,
            children_by_parent: HashMap::new(),
            artifacts: BTreeMap::new(),
            max_results,
            max_source_bytes,
            stale_reactor_outputs: false,
        };

        let mut budget = ArchiveBudget::configured();
        let mut jars = jars;
        jars.sort_by(|left, right| left.0.cmp(&right.0));
        let mut reuse = RecordReuse::default();
        // One slot per JAR in path order. The persisted records are read on this thread
        // only; what they cannot serve is left to the index workers.
        let mut records = Vec::with_capacity(jars.len());
        let mut pending = Vec::new();
        for (position, (path, identity)) in jars.iter().enumerate() {
            crate::blocking::checkpoint()?;
            let validity = persisted.and_then(|_| persisted::ArtifactValidity::capture(path));
            if let (Some(stored), Some(validity)) = (
                persisted.and_then(|records| records.load(path)),
                validity.as_ref(),
            ) && let Some(record) = persisted::restore(
                &stored,
                path,
                identity,
                validity,
                max_source_bytes,
                &mut budget,
                memory,
            )? {
                reuse.reused.push(path.clone());
                records.push(Some(record));
                continue;
            }
            records.push(None);
            pending.push(PendingJar {
                position,
                path,
                identity,
                validity,
            });
        }
        let cancel = crate::blocking::current_token();
        let built = index_workers::map_in_order(&pending, workers, &cancel, |jar| {
            build_record(jar, budget.for_jar(), max_source_bytes, &cancel, memory)
        })?;
        for (jar, built) in pending.iter().zip(built) {
            let Some((record, fresh)) = built else {
                continue;
            };
            reuse.built += usize::from(jar.validity.is_some());
            reuse.fresh.extend(fresh);
            records[jar.position] = Some(record);
        }
        let mut records = records.into_iter().flatten().collect::<Vec<_>>();
        records.sort_unstable_by(|left, right| left.relative_path.cmp(&right.relative_path));

        // A cancelled job may have skipped jars; its partial records must never become an index.
        crate::blocking::checkpoint()?;
        for record in records {
            let key = record.key.clone();
            let jar_index = index.jars.len();
            let documented =
                documented_classifier(record.classifier.as_deref()).map(|c| c.map(str::to_owned));

            index
                .artifacts
                .entry((key.group_id.clone(), key.artifact_id.clone()))
                .or_default()
                .insert(key.version.clone());
            if let Some(documented) = documented {
                index
                    .source_jars
                    .entry(key)
                    .or_default()
                    .insert(documented, jar_index);
            } else {
                // `classes` holds each name once, so no `(jar, name)` pair repeats.
                for (class_index, class_name) in record.classes.iter().enumerate() {
                    index
                        .class_locations
                        .entry(class_name.to_lowercase())
                        .or_default()
                        .push(ClassEntry {
                            jar: jar_index,
                            class: class_index,
                        });
                }
            }
            index.jars.push(record);
        }
        index.jars.shrink_to_fit();
        index.order_class_locations();
        index.children_by_parent = build_children_by_parent(&index.jars);

        Ok((index, reuse))
    }

    fn order_class_locations(&mut self) {
        let jars = &self.jars;
        let name = |entry: &ClassEntry| jars[entry.jar].classes[entry.class].as_str();
        self.unique_class_count = 0;
        for entries in self.class_locations.values_mut() {
            // Stable, so equal names keep their JAR order.
            entries.sort_by(|left, right| name(left).cmp(name(right)));
            entries.shrink_to_fit();
            self.unique_class_count += entries
                .chunk_by(|left, right| name(left) == name(right))
                .count();
        }
    }

    fn class_name_of(&self, entry: ClassEntry) -> &str {
        &self.jars[entry.jar].classes[entry.class]
    }

    /// The classes that a single-class tool acts on. Among the classes of the selected JARs
    /// whose name equals `query` ignoring letter case, these are the ones spelled exactly
    /// like `query`, otherwise all of them when they share one spelling.
    fn resolve_class(
        &self,
        query: &str,
        jar_selector: Option<&str>,
        version: Option<&str>,
    ) -> Result<Vec<(&JarRecord, &str)>, AmbiguousClassName> {
        let mut classes = self
            .class_locations
            .get(&query.to_lowercase())
            .into_iter()
            .flatten()
            .map(|entry| (&self.jars[entry.jar], self.class_name_of(*entry)))
            .filter(|(jar, _)| {
                jar_selector.is_none_or(|selector| matches_selector(jar, selector))
                    && version.is_none_or(|expected| jar.key.version == expected)
            })
            .collect::<Vec<_>>();
        if classes.iter().any(|(_, name)| *name == query) {
            classes.retain(|(_, name)| *name == query);
            return Ok(classes);
        }
        // The entries are ordered by name, so equal names are adjacent.
        let mut candidates = classes.iter().map(|(_, name)| *name).collect::<Vec<_>>();
        candidates.dedup();
        if candidates.len() > 1 {
            let omitted = candidates.len().saturating_sub(self.max_results);
            candidates.truncate(self.max_results);
            return Err(AmbiguousClassName {
                candidates: candidates.into_iter().map(str::to_owned).collect(),
                omitted,
            });
        }
        Ok(classes)
    }

    pub fn mark_stale_reactor_outputs(&mut self) {
        self.stale_reactor_outputs = true;
    }

    pub fn has_stale_reactor_outputs(&self) -> bool {
        self.stale_reactor_outputs
    }

    pub fn stats(&self) -> IndexStats {
        IndexStats {
            jar_count: self.jars.len() - self.source_jar_count(),
            source_jar_count: self.source_jar_count(),
            class_count: self
                .jars
                .iter()
                .filter(|jar| !jar.is_source())
                .map(|jar| jar.classes.len())
                .sum(),
            unique_class_count: self.unique_class_count,
            artifact_count: self.artifacts.len(),
            skipped_classes: self.jars.iter().map(|jar| jar.skipped_classes).sum(),
            skipped_oversized_classes: self
                .jars
                .iter()
                .map(|jar| jar.skipped_oversized_classes)
                .sum(),
            duplicate_entries: self.jars.iter().map(|jar| jar.duplicate_entries).sum(),
            unaddressable_entries: self.jars.iter().map(|jar| jar.unaddressable_entries).sum(),
            stale_reactor_outputs: self.stale_reactor_outputs,
        }
    }

    pub fn search_classes(&self, query: &str, limit: Option<usize>) -> Vec<ClassLocation> {
        let spelling = query.trim();
        let query = spelling.to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let limit = self.limit(limit);
        let mut names = self
            .class_locations
            .keys()
            .filter(|name| name.contains(&query))
            .collect::<Vec<_>>();
        names.sort_by_key(|name| {
            (
                if name.as_str() == query { 0 } else { 1 },
                name.len(),
                *name,
            )
        });

        let mut matches = Vec::new();
        for name in names {
            let entries = &self.class_locations[name];
            let spelled_as_queried = |entry: &&ClassEntry| self.class_name_of(**entry) == spelling;
            let exact = entries.iter().filter(spelled_as_queried);
            let others = entries.iter().filter(|entry| !spelled_as_queried(entry));
            for entry in exact.chain(others) {
                matches.push(ClassLocation {
                    class_name: self.class_name_of(*entry).to_owned(),
                    jar: self.summary(&self.jars[entry.jar]),
                });
                if matches.len() == limit {
                    return matches;
                }
            }
        }
        matches
    }

    pub fn search_jars(&self, query: &str, limit: Option<usize>) -> Vec<JarSummary> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let limit = self.limit(limit);
        self.jars
            .iter()
            .filter(|jar| {
                jar.coordinate().to_lowercase().contains(&query)
                    || jar.relative_path.to_lowercase().contains(&query)
            })
            .take(limit)
            .map(|jar| self.summary(jar))
            .collect()
    }

    pub fn search_entries(
        &self,
        query: &str,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<EntryMatch> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let limit = self.limit(limit);
        let mut matches = Vec::new();
        for jar in self.selected_jars(jar_selector) {
            for entry in &jar.entries {
                if entry.to_lowercase().contains(&query) {
                    matches.push(EntryMatch {
                        entry: entry.clone(),
                        jar: self.summary(jar),
                    });
                    if matches.len() == limit {
                        return matches;
                    }
                }
            }
        }
        matches
    }

    pub fn list_classes(
        &self,
        jar_selector: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Vec<ClassList> {
        let limit = self.limit(limit);
        self.selected_jars(Some(jar_selector))
            .into_iter()
            .filter(|jar| !jar.is_source())
            .map(|jar| ClassList {
                jar: self.summary(jar),
                total: jar.classes.len(),
                offset,
                classes: jar
                    .classes
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .cloned()
                    .collect(),
            })
            .collect()
    }

    pub fn artifact_versions(
        &self,
        artifact_id: &str,
        group_id: Option<&str>,
    ) -> BTreeMap<String, Vec<String>> {
        let artifact_id = artifact_id.trim();
        self.artifacts
            .iter()
            .filter(|((group, artifact), _)| {
                artifact.eq_ignore_ascii_case(artifact_id)
                    && group_id.is_none_or(|expected| group.eq_ignore_ascii_case(expected.trim()))
            })
            .map(|((group, artifact), versions)| {
                (
                    format!("{group}:{artifact}"),
                    versions.iter().cloned().collect(),
                )
            })
            .collect()
    }

    pub fn class_source(
        &self,
        class_name: &str,
        jar_selector: Option<&str>,
        version: Option<&str>,
    ) -> Result<Vec<SourceResult>> {
        self.class_source_within(
            class_name,
            jar_selector,
            version,
            &mut SourceBudgets::configured(),
        )
    }

    fn class_source_within(
        &self,
        class_name: &str,
        jar_selector: Option<&str>,
        version: Option<&str>,
        budgets: &mut SourceBudgets,
    ) -> Result<Vec<SourceResult>> {
        let normalized = normalize_class_query(class_name);
        let mut results = Vec::new();
        for (binary, class_name) in self.resolve_class(&normalized, jar_selector, version)? {
            let Some(source_index) = self.source_jar_of(binary) else {
                continue;
            };
            let source_jar = &self.jars[source_index];
            let names = binary.source_entry_names(class_name);
            if let Some((entry, source, truncated)) = read_source(
                &source_jar.path,
                &names,
                self.max_source_bytes,
                budgets.of(source_index, &source_jar.path),
            )? {
                results.push(SourceResult {
                    class_name: class_name.to_owned(),
                    source_jar: self.summary(source_jar),
                    entry,
                    source,
                    truncated,
                });
            }
        }
        Ok(results)
    }

    pub fn jar_entry(&self, jar_selector: &str, entry_path: &str) -> Result<Vec<JarEntryContent>> {
        let requested = entry_path.replace('\\', "/");
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        // A listed name may itself start or end with white space (CP437 decodes the byte
        // 0xFF to a no-break space), so the exact request wins over the trimmed one.
        let jars = self.selected_jars(Some(jar_selector));
        let exact = jars
            .iter()
            .any(|jar| jar.entries.binary_search(&requested).is_ok());
        let entry_path = if exact { requested.as_str() } else { trimmed };
        // What the listing leaves out is not read either.
        if !is_addressable(entry_path) {
            return Ok(Vec::new());
        }

        jars.into_iter()
            .filter_map(
                |jar| match read_jar_entry(&jar.path, entry_path, self.max_source_bytes) {
                    Ok(Some(content)) => Some(Ok(JarEntryContent {
                        jar: self.summary(jar),
                        entry: entry_path.to_owned(),
                        content_kind: content.kind,
                        text: content.text,
                        bytes: content.bytes,
                        original_size: content.original_size,
                        truncated: content.truncated,
                    })),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                },
            )
            .collect()
    }

    pub fn pom_descriptor(&self, coordinate: &str) -> Result<PomDescriptorLookup> {
        Self::pom_descriptor_at(&self.root, coordinate)
    }

    pub fn pom_descriptor_at(root: &Path, coordinate: &str) -> Result<PomDescriptorLookup> {
        let key = parse_exact_coordinate(coordinate)?;
        let coordinate = format!("{}:{}:{}", key.group_id, key.artifact_id, key.version);
        let pom_name = format!("{}-{}.pom", key.artifact_id, key.version);
        let Some(path) = contained_artifact_path(root, &key, Some(&pom_name))? else {
            return Ok(PomDescriptorLookup {
                coordinate,
                found: false,
                descriptor: None,
            });
        };

        let xml = crate::config::read_bounded_xml(&path).map_err(|error| {
            let operation = if error.is::<quick_xml::Error>() {
                "parse"
            } else {
                "read"
            };
            anyhow::anyhow!("cannot {operation} POM for {coordinate}: {error:#}")
        })?;
        let raw: RawPomProject = quick_xml::de::from_str(&xml)
            .with_context(|| format!("cannot parse POM for {coordinate}"))?;
        let descriptor = PomDescriptor::from_raw(coordinate.clone(), raw);
        Ok(PomDescriptorLookup {
            coordinate,
            found: true,
            descriptor: Some(descriptor),
        })
    }

    pub fn describe_class(
        &self,
        class_name: &str,
        jar_selector: Option<&str>,
        version: Option<&str>,
        public_only: bool,
    ) -> Result<Vec<ClassDescription>> {
        let normalized = normalize_class_query(class_name);
        self.resolve_class(&normalized, jar_selector, version)?
            .into_iter()
            .map(|(jar, class_name)| {
                read_class_description(
                    jar,
                    self.summary(jar),
                    class_name,
                    self.max_source_bytes,
                    public_only,
                )
            })
            .collect()
    }

    pub fn artifact_health(&self, coordinate: &str) -> Result<ArtifactHealth> {
        Self::artifact_health_at(&self.root, coordinate, self.max_source_bytes)
    }

    pub fn artifact_health_at(
        root: &Path,
        coordinate: &str,
        max_source_bytes: usize,
    ) -> Result<ArtifactHealth> {
        let key = parse_exact_coordinate(coordinate)?;
        let coordinate = format!("{}:{}:{}", key.group_id, key.artifact_id, key.version);
        let directory = contained_artifact_path(root, &key, None)?.filter(|path| path.is_dir());
        let Some(directory) = directory else {
            return Ok(ArtifactHealth {
                coordinate,
                found: false,
                snapshot: key.version.ends_with("-SNAPSHOT"),
                files: Vec::new(),
                checksums: Vec::new(),
                last_updated_markers: Vec::new(),
                repository_ids: Vec::new(),
            });
        };

        let mut files = Vec::new();
        let mut checksums = Vec::new();
        let mut last_updated_markers = Vec::new();
        let mut repository_ids = BTreeSet::new();
        for entry in std::fs::read_dir(&directory)
            .with_context(|| format!("cannot inspect local artifact {coordinate}"))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if is_checksum_file(&file_name) {
                checksums.push(file_name);
            } else if file_name.ends_with(".lastUpdated") {
                last_updated_markers.push(file_name);
            } else if file_name == "_remote.repositories" {
                for line in std::fs::read_to_string(entry.path())?.lines() {
                    if line.trim_start().starts_with('#') {
                        continue;
                    }
                    if let Some((_, repository)) = line.split_once('>')
                        && let Some((repository_id, _)) = repository.split_once('=')
                        && !repository_id.trim().is_empty()
                    {
                        repository_ids.insert(repository_id.trim().to_owned());
                    }
                }
            } else if let Some(mut status) = artifact_file_status(&key, &file_name, &entry.path()) {
                if status.kind == "jar"
                    && documented_classifier(status.classifier.as_deref()).is_none()
                {
                    status.skipped_oversized_classes =
                        count_oversized_classes(&entry.path(), max_source_bytes)?;
                }
                files.push(status);
            }
        }
        files.sort();
        checksums.sort();
        last_updated_markers.sort();
        Ok(ArtifactHealth {
            coordinate,
            found: true,
            snapshot: key.version.ends_with("-SNAPSHOT"),
            files,
            checksums,
            last_updated_markers,
            repository_ids: repository_ids.into_iter().collect(),
        })
    }

    pub fn search_class_members(
        &self,
        query: &str,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<ClassMemberMatch>> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let jars = self
            .selected_jars(jar_selector)
            .into_iter()
            .filter(|jar| !jar.is_source())
            .collect::<Vec<_>>();
        let coordinates = jars.iter().map(|jar| jar.coordinate()).collect::<Vec<_>>();
        let mut matches = FirstMemberMatches::new(self.limit(limit));
        for (position, &jar) in jars.iter().enumerate() {
            crate::blocking::checkpoint()?;
            if jar.classes.is_empty() {
                continue;
            }
            let mut archive = match ClassArchive::open(&jar.path) {
                Ok(archive) => archive,
                Err(error) => {
                    tracing::warn!(
                        reason = %"unreadable_archive",
                        error_kind = %crate::log_safety::error_category(&error),
                        "skipping unreadable class archive"
                    );
                    continue;
                }
            };
            let scanned_jar = (coordinates[position].as_str(), position);
            for class_name in &jar.classes {
                crate::blocking::checkpoint()?;
                note_scanned_unit();
                let description = match read_class_description_from(
                    &mut archive,
                    jar,
                    JarSummary::default(),
                    class_name,
                    self.max_source_bytes,
                    false,
                ) {
                    Ok(description) => description,
                    Err(error) if error.is::<ArchiveLimit>() => return Err(error),
                    Err(error) => {
                        tracing::warn!(
                            reason = %"unreadable_class",
                            error_kind = %crate::log_safety::error_category(&error),
                            "skipping unreadable class metadata"
                        );
                        continue;
                    }
                };
                collect_member_matches(&description, &query, &mut |kind, name, signature| {
                    matches.offer(scanned_jar, &description.class_name, kind, name, signature);
                });
            }
        }
        crate::blocking::checkpoint()?;
        Ok(matches
            .into_ordered()
            .into_iter()
            .map(|found| ClassMemberMatch {
                class_name: found.class_name,
                kind: found.kind,
                name: found.name,
                signature: found.signature,
                jar: self.summary(jars[found.jar]),
            })
            .collect())
    }

    /// Compares the public and protected class API of two exact binary JAR versions read
    /// directly from the repository `root`. Only those two files are opened, so neither
    /// version needs to be on a project classpath or in any index.
    pub fn compare_artifact_api_at(
        root: &Path,
        max_source_bytes: usize,
        group_id: &str,
        artifact_id: &str,
        previous_version: &str,
        current_version: &str,
    ) -> Result<ArtifactApiDiff> {
        let previous_coordinate = format!("{group_id}:{artifact_id}:{previous_version}");
        let current_coordinate = format!("{group_id}:{artifact_id}:{current_version}");
        let previous_key = parse_exact_coordinate(&previous_coordinate)?;
        let current_key = parse_exact_coordinate(&current_coordinate)?;
        let previous_path = exact_binary_jar_path(root, &previous_key)?;
        let current_path = exact_binary_jar_path(root, &current_key)?;
        let mut budget = ArchiveBudget::configured();
        let previous_api = public_class_api(
            root,
            &previous_path,
            previous_key,
            &mut budget,
            max_source_bytes,
        )?;
        let current_api = public_class_api(
            root,
            &current_path,
            current_key,
            &mut budget,
            max_source_bytes,
        )?;

        let added_classes = current_api
            .keys()
            .filter(|class_name| !previous_api.contains_key(*class_name))
            .cloned()
            .collect::<Vec<_>>();
        let removed_classes = previous_api
            .keys()
            .filter(|class_name| !current_api.contains_key(*class_name))
            .cloned()
            .collect::<Vec<_>>();
        let mut changed_classes = Vec::new();
        for (class_name, previous_class) in &previous_api {
            let Some(current_class) = current_api.get(class_name) else {
                continue;
            };
            let previous_members = api_members(previous_class);
            let current_members = api_members(current_class);
            let added_members = current_members
                .keys()
                .filter(|member| !previous_members.contains_key(*member))
                .map(|(member, _)| member.clone())
                .collect::<Vec<_>>();
            let removed_members = previous_members
                .keys()
                .filter(|member| !current_members.contains_key(*member))
                .map(|(member, _)| member.clone())
                .collect::<Vec<_>>();
            let previous_interfaces = previous_class
                .interfaces
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            let current_interfaces = current_class
                .interfaces
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            let added_interfaces = current_interfaces
                .difference(&previous_interfaces)
                .cloned()
                .collect::<Vec<_>>();
            let removed_interfaces = previous_interfaces
                .difference(&current_interfaces)
                .cloned()
                .collect::<Vec<_>>();
            let changes = api_changes(
                previous_class,
                current_class,
                &previous_members,
                &current_members,
            );
            if added_members.is_empty()
                && removed_members.is_empty()
                && added_interfaces.is_empty()
                && removed_interfaces.is_empty()
                && changes.is_empty()
                && previous_class.super_class == current_class.super_class
            {
                continue;
            }
            changed_classes.push(ClassApiChange {
                class_name: class_name.clone(),
                added_members,
                removed_members,
                previous_super_class: previous_class.super_class.clone(),
                current_super_class: current_class.super_class.clone(),
                added_interfaces,
                removed_interfaces,
                changes,
            });
        }

        Ok(ArtifactApiDiff {
            group_id: group_id.to_owned(),
            artifact_id: artifact_id.to_owned(),
            previous_version: previous_version.to_owned(),
            current_version: current_version.to_owned(),
            added_classes,
            removed_classes,
            changed_classes,
        })
    }

    pub fn search_jar_content(
        &self,
        query: &str,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Result<JarContentSearch> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(JarContentSearch {
                results: Vec::new(),
                incomplete: false,
                scanned_bytes: 0,
            });
        }
        let limit = self.limit(limit);
        let total_budget = self.max_source_bytes.saturating_mul(self.max_results);
        let mut results = Vec::new();
        let mut scanned_bytes = 0usize;
        let mut incomplete = false;
        'jars: for jar in self
            .selected_jars(jar_selector)
            .into_iter()
            .filter(|jar| !jar.is_source())
        {
            let mut archive = ClassArchive::open(&jar.path)?;
            for entry_path in jar.entries.iter().filter(|entry| is_text_resource(entry)) {
                crate::blocking::checkpoint()?;
                let mut entry = archive.indexed_entry(entry_path)?;
                let declared_size = usize::try_from(entry.size()).unwrap_or(usize::MAX);
                if declared_size > self.max_source_bytes
                    || scanned_bytes.saturating_add(declared_size) > total_budget
                {
                    incomplete = true;
                    if scanned_bytes.saturating_add(declared_size) > total_budget {
                        break 'jars;
                    }
                    continue;
                }
                let mut bytes = Vec::with_capacity(declared_size);
                entry.read_bounded(self.max_source_bytes, &mut bytes)?;
                scanned_bytes = scanned_bytes.saturating_add(bytes.len());
                if bytes.len() > self.max_source_bytes {
                    // A class directory file grew after its size was read.
                    incomplete = true;
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                if let Some((line, context)) = matching_context(&text, &query) {
                    results.push(JarContentMatch {
                        jar: self.summary(jar),
                        entry: entry_path.clone(),
                        line,
                        context,
                    });
                    if results.len() == limit {
                        incomplete = true;
                        break 'jars;
                    }
                }
            }
        }
        Ok(JarContentSearch {
            results,
            incomplete,
            scanned_bytes,
        })
    }

    pub fn search_type_hierarchy(
        &self,
        type_name: &str,
        transitive: bool,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<TypeHierarchyMatch>, Cancelled> {
        let root = normalize_class_query(type_name);
        if root.is_empty() {
            return Ok(Vec::new());
        }
        let limit = self.limit(limit);
        let selected = self
            .jars
            .iter()
            .map(|jar| jar_selector.is_none_or(|selector| matches_selector(jar, selector)))
            .collect::<Vec<_>>();
        // Breadth first; `nodes` is both the queue and the parent links of the paths.
        let mut nodes = vec![HierarchyNode {
            name: &root,
            previous: None,
        }];
        let mut next = 0;
        let mut examined = 0usize;
        let mut walked_parents = HashSet::new();
        let mut hits = Vec::new();
        'walk: while let Some(parent) = nodes.get(next).map(|node| node.name) {
            if next.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                crate::blocking::checkpoint()?;
            }
            // A parent that another path reached before adds no edge.
            let children = self
                .children_by_parent
                .get_key_value(&parent.to_ascii_lowercase())
                .filter(|(name, _)| walked_parents.insert(name.as_str()));
            for edge in children.into_iter().flat_map(|(_, edges)| edges) {
                if examined.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                    crate::blocking::checkpoint()?;
                }
                examined += 1;
                note_scanned_unit();
                let jar = &self.jars[edge.jar];
                let class = &jar.class_facts[edge.class];
                let child = jar.fact_string(class.source_class);
                if hierarchy_ancestry(&nodes, next).any(|node| node == child) {
                    continue;
                }
                if !selected[edge.jar] && !transitive {
                    continue;
                }
                nodes.push(HierarchyNode {
                    name: child,
                    previous: Some(next),
                });
                if selected[edge.jar] {
                    hits.push((*edge, nodes.len() - 1));
                    if hits.len() == limit {
                        break 'walk;
                    }
                }
            }
            if !transitive {
                break;
            }
            next += 1;
        }
        Ok(hits
            .into_iter()
            .map(|(edge, node)| {
                let jar = &self.jars[edge.jar];
                let mut path = hierarchy_ancestry(&nodes, node)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                path.reverse();
                TypeHierarchyMatch {
                    type_name: nodes[node].name.to_owned(),
                    jar: self.summary(jar),
                    relation: jar.class_facts[edge.class].parents[edge.parent].relation,
                    depth: path.len() - 1,
                    path,
                }
            })
            .collect())
    }

    /// Searches the sources JARs within an aggregate read budget. Each round splits what is
    /// left of it evenly between the JARs that are not yet read to the end, and what a JAR
    /// leaves of its share passes to the following ones and to the next round.
    pub fn search_source(
        &self,
        query: &str,
        regex: bool,
        case_sensitive: bool,
        jar_selector: Option<&str>,
        context_lines: usize,
        limit: Option<usize>,
    ) -> Result<SourceSearch> {
        let query = query.trim();
        if query.is_empty() {
            bail!("source query must not be empty");
        }
        let matcher = LineMatcher::new(query, regex, case_sensitive)?;
        let context_lines = context_lines.min(10);
        let limit = self.limit(limit);
        let mut budget = self.max_source_bytes.saturating_mul(self.max_results);
        let mut scans = Vec::new();
        for (source_index, jar) in self.jars.iter().enumerate() {
            crate::blocking::checkpoint()?;
            if jar.is_source() && self.source_matches_selector(source_index, jar, jar_selector) {
                scans.extend(SourceScan::new(jar)?);
            }
        }
        let mut found = 0usize;
        let mut scanned_bytes = 0usize;
        let mut advanced = true;
        while advanced && found < limit {
            advanced = false;
            // The JARs of this round that may still use a share of the budget.
            let mut waiting = scans.iter().filter(|scan| !scan.is_finished()).count();
            for scan in scans.iter_mut().filter(|scan| !scan.is_finished()) {
                let share = budget / waiting;
                waiting -= 1;
                if scan.next_cost > share {
                    continue;
                }
                let (next, matches) = (scan.next, scan.matches.len());
                let used =
                    self.scan_source_jar(scan, share, &matcher, context_lines, limit - found)?;
                found += scan.matches.len() - matches;
                budget = budget.saturating_sub(used);
                scanned_bytes = scanned_bytes.saturating_add(used);
                advanced |= scan.next > next;
                if found == limit {
                    break;
                }
            }
        }
        let incomplete = scans.iter().any(SourceScan::is_incomplete);
        let results = scans
            .into_iter()
            .flat_map(|scan| {
                let incomplete = scan.is_incomplete();
                scan.matches.into_iter().map(move |found| SourceMatch {
                    incomplete,
                    ..found
                })
            })
            .collect();
        Ok(SourceSearch {
            results,
            incomplete,
            scanned_bytes,
        })
    }

    /// Reads further entries of one sources JAR until the next one does not fit into `share`
    /// bytes or `room` further matches are collected; returns the bytes searched. `scan.next`
    /// stays at an entry at which the matches fill `room`, so the JAR counts as incomplete.
    fn scan_source_jar(
        &self,
        scan: &mut SourceScan<'_>,
        share: usize,
        matcher: &LineMatcher,
        context_lines: usize,
        room: usize,
    ) -> Result<usize> {
        let source_jar = scan.jar;
        let room = scan.matches.len() + room;
        let mut archive = NamedArchive::open(ArchiveFile::open(&source_jar.path)?)?;
        let mut used = 0usize;
        while let Some(entry_path) = scan.entries.get(scan.next) {
            crate::blocking::checkpoint()?;
            let mut entry = BoundedEntryReader::new(
                ArchiveEntry::Zip(archive.by_name(entry_path)?),
                &mut scan.inflated,
            );
            let declared_size = usize::try_from(entry.size()).unwrap_or(usize::MAX);
            let cost = declared_size.min(self.max_source_bytes);
            if cost > share.saturating_sub(used) {
                scan.next_cost = cost;
                break;
            }
            let mut bytes = Vec::with_capacity(cost);
            entry.read_bounded(self.max_source_bytes, &mut bytes)?;
            let truncated = bytes.len() > self.max_source_bytes;
            scan.truncated |= truncated;
            bytes.truncate(self.max_source_bytes);
            if truncated {
                bytes.truncate(complete_utf8_prefix_len(&bytes));
            }
            used = used.saturating_add(bytes.len());
            let text = String::from_utf8_lossy(&bytes);
            let lines = text.lines().collect::<Vec<_>>();
            for (line_index, line) in lines.iter().enumerate() {
                if !matcher.is_match(line) {
                    continue;
                }
                let start = line_index.saturating_sub(context_lines);
                let end = (line_index + context_lines + 1).min(lines.len());
                scan.matches.push(SourceMatch {
                    source_jar: self.summary(source_jar),
                    entry: (*entry_path).to_owned(),
                    line: line_index + 1,
                    context: lines[start..end].join("\n"),
                    truncated,
                    // Known only when the whole search is over.
                    incomplete: false,
                });
                if scan.matches.len() == room {
                    return Ok(used);
                }
            }
            scan.next += 1;
        }
        Ok(used)
    }

    pub fn get_declaration_source(
        &self,
        class_name: &str,
        member_name: Option<&str>,
        descriptor: Option<&str>,
        jar_selector: Option<&str>,
        version: Option<&str>,
    ) -> Result<DeclarationSourceLookup> {
        self.declaration_source_within(
            class_name,
            member_name,
            descriptor,
            jar_selector,
            version,
            &mut SourceBudgets::configured(),
        )
    }

    fn declaration_source_within(
        &self,
        class_name: &str,
        member_name: Option<&str>,
        descriptor: Option<&str>,
        jar_selector: Option<&str>,
        version: Option<&str>,
        budgets: &mut SourceBudgets,
    ) -> Result<DeclarationSourceLookup> {
        let query = DeclarationQuery {
            class_name,
            member_name,
            descriptor,
            jar_selector,
            version,
        };
        let LocatedDeclarations {
            mut results,
            ambiguous_candidates,
            unresolved,
        } = self.locate_declarations(
            query,
            budgets,
            |located, candidate, slice| located.found(candidate, slice),
            |_, _| Ok(None),
        )?;
        results.sort_by(|left, right| {
            (
                &left.source_jar.coordinate,
                &left.entry,
                left.start_line,
                &left.descriptor,
            )
                .cmp(&(
                    &right.source_jar.coordinate,
                    &right.entry,
                    right.start_line,
                    &right.descriptor,
                ))
        });
        Ok(DeclarationSourceLookup {
            results,
            ambiguous_candidates,
            unresolved,
        })
    }

    /// The documentation comments of the declarations that `get_declaration_source` selects.
    /// A class of an artifact without a sources JAR is documented by its page in the Javadoc
    /// JAR, when there is one.
    pub fn get_declaration_doc(
        &self,
        class_name: &str,
        member_name: Option<&str>,
        descriptor: Option<&str>,
        jar_selector: Option<&str>,
        version: Option<&str>,
    ) -> Result<DeclarationDocLookup> {
        let query = DeclarationQuery {
            class_name,
            member_name,
            descriptor,
            jar_selector,
            version,
        };
        let mut page_budgets = HashMap::new();
        let LocatedDeclarations {
            mut results,
            ambiguous_candidates,
            unresolved,
        } = self.locate_declarations(
            query,
            &mut SourceBudgets::configured(),
            |located, candidate, slice| located.documented(candidate, slice),
            |binary, class_name| match member_name {
                Some(_) => Ok(None),
                None => self.class_page_doc(binary, class_name, &mut page_budgets),
            },
        )?;
        results.sort_by(|left, right| {
            (
                &left.jar.coordinate,
                &left.entry,
                left.declaration_line,
                &left.descriptor,
            )
                .cmp(&(
                    &right.jar.coordinate,
                    &right.entry,
                    right.declaration_line,
                    &right.descriptor,
                ))
        });
        Ok(DeclarationDocLookup {
            results,
            ambiguous_candidates,
            unresolved,
        })
    }

    /// Locates the selected classfile declarations in their sources. `found` turns a located
    /// declaration into a result, and `without_sources` may supply one for a binary JAR
    /// that has no sources JAR.
    fn locate_declarations<T>(
        &self,
        query: DeclarationQuery<'_>,
        budgets: &mut SourceBudgets,
        found: impl Fn(LocatedSource<'_>, DeclarationCandidate, declaration_source::SourceSlice) -> T,
        mut without_sources: impl FnMut(&JarRecord, &str) -> Result<Option<T>>,
    ) -> Result<LocatedDeclarations<T>> {
        let DeclarationQuery {
            class_name,
            member_name,
            descriptor,
            jar_selector,
            version,
        } = query;
        let query = normalize_class_query(class_name);
        let member_name = member_name.map(normalize_member_name);
        let mut results = Vec::new();
        let mut ambiguous_candidates = BTreeSet::new();
        let mut unresolved = Vec::new();
        for (binary, class_name) in self.resolve_class(&query, jar_selector, version)? {
            let Some(source_index) = self.source_jar_of(binary) else {
                results.extend(without_sources(binary, class_name)?);
                continue;
            };
            let candidates = declaration_candidates(
                binary,
                class_name,
                member_name.as_deref(),
                self.max_source_bytes,
            )?;
            let matching = candidates
                .into_iter()
                .filter(|declaration| {
                    descriptor.is_none_or(|expected| {
                        declaration.candidate.descriptor.as_deref() == Some(expected)
                    })
                })
                .collect::<Vec<_>>();
            if member_name.is_some() && descriptor.is_none() && matching.len() > 1 {
                ambiguous_candidates.extend(matching.into_iter().map(|value| value.candidate));
                continue;
            }
            let source_jar = &self.jars[source_index];
            let names = binary.source_entry_names(class_name);
            let Some((entry, source, truncated)) = read_source(
                &source_jar.path,
                &names,
                self.max_source_bytes,
                budgets.of(source_index, &source_jar.path),
            )?
            else {
                unresolved.extend(matching.into_iter().map(|declaration| {
                    LocatedSource {
                        class_name,
                        source_jar: self.summary(source_jar),
                        entry: names.primary(),
                        truncated: false,
                    }
                    .unresolved(
                        declaration.candidate,
                        UnresolvedDeclarationReason::SourceEntryMissing,
                        Vec::new(),
                    )
                }));
                continue;
            };
            let outline = SourceOutline::parse(&source, SourceLanguage::of_entry(&entry));
            for ClassfileDeclaration {
                candidate,
                is_compiler_generated,
            } in matching
            {
                let located = LocatedSource {
                    class_name,
                    source_jar: self.summary(source_jar),
                    entry: &entry,
                    truncated,
                };
                match outline.locate(class_name, &candidate, is_compiler_generated) {
                    SliceOutcome::Found(slice) => results.push(found(located, candidate, slice)),
                    SliceOutcome::Unresolved {
                        reason,
                        candidate_lines,
                    } => unresolved.push(located.unresolved(candidate, reason, candidate_lines)),
                }
            }
        }
        unresolved.sort_by(|left, right| {
            (
                &left.source_jar.coordinate,
                &left.entry,
                left.kind,
                &left.name,
                &left.descriptor,
            )
                .cmp(&(
                    &right.source_jar.coordinate,
                    &right.entry,
                    right.kind,
                    &right.name,
                    &right.descriptor,
                ))
        });
        Ok(LocatedDeclarations {
            results,
            ambiguous_candidates: ambiguous_candidates.into_iter().collect(),
            unresolved,
        })
    }

    /// The documentation of `class_name` from the Javadoc JAR beside `binary`. The JAR is not
    /// part of the index: it is preflighted and read for this call only, and one that links
    /// out of the directory of the binary JAR is not read.
    fn class_page_doc(
        &self,
        binary: &JarRecord,
        class_name: &str,
        budgets: &mut HashMap<PathBuf, ArchiveBudget>,
    ) -> Result<Option<DeclarationDoc>> {
        let Some((classifier, path)) = attached_jar_candidates(
            &binary.path,
            binary.classifier.as_deref(),
            JAVADOC_CLASSIFIER,
            TEST_JAVADOC_CLASSIFIER,
        )
        .into_iter()
        .filter(|(_, candidate)| candidate.is_file())
        .filter_map(|(classifier, candidate)| Some((classifier, candidate.canonicalize().ok()?)))
        .find(|(_, candidate)| candidate.parent() == binary.path.parent()) else {
            return Ok(None);
        };
        let budget = budgets
            .entry(path.clone())
            .or_insert_with(ArchiveBudget::configured);
        let Some(page) =
            javadoc_jar::read_class_page(&path, class_name, self.max_source_bytes, budget)?
        else {
            return Ok(None);
        };
        let file_name = file_label(&path).into_owned();
        let jar = JarSummary {
            coordinate: format!(
                "{}:{}:{}:{}",
                binary.key.group_id, binary.key.artifact_id, binary.key.version, classifier
            ),
            group_id: binary.key.group_id.clone(),
            artifact_id: binary.key.artifact_id.clone(),
            version: binary.key.version.clone(),
            classifier: Some(classifier),
            path: binary.relative_path.rsplit_once('/').map_or_else(
                || file_name.clone(),
                |(parent, _)| format!("{parent}/{file_name}"),
            ),
            class_count: 0,
            entry_count: page.entry_count,
        };
        Ok(Some(DeclarationDoc {
            class_name: class_name.to_owned(),
            kind: DeclarationKind::Class,
            name: class_name.to_owned(),
            descriptor: None,
            source: DocumentationOrigin::JavadocJar,
            jar,
            entry: page.entry,
            documented: !page.text.is_empty(),
            declaration_line: None,
            start_line: None,
            end_line: None,
            doc: (!page.text.is_empty()).then_some(page.text),
            truncated: page.truncated,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_class_references(
        &self,
        class_name: &str,
        direction: ReferenceDirection,
        kind: Option<ClassReferenceKind>,
        member_name: Option<&str>,
        descriptor: Option<&str>,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<ClassReference>, Cancelled> {
        let class_name = normalize_class_query(class_name);
        if class_name.is_empty() {
            return Ok(Vec::new());
        }
        let limit = self.limit(limit);
        let mut hits = Vec::new();
        for (jar_index, jar) in self.jars.iter().enumerate().filter(|(_, jar)| {
            !jar.is_source() && jar_selector.is_none_or(|selector| matches_selector(jar, selector))
        }) {
            for (class_index, class) in jar.class_facts.iter().enumerate() {
                if class_index.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                    crate::blocking::checkpoint()?;
                }
                note_scanned_unit();
                if direction == ReferenceDirection::Outbound
                    && !jar
                        .fact_string(class.source_class)
                        .eq_ignore_ascii_case(&class_name)
                {
                    continue;
                }
                let matching = class
                    .references
                    .iter()
                    .enumerate()
                    .filter(|(_, reference)| {
                        (direction == ReferenceDirection::Outbound
                            || jar
                                .fact_string(reference.target_owner)
                                .eq_ignore_ascii_case(&class_name))
                            && kind.is_none_or(|expected| reference.kind == expected)
                            && member_name.is_none_or(|expected| {
                                reference
                                    .target_name
                                    .is_some_and(|name| jar.fact_string(name) == expected)
                            })
                            && descriptor.is_none_or(|expected| {
                                reference
                                    .target_descriptor
                                    .is_some_and(|value| jar.fact_string(value) == expected)
                            })
                    });
                hits.extend(matching.map(|(reference_index, _)| ReferencePosition {
                    jar: jar_index,
                    class: class_index,
                    reference: reference_index,
                }));
            }
        }
        crate::blocking::checkpoint()?;

        let coordinates = self
            .jars
            .iter()
            .map(JarRecord::coordinate)
            .collect::<Vec<_>>();
        let sort_key = |position: &ReferencePosition| {
            let jar = &self.jars[position.jar];
            let class = &jar.class_facts[position.class];
            let reference = &class.references[position.reference];
            (
                coordinates[position.jar].as_str(),
                jar.fact_string(class.source_class),
                jar.fact_string(reference.target_owner),
                reference.kind,
                reference.target_name.map(|name| jar.fact_string(name)),
                reference
                    .target_descriptor
                    .map(|value| jar.fact_string(value)),
            )
        };
        // The position breaks ties, so the order is total and equal keys keep scan order.
        let order = |left: &ReferencePosition, right: &ReferencePosition| {
            sort_key(left)
                .cmp(&sort_key(right))
                .then_with(|| left.cmp(right))
        };
        if hits.len() > limit {
            hits.select_nth_unstable_by(limit, order);
            hits.truncate(limit);
        }
        hits.sort_unstable_by(order);
        Ok(hits
            .into_iter()
            .map(|position| {
                let jar = &self.jars[position.jar];
                let class = &jar.class_facts[position.class];
                let reference = &class.references[position.reference];
                let target_owner = jar.fact_string(reference.target_owner);
                ClassReference {
                    source_class: jar.fact_string(class.source_class).to_owned(),
                    source_jar: self.summary(jar),
                    target_owner: target_owner.to_owned(),
                    target_name: reference
                        .target_name
                        .map(|value| jar.fact_string(value).to_owned()),
                    target_descriptor: reference
                        .target_descriptor
                        .map(|value| jar.fact_string(value).to_owned()),
                    kind: reference.kind,
                    target_artifacts: self.target_artifacts(target_owner),
                }
            })
            .collect())
    }

    pub fn search_providers(
        &self,
        service: Option<&str>,
        provider: Option<&str>,
        descriptor_kind: Option<ProviderDescriptorKind>,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<ProviderFact> {
        let mut results = self
            .jars
            .iter()
            .filter(|jar| jar_selector.is_none_or(|selector| matches_selector(jar, selector)))
            .flat_map(|jar| {
                jar.providers
                    .iter()
                    .filter(|fact| {
                        service.is_none_or(|value| fact.service.eq_ignore_ascii_case(value.trim()))
                    })
                    .filter(|fact| {
                        provider.is_none_or(|value| {
                            fact.provider.as_deref().is_some_and(|candidate| {
                                candidate.eq_ignore_ascii_case(value.trim())
                            })
                        })
                    })
                    .filter(|fact| descriptor_kind.is_none_or(|kind| fact.descriptor_kind == kind))
                    .map(|fact| ProviderFact {
                        service: fact.service.clone(),
                        provider: fact.provider.clone(),
                        descriptor_kind: fact.descriptor_kind,
                        entry: fact.entry.clone(),
                        jar: self.summary(jar),
                    })
            })
            .collect::<Vec<_>>();
        results.sort_by(|left, right| {
            (
                &left.jar.coordinate,
                left.descriptor_kind,
                &left.service,
                &left.provider,
                &left.entry,
            )
                .cmp(&(
                    &right.jar.coordinate,
                    right.descriptor_kind,
                    &right.service,
                    &right.provider,
                    &right.entry,
                ))
        });
        results.dedup_by(|left, right| left == right);
        results.truncate(self.limit(limit));
        results
    }

    fn target_artifacts(&self, class_name: &str) -> Vec<String> {
        self.class_locations
            .get(&class_name.to_lowercase())
            .into_iter()
            .flatten()
            .map(|entry| self.jars[entry.jar].coordinate())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// The index of the sources JAR of `binary`, following [`source_jar_candidates`]: the one
    /// published for its classifier, otherwise, for a classifier other than `tests`, the one
    /// of the unclassified artifact.
    fn source_jar_of(&self, binary: &JarRecord) -> Option<usize> {
        let by_classifier = self.source_jars.get(&binary.key)?;
        let exact = by_classifier.get(&binary.classifier);
        match binary.classifier.as_deref() {
            None | Some(TESTS_CLASSIFIER) => exact,
            Some(_) => exact.or_else(|| by_classifier.get(&None)),
        }
        .copied()
    }

    fn source_jar_count(&self) -> usize {
        self.source_jars.values().map(HashMap::len).sum()
    }

    /// Whether the sources JAR at `source_index` is selected: directly by `selector`, or as
    /// the sources JAR of a selected binary JAR (see [`Self::source_jar_of`]).
    fn source_matches_selector(
        &self,
        source_index: usize,
        source_jar: &JarRecord,
        selector: Option<&str>,
    ) -> bool {
        selector.is_none_or(|selector| {
            matches_selector(source_jar, selector)
                || self.jars.iter().any(|jar| {
                    jar.key == source_jar.key
                        && !jar.is_source()
                        && matches_selector(jar, selector)
                        && self.source_jar_of(jar) == Some(source_index)
                })
        })
    }

    fn selected_jars(&self, selector: Option<&str>) -> Vec<&JarRecord> {
        self.jars
            .iter()
            .filter(|jar| selector.is_none_or(|value| matches_selector(jar, value)))
            .collect()
    }

    fn limit(&self, requested: Option<usize>) -> usize {
        requested
            .unwrap_or(self.max_results)
            .clamp(1, self.max_results)
    }

    fn summary(&self, jar: &JarRecord) -> JarSummary {
        #[cfg(test)]
        SUMMARIES_BUILT.with(|built| built.set(built.get() + 1));
        jar.summary()
    }
}

impl PomDescriptor {
    fn from_raw(coordinate: String, raw: RawPomProject) -> Self {
        let mut dependencies = convert_dependencies(raw.dependencies);
        let managed = convert_dependencies(raw.dependency_management.dependencies);
        let (mut bom_imports, mut dependency_management): (Vec<_>, Vec<_>) =
            managed.into_iter().partition(|dependency| {
                dependency.r#type.as_deref() == Some("pom")
                    && dependency.scope.as_deref() == Some("import")
            });
        dependencies.sort();
        dependency_management.sort();
        bom_imports.sort();

        Self {
            coordinate,
            group_id: raw.group_id,
            artifact_id: raw.artifact_id,
            version: raw.version,
            packaging: raw.packaging.unwrap_or_else(|| "jar".to_owned()),
            parent: raw.parent.map(|parent| PomCoordinate {
                group_id: Some(parent.group_id),
                artifact_id: parent.artifact_id,
                version: Some(parent.version),
            }),
            properties: crate::redaction::redact_properties(raw.properties),
            dependencies,
            dependency_management,
            bom_imports,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawPomProject {
    group_id: Option<String>,
    #[serde(default)]
    artifact_id: String,
    version: Option<String>,
    packaging: Option<String>,
    parent: Option<RawPomParent>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
    #[serde(default)]
    dependencies: RawPomDependencies,
    #[serde(default)]
    dependency_management: RawPomDependencyManagement,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPomParent {
    group_id: String,
    artifact_id: String,
    version: String,
}

#[derive(Debug, Deserialize, Default)]
struct RawPomDependencies {
    #[serde(rename = "dependency", default)]
    dependencies: Vec<RawPomDependency>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawPomDependencyManagement {
    #[serde(default)]
    dependencies: RawPomDependencies,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPomDependency {
    group_id: String,
    artifact_id: String,
    version: Option<String>,
    #[serde(rename = "type")]
    dependency_type: Option<String>,
    classifier: Option<String>,
    scope: Option<String>,
    optional: Option<String>,
    #[serde(default)]
    exclusions: RawPomExclusions,
}

#[derive(Debug, Deserialize, Default)]
struct RawPomExclusions {
    #[serde(rename = "exclusion", default)]
    exclusions: Vec<RawPomExclusion>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPomExclusion {
    group_id: String,
    artifact_id: String,
}

fn convert_dependencies(raw: RawPomDependencies) -> Vec<PomDependency> {
    raw.dependencies
        .into_iter()
        .map(|dependency| {
            let mut exclusions = dependency
                .exclusions
                .exclusions
                .into_iter()
                .map(|exclusion| PomExclusion {
                    group_id: exclusion.group_id,
                    artifact_id: exclusion.artifact_id,
                })
                .collect::<Vec<_>>();
            exclusions.sort();
            PomDependency {
                group_id: dependency.group_id,
                artifact_id: dependency.artifact_id,
                version: dependency.version,
                r#type: dependency.dependency_type,
                classifier: dependency.classifier,
                scope: dependency.scope,
                optional: dependency.optional.as_deref() == Some("true"),
                exclusions,
            }
        })
        .collect()
}

/// Raised when an exact artifact path would resolve outside the configured repository.
#[derive(Debug)]
pub struct ArtifactOutsideRepository;

impl std::fmt::Display for ArtifactOutsideRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("artifact path resolves outside the configured Maven repository")
    }
}

impl std::error::Error for ArtifactOutsideRepository {}

/// A single-class lookup whose class name matches several names that differ only in letter
/// case and spells none of them exactly.
#[derive(Debug)]
pub struct AmbiguousClassName {
    /// The first matching names in name order, at most `MAX_RESULTS`.
    candidates: Vec<String>,
    omitted: usize,
}

impl std::fmt::Display for AmbiguousClassName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ambiguous class_name: several classes differ only in letter case; \
             use one of these exact names: {}",
            self.candidates.join(", ")
        )?;
        if self.omitted > 0 {
            write!(f, " (and {} more)", self.omitted)?;
        }
        Ok(())
    }
}

impl std::error::Error for AmbiguousClassName {}

fn parse_exact_coordinate(coordinate: &str) -> Result<ArtifactKey> {
    let parts = coordinate.trim().split(':').collect::<Vec<_>>();
    if parts.len() != 3
        || parts.iter().any(|part| {
            part.is_empty()
                || part.contains(['/', '\\', '\0'])
                || *part == "."
                || *part == ".."
                || part.contains("..")
        })
        || parts[0].split('.').any(str::is_empty)
    {
        bail!("coordinate must use exact groupId:artifactId:version form");
    }
    Ok(ArtifactKey {
        group_id: parts[0].to_owned(),
        artifact_id: parts[1].to_owned(),
        version: parts[2].to_owned(),
    })
}

/// Resolves an exact artifact directory (or file inside it) beneath the repository,
/// following every existing component and rejecting any that leaves the canonical
/// repository root. Returns `None` when the path does not exist.
fn contained_artifact_path(
    root: &Path,
    key: &ArtifactKey,
    file_name: Option<&str>,
) -> Result<Option<PathBuf>> {
    let canonical_root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("cannot access local Maven repository"),
    };
    let mut current = canonical_root.clone();
    let components = key
        .group_id
        .split('.')
        .chain([key.artifact_id.as_str(), key.version.as_str()])
        .chain(file_name);
    for component in components {
        let next = current.join(component);
        let metadata = match next.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => bail!("cannot inspect local artifact path"),
        };
        match next.canonicalize() {
            Ok(resolved) if resolved.starts_with(&canonical_root) => current = resolved,
            Ok(_) => return Err(ArtifactOutsideRepository.into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if metadata.file_type().is_symlink() {
                    ensure_dangling_symlink_contained(&next, &canonical_root)?;
                }
                return Ok(None);
            }
            Err(_) => bail!("cannot inspect local artifact path"),
        }
    }
    Ok(Some(current))
}

/// Maximum symlink hops followed for a dangling link, mirroring the usual OS limit.
const MAX_SYMLINK_HOPS: usize = 40;

/// Follows a dangling symlink chain to the deepest existing ancestor of its final
/// target and rejects it unless that ancestor resolves inside the repository, so an
/// outward link is never reported as an absent artifact.
fn ensure_dangling_symlink_contained(link: &Path, canonical_root: &Path) -> Result<()> {
    let mut link = link.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        let target = std::fs::read_link(&link)
            .map_err(|_| anyhow::anyhow!("cannot inspect local artifact path"))?;
        let target = link.parent().unwrap_or(canonical_root).join(target);
        let mut existing = target.as_path();
        let metadata = loop {
            match existing.symlink_metadata() {
                Ok(metadata) => break metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    existing = existing.parent().ok_or(ArtifactOutsideRepository)?;
                }
                Err(_) => bail!("cannot inspect local artifact path"),
            }
        };
        match existing.canonicalize() {
            Ok(resolved) if resolved.starts_with(canonical_root) => return Ok(()),
            Ok(_) => return Err(ArtifactOutsideRepository.into()),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && metadata.file_type().is_symlink() =>
            {
                link = existing.to_path_buf();
            }
            Err(_) => bail!("cannot inspect local artifact path"),
        }
    }
    Err(ArtifactOutsideRepository.into())
}

pub fn validate_exact_coordinate(coordinate: &str) -> Result<()> {
    parse_exact_coordinate(coordinate).map(|_| ())
}

/// Resolves the unclassified binary JAR of one exact version below the repository,
/// applying the shared containment rule. A version without a regular JAR file is an
/// explicit error, never an empty API.
fn exact_binary_jar_path(root: &Path, key: &ArtifactKey) -> Result<PathBuf> {
    let jar_name = format!("{}-{}.jar", key.artifact_id, key.version);
    contained_artifact_path(root, key, Some(&jar_name))?
        .filter(|path| path.is_file())
        .with_context(|| {
            format!(
                "binary artifact version is not locally available: {}:{}:{}",
                key.group_id, key.artifact_id, key.version
            )
        })
}

/// Reads the public and protected classes of one repository JAR through a single archive handle, under
/// the shared archive budget and the multi-release class selection of the index.
fn public_class_api(
    root: &Path,
    path: &Path,
    key: ArtifactKey,
    budget: &mut ArchiveBudget,
    max_source_bytes: usize,
) -> Result<BTreeMap<String, ClassDescription>> {
    // The ZIP reader accepts archives the preflight cannot verify (the indexer skips them),
    // so any preflight failure is an error: no archive is read outside the budget.
    let cancel = crate::blocking::current_token();
    let file = preflight_archive(path, budget, &cancel).map_err(|error| {
        if error.is::<ArchiveLimit>() || error.is::<Cancelled>() {
            error
        } else {
            error.context("invalid ZIP/JAR")
        }
    })?;
    let mut archive = ClassArchive::open_zip(path, file)?;
    archive.limit_to(path, budget);
    let JarIndex {
        classes,
        entries,
        class_entries,
        multi_release,
        duplicate_entries,
        unaddressable_entries,
    } = read_jar_index_from(&mut archive)?;
    let jar = JarRecord {
        key,
        classifier: None,
        relative_path: relative_slash_path(root, path),
        path: path.to_owned(),
        classes,
        entries,
        class_entries,
        multi_release,
        fact_strings: Vec::new(),
        class_facts: Vec::new(),
        providers: Vec::new(),
        skipped_classes: 0,
        skipped_oversized_classes: 0,
        duplicate_entries,
        unaddressable_entries,
    };
    let mut api = BTreeMap::new();
    for class_name in &jar.classes {
        crate::blocking::checkpoint()?;
        let description = read_class_description_from(
            &mut archive,
            &jar,
            jar.summary(),
            class_name,
            max_source_bytes,
            false,
        )?;
        if is_api_visibility(&description.visibility) {
            api.insert(description.class_name.clone(), description);
        }
    }
    budget.charge_inflated(&archive);
    Ok(api)
}

/// One JAR or class directory that the index workers have to read.
struct PendingJar<'a> {
    /// Its place in path order.
    position: usize,
    path: &'a Path,
    identity: &'a JarIdentity,
    validity: Option<persisted::ArtifactValidity>,
}

/// A freshly built record with what is needed to persist it; `None` for a skipped JAR.
fn build_record(
    jar: &PendingJar<'_>,
    mut budget: ArchiveBudget,
    max_entry_bytes: usize,
    cancel: &CancellationToken,
    memory: &dyn BuildMemory,
) -> Result<Option<(JarRecord, Option<FreshRecord>)>> {
    let Some(record) = load_jar_record(
        jar.path,
        jar.identity.clone(),
        max_entry_bytes,
        &mut budget,
        cancel,
        memory,
    )?
    else {
        return Ok(None);
    };
    let fresh = jar
        .validity
        .clone()
        .and_then(|validity| FreshRecord::settled(jar.path, validity, budget.charged));
    Ok(Some((record, fresh)))
}

/// Reads one artifact in one pass: the preflight, the entry index and the class facts.
/// A malformed or unreadable archive is skipped; a resource limit is an error.
fn load_jar_record(
    path: &Path,
    identity: JarIdentity,
    max_entry_bytes: usize,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
    memory: &dyn BuildMemory,
) -> Result<Option<JarRecord>> {
    crate::blocking::checkpoint_token(cancel)?;
    let JarIdentity {
        key,
        classifier,
        relative_path,
    } = identity;
    let preflight = if path.is_dir() {
        preflight_directory(path, budget, cancel).map(|()| None)
    } else {
        preflight_archive(path, budget, cancel).map(Some)
    };
    let file = match preflight {
        Ok(file) => file,
        Err(error) if error.is::<ArchiveLimit>() || error.is::<Cancelled>() => return Err(error),
        Err(error) => {
            tracing::warn!(
                reason = %"malformed_archive",
                error_kind = %crate::log_safety::error_category(&error),
                "skipping malformed jar"
            );
            return Ok(None);
        }
    };
    crate::blocking::checkpoint_token(cancel)?;
    // Claimed before the entry names are collected.
    let mut claim = Claim::new(
        memory,
        memory::preflight_bound(
            path,
            budget.charged.entries as u64,
            budget.decoded_name_bytes,
        ),
    )?;
    let opened = match file {
        Some(file) => ClassArchive::open_zip(path, file),
        None => ClassArchive::open(path),
    }
    .and_then(|mut archive| {
        archive.limit_to(path, budget);
        let content = read_jar_index_from(&mut archive)?;
        Ok((archive, content))
    });
    let (
        mut archive,
        JarIndex {
            classes,
            entries,
            class_entries,
            multi_release,
            duplicate_entries,
            unaddressable_entries,
        },
    ) = match opened {
        Ok(opened) => opened,
        Err(error) if error.is::<ArchiveLimit>() => return Err(error),
        Err(error) => {
            tracing::warn!(
                reason = %"unreadable_archive",
                error_kind = %crate::log_safety::error_category(&error),
                "skipping unreadable jar"
            );
            return Ok(None);
        }
    };
    // Sources and other documented JARs have no class loop that would observe it.
    crate::blocking::checkpoint_token(cancel)?;
    let JarFacts {
        class_facts,
        providers,
        fact_strings,
        skipped_classes,
        skipped_oversized_classes,
    } = if documented_classifier(classifier.as_deref()).is_some() {
        JarFacts::default()
    } else {
        collect_jar_facts(
            &mut archive,
            &entries,
            &class_entries,
            max_entry_bytes,
            cancel,
            &mut claim,
        )?
    };
    budget.charge_inflated(&archive);
    let mut record = JarRecord {
        key,
        classifier,
        relative_path,
        path: path.to_owned(),
        classes,
        entries,
        class_entries,
        multi_release,
        fact_strings,
        class_facts,
        providers,
        skipped_classes,
        skipped_oversized_classes,
        duplicate_entries,
        unaddressable_entries,
    };
    record.compact();
    claim.settle(memory::jar_bytes(&record))?;
    Ok(Some(record))
}

/// Public errors name an archive by its file name only, never by its absolute host path; logs
/// do not name it at all.
fn file_label(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .map_or(std::borrow::Cow::Borrowed("<unnamed>"), |name| {
            name.to_string_lossy()
        })
}

fn collect_repository_jars(root: &Path) -> Vec<PathBuf> {
    let mut jar_paths = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    reason = %"unreadable_entry",
                    error_kind = %error.io_error().map_or("symbolic_link_loop", |error| {
                        crate::log_safety::io_error_category(error.kind())
                    }),
                    "unable to inspect repository entry"
                );
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_file()
            || path.extension().and_then(|value| value.to_str()) != Some("jar")
        {
            continue;
        }
        jar_paths.push(path.to_owned());
    }
    jar_paths
}

fn repository_identity(root: &Path, path: &Path) -> Option<JarIdentity> {
    let Some((key, classifier)) = parse_coordinate(root, path) else {
        tracing::debug!(reason = %"outside_maven_layout", "skipping jar");
        return None;
    };
    Some(JarIdentity {
        key,
        classifier,
        relative_path: relative_slash_path(root, path),
    })
}

/// `path` as written from `root`, both absolute and without `.` or `..` components: a path
/// outside `root` starts with `../`.
pub(crate) fn relative_slash_path(root: &Path, path: &Path) -> String {
    let shared = root
        .components()
        .zip(path.components())
        .take_while(|(left, right)| left == right)
        .count();
    root.components()
        .skip(shared)
        .map(|_| Component::ParentDir)
        .chain(path.components().skip(shared))
        .collect::<PathBuf>()
        .to_string_lossy()
        .replace('\\', "/")
}

fn scoped_identity(
    repository_root: Option<&Path>,
    reactor: &ReactorLayout<'_>,
    path: &Path,
) -> Result<JarIdentity, UnindexedReason> {
    if let Some(repository_root) = repository_root
        && path.starts_with(repository_root)
    {
        return repository_identity(repository_root, path)
            .ok_or(UnindexedReason::NotMavenRepositoryLayout);
    }
    let Some(module_pom) = reactor.output_module(path) else {
        return Err(UnindexedReason::OutsideRepositoryAndReactor);
    };
    reactor_identity(reactor, &module_pom, path).ok_or(UnindexedReason::UnresolvedReactorCoordinate)
}

/// The project root and its reactor modules, as discovered from the POMs: each module is its
/// directory, or its POM file when that is not the directory's `pom.xml`. A module may lie
/// outside the root.
#[derive(Debug, Clone, Copy)]
pub struct ReactorLayout<'a> {
    pub root: &'a Path,
    pub modules: &'a [PathBuf],
}

impl ReactorLayout<'_> {
    /// The POM of the innermost module whose `target` build directory contains `path`. A
    /// directory's `pom.xml` wins over other POM files of the same directory.
    pub(crate) fn output_module(&self, path: &Path) -> Option<PathBuf> {
        self.modules
            .iter()
            .filter_map(|module| {
                let is_pom_file =
                    module.extension().is_some_and(|value| value == "xml") && module.is_file();
                let (directory, pom) = if is_pom_file {
                    (module.parent()?, module.clone())
                } else {
                    (module.as_path(), module.join("pom.xml"))
                };
                path.starts_with(directory.join("target"))
                    .then(|| ((directory.components().count(), !is_pom_file), pom))
            })
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, pom)| pom)
    }

    /// Whether `pom` is the root's or that of a module directory, so it may be read.
    fn holds(&self, pom: &Path) -> bool {
        pom.starts_with(self.root)
            || self
                .modules
                .iter()
                .any(|module| pom.parent() == Some(module.as_path()) || pom == module)
    }
}

/// A project index together with the selected classpath entries it could not include.
#[derive(Debug)]
pub struct ScopedIndex {
    pub index: MavenIndex,
    pub unindexed: Vec<UnindexedClasspathEntry>,
    pub records: RecordReuse,
}

/// How a build used the persisted records: how many it reused, how many it read from the
/// archives, and which of the latter may be persisted.
#[derive(Debug, Default)]
pub struct RecordReuse {
    pub reused: Vec<PathBuf>,
    pub built: usize,
    pub fresh: Vec<FreshRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnindexedClasspathEntry {
    pub path: PathBuf,
    pub reason: UnindexedReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnindexedReason {
    /// The selected file or directory does not exist.
    Missing,
    /// Below the local repository but not at an `group/artifact/version/file` location.
    NotMavenRepositoryLayout,
    /// Neither below the local repository nor below a reactor module build directory.
    OutsideRepositoryAndReactor,
    /// A reactor output whose module groupId, artifactId or version cannot be resolved.
    UnresolvedReactorCoordinate,
}

impl UnindexedReason {
    pub fn description(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::NotMavenRepositoryLayout => "not in Maven repository layout",
            Self::OutsideRepositoryAndReactor => {
                "outside the local repository and the reactor build directories"
            }
            Self::UnresolvedReactorCoordinate => {
                "reactor output without resolvable module coordinates"
            }
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReactorPom {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    parent: Option<ReactorPomParent>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReactorPomParent {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    relative_path: Option<String>,
}

const MAX_REACTOR_PARENT_DEPTH: usize = 16;
const MAX_INTERPOLATION_DEPTH: usize = 8;

fn read_reactor_pom(path: &Path) -> Option<ReactorPom> {
    let xml = crate::config::read_bounded_xml(path).ok()?;
    quick_xml::de::from_str(&xml).ok()
}

/// Properties visible to a module POM: its own over those of its parents inside the reactor.
fn inherited_properties(
    reactor: &ReactorLayout<'_>,
    module_pom: &Path,
    pom: &ReactorPom,
) -> BTreeMap<String, String> {
    let mut chain = Vec::new();
    let mut current = module_pom.to_owned();
    let mut parent = pom
        .parent
        .as_ref()
        .map(|parent| parent.relative_path.clone());
    while let Some(relative_path) = parent
        && chain.len() < MAX_REACTOR_PARENT_DEPTH
    {
        let relative_path = relative_path.unwrap_or_else(|| "../pom.xml".to_owned());
        if relative_path.trim().is_empty() {
            break;
        }
        let Some(directory) = current.parent() else {
            break;
        };
        let mut candidate = directory.join(relative_path.trim());
        if candidate.is_dir() {
            candidate.push("pom.xml");
        }
        let Ok(candidate) = candidate.canonicalize() else {
            break;
        };
        if !reactor.holds(&candidate) || candidate == current {
            break;
        }
        let Some(parent_pom) = read_reactor_pom(&candidate) else {
            break;
        };
        parent = parent_pom
            .parent
            .as_ref()
            .map(|parent| parent.relative_path.clone());
        chain.push(parent_pom.properties);
        current = candidate;
    }
    let mut properties = BTreeMap::new();
    for inherited in chain.into_iter().rev() {
        properties.extend(inherited);
    }
    properties.extend(pom.properties.clone());
    properties
}

/// `-Dname=value` user properties from `.mvn/maven.config`; they override POM properties.
fn maven_config_properties(reactor_root: &Path) -> BTreeMap<String, String> {
    let Ok(config) = fs::read_to_string(reactor_root.join(".mvn/maven.config")) else {
        return BTreeMap::new();
    };
    let mut properties = BTreeMap::new();
    let mut tokens = config.split_whitespace();
    while let Some(token) = tokens.next() {
        let definition = match token {
            "-D" | "--define" => tokens.next(),
            _ => token
                .strip_prefix("--define=")
                .or_else(|| token.strip_prefix("-D")),
        };
        if let Some((name, value)) = definition.and_then(|definition| definition.split_once('=')) {
            properties.insert(name.to_owned(), value.to_owned());
        }
    }
    properties
}

fn interpolate(value: &str, lookup: &BTreeMap<String, String>, depth: usize) -> Option<String> {
    let mut resolved = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let end = rest[start..].find('}')? + start;
        let name = &rest[start + 2..end];
        if depth == 0 {
            return None;
        }
        let replacement = interpolate(lookup.get(name)?, lookup, depth - 1)?;
        resolved.push_str(&rest[..start]);
        resolved.push_str(&replacement);
        rest = &rest[end + 1..];
    }
    resolved.push_str(rest);
    Some(resolved)
}

/// Resolves a module's coordinate the way Maven interpolates it for CI-friendly versions:
/// inherited groupId/version, POM properties of the module and its in-reactor parents, and
/// `.mvn/maven.config` user properties.
fn reactor_module_coordinate(
    reactor: &ReactorLayout<'_>,
    module_pom: &Path,
) -> Option<ArtifactKey> {
    let pom = read_reactor_pom(module_pom)?;
    let parent = pom.parent.as_ref();
    let raw_group = pom
        .group_id
        .clone()
        .or_else(|| parent.and_then(|parent| parent.group_id.clone()))?;
    let raw_version = pom
        .version
        .clone()
        .or_else(|| parent.and_then(|parent| parent.version.clone()))?;
    let raw_artifact = pom.artifact_id.clone()?;
    let mut lookup = inherited_properties(reactor, module_pom, &pom);
    for (name, value) in [
        ("groupId", &raw_group),
        ("artifactId", &raw_artifact),
        ("version", &raw_version),
    ] {
        for prefix in ["project", "pom"] {
            lookup.insert(format!("{prefix}.{name}"), value.clone());
        }
    }
    if let Some(parent) = parent {
        for (name, value) in [
            ("groupId", &parent.group_id),
            ("artifactId", &parent.artifact_id),
            ("version", &parent.version),
        ] {
            if let Some(value) = value {
                lookup.insert(format!("project.parent.{name}"), value.clone());
                lookup.insert(format!("parent.{name}"), value.clone());
            }
        }
    }
    lookup.extend(maven_config_properties(reactor.root));
    let resolve = |value: &str| {
        interpolate(value.trim(), &lookup, MAX_INTERPOLATION_DEPTH)
            .filter(|value| !value.is_empty() && !value.contains("${"))
    };
    Some(ArtifactKey {
        group_id: resolve(&raw_group)?,
        artifact_id: resolve(&raw_artifact)?,
        version: resolve(&raw_version)?,
    })
}

/// Classifier of the sources JAR of an unclassified artifact.
const SOURCES_CLASSIFIER: &str = "sources";
/// Classifier of the test JAR (`maven-jar-plugin:test-jar`).
const TESTS_CLASSIFIER: &str = "tests";
/// Classifier of the sources JAR of the `tests` artifact (`maven-source-plugin:test-jar`).
const TEST_SOURCES_CLASSIFIER: &str = "test-sources";
/// Classifier of the Javadoc JAR of an unclassified artifact.
const JAVADOC_CLASSIFIER: &str = "javadoc";
/// Classifier of the Javadoc JAR of the `tests` artifact (`maven-javadoc-plugin:test-jar`).
const TEST_JAVADOC_CLASSIFIER: &str = "test-javadoc";

/// Classifiers recognized at the end of a custom `finalName` archive.
const OUTPUT_CLASSIFIER_SUFFIXES: [&str; 3] = [
    TEST_SOURCES_CLASSIFIER,
    SOURCES_CLASSIFIER,
    TESTS_CLASSIFIER,
];

/// The binary classifier whose sources a JAR with `classifier` contains, or `None` when it
/// is not a sources JAR: `sources` documents the unclassified artifact, `test-sources` the
/// `tests` artifact, and `{classifier}-sources` the artifact with that classifier.
fn documented_classifier(classifier: Option<&str>) -> Option<Option<&str>> {
    match classifier? {
        SOURCES_CLASSIFIER => Some(None),
        TEST_SOURCES_CLASSIFIER => Some(Some(TESTS_CLASSIFIER)),
        other => other
            .strip_suffix("-sources")
            .filter(|documented| !documented.is_empty())
            .map(Some),
    }
}

/// Identifies a reactor module output: a JAR (conventionally or `finalName`-named) or a
/// class directory below the module build directory. `test-classes` maps to `tests`.
fn reactor_identity(
    reactor: &ReactorLayout<'_>,
    module_pom: &Path,
    path: &Path,
) -> Option<JarIdentity> {
    let key = reactor_module_coordinate(reactor, module_pom)?;
    let file_name = path.file_name()?.to_str()?;
    let classifier = if path.is_dir() {
        (file_name == "test-classes").then(|| "tests".to_owned())
    } else {
        let stem = file_name.strip_suffix(".jar").filter(|_| path.is_file())?;
        let conventional = format!("{}-{}", key.artifact_id, key.version);
        match stem.strip_prefix(&conventional) {
            Some("") => None,
            Some(suffix) if suffix.starts_with('-') => Some(suffix[1..].to_owned()),
            _ => OUTPUT_CLASSIFIER_SUFFIXES
                .iter()
                .find(|classifier| stem.ends_with(&format!("-{classifier}")))
                .map(|classifier| (*classifier).to_owned()),
        }
    };
    Some(JarIdentity {
        key,
        classifier,
        relative_path: relative_slash_path(reactor.root, path),
    })
}

/// The sibling sources JARs Maven may publish for the binary JAR `binary_jar` with the
/// parsed `classifier`, in preference order. With `base` the file stem without the
/// classifier (`{artifactId}-{version}` in the repository layout):
///
/// - no classifier: `{base}-sources.jar`;
/// - `tests`: `{base}-test-sources.jar`;
/// - any other classifier: the classifier-specific `{base}-{classifier}-sources.jar`, then
///   the plain `{base}-sources.jar` that Maven publishes for the whole artifact.
///
/// Sources JARs and paths that are not JAR files have no candidates.
pub(crate) fn source_jar_candidates(binary_jar: &Path, classifier: Option<&str>) -> Vec<PathBuf> {
    attached_jar_candidates(
        binary_jar,
        classifier,
        SOURCES_CLASSIFIER,
        TEST_SOURCES_CLASSIFIER,
    )
    .into_iter()
    .map(|(_, path)| path)
    .collect()
}

/// The sibling JARs attached to the binary JAR `binary_jar`, each with its classifier, in
/// preference order: of kind `attachment`, or `test_attachment` for the `tests` artifact.
fn attached_jar_candidates(
    binary_jar: &Path,
    classifier: Option<&str>,
    attachment: &str,
    test_attachment: &str,
) -> Vec<(String, PathBuf)> {
    let Some(stem) = binary_jar
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".jar"))
        .filter(|stem| {
            !stem
                .strip_suffix(attachment)
                .is_some_and(|base| base.ends_with('-'))
        })
    else {
        return Vec::new();
    };
    let sibling = |base: &str, attached: String| {
        let path = binary_jar.with_file_name(format!("{base}-{attached}.jar"));
        (attached, path)
    };
    let classified = classifier.and_then(|classifier| {
        let base = stem.strip_suffix(classifier)?.strip_suffix('-')?;
        Some((classifier, base))
    });
    match classified {
        None => vec![sibling(stem, attachment.to_owned())],
        Some((TESTS_CLASSIFIER, base)) => vec![sibling(base, test_attachment.to_owned())],
        Some((classifier, base)) => vec![
            sibling(base, format!("{classifier}-{attachment}")),
            sibling(base, attachment.to_owned()),
        ],
    }
}

/// Every sources JAR [`MavenIndex::build_scoped`] may pair with the classpath entry `path`,
/// whether or not it exists, so that adding, changing or removing one is detected.
pub(crate) fn source_jar_stamp_paths(
    repository_root: Option<&Path>,
    reactor: &ReactorLayout<'_>,
    path: &Path,
) -> Vec<PathBuf> {
    let Ok(path) = path.canonicalize() else {
        return Vec::new();
    };
    scoped_identity(repository_root, reactor, &path)
        .map(|identity| source_jar_candidates(&path, identity.classifier.as_deref()))
        .unwrap_or_default()
}

/// The classfile and descriptor facts of one binary JAR.
#[derive(Default)]
struct JarFacts {
    class_facts: Vec<IndexedClassFacts>,
    providers: Vec<IndexedProvider>,
    fact_strings: Vec<Arc<str>>,
    skipped_classes: usize,
    skipped_oversized_classes: usize,
}

/// The `error_kind` of a class file above `MAX_SOURCE_BYTES`.
const SIZE_LIMIT: &str = "size_limit";

/// Why one class file contributes no facts, as a stable `error_kind` category.
type SkippedClass = &'static str;

thread_local! {
    static IN_CLASS_PARSER: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread runs the classfile parser, whose panics are caught and reported as a
/// damaged class file. The panic hook of the server asks, so that they log no internal panic.
#[doc(hidden)]
pub fn in_class_parser() -> bool {
    IN_CLASS_PARSER.get()
}

/// Runs a step of the classfile parser and catches its panic. Only parser code belongs in
/// `step`, because the panic is not logged.
fn catch_parser_panic<T>(step: impl FnOnce() -> T) -> Option<T> {
    IN_CLASS_PARSER.set(true);
    let result = std::panic::catch_unwind(AssertUnwindSafe(step));
    IN_CLASS_PARSER.set(false);
    result.ok()
}

/// Parses a class file without its bytecode. `cafebabe` panics instead of failing on some
/// damaged class files, such as one with a descriptor that is no UTF-8; that is a parse error
/// like any other, so one class cannot fail an index build.
pub(crate) fn parse_class(bytes: &[u8]) -> Result<ClassFile<'_>> {
    let mut options = ParseOptions::default();
    options.parse_bytecode(false);
    catch_parser_panic(|| cafebabe::parse_class_with_options(bytes, &options))
        .context("the classfile parser stopped on a damaged class file")?
        .map_err(Into::into)
}

/// The outer error is a resource limit, which fails the whole build; the inner one only skips
/// the class file.
fn read_class_bytes(
    archive: &mut ClassArchive,
    entry_path: &str,
    max_entry_bytes: usize,
) -> Result<std::result::Result<Vec<u8>, SkippedClass>> {
    let mut entry = match archive.indexed_entry(entry_path) {
        Ok(entry) => entry,
        Err(error) => return Ok(Err(crate::log_safety::error_category(&error))),
    };
    if entry.size() > max_entry_bytes as u64 {
        return Ok(Err(SIZE_LIMIT));
    }
    let mut bytes = Vec::with_capacity(
        usize::try_from(entry.size())
            .unwrap_or(max_entry_bytes)
            .min(max_entry_bytes),
    );
    match entry.read_bounded(max_entry_bytes, &mut bytes) {
        Ok(()) if bytes.len() > max_entry_bytes => Ok(Err(SIZE_LIMIT)),
        Ok(()) => Ok(Ok(bytes)),
        Err(error) if error.is::<ArchiveLimit>() => Err(error),
        Err(error) => Ok(Err(crate::log_safety::error_category(&error))),
    }
}

/// One warning category for every class file that the index has to skip, once per JAR.
fn warn_skipped_classes(
    skipped_classes: usize,
    skipped_oversized_classes: usize,
    error_kind: SkippedClass,
) {
    tracing::warn!(
        reason = %"skipped_class",
        error_kind = %error_kind,
        skipped_classes,
        skipped_oversized_classes,
        "skipping unreadable class files"
    );
}

fn collect_jar_facts(
    archive: &mut ClassArchive,
    entries: &[String],
    class_entries: &BTreeMap<String, String>,
    max_entry_bytes: usize,
    cancel: &CancellationToken,
    claim: &mut Claim<'_>,
) -> Result<JarFacts> {
    let mut skipped_classes = 0;
    let mut skipped_oversized_classes = 0;
    // The category of the first skipped class file stands for the whole warning.
    let mut first_skip = None;
    let mut class_facts = Vec::new();
    let mut providers = ProviderPool::default();
    let mut strings = FactStringPool::default();
    let mut fact_bytes = 0;
    for entry_path in class_entries.values() {
        crate::blocking::checkpoint_token(cancel)?;
        #[cfg(test)]
        probe::emit(&archive.path, probe::Event::ClassFile);
        let bytes = match read_class_bytes(archive, entry_path, max_entry_bytes)? {
            Ok(bytes) => bytes,
            Err(error_kind) => {
                skipped_classes += 1;
                skipped_oversized_classes += usize::from(error_kind == SIZE_LIMIT);
                first_skip.get_or_insert(error_kind);
                continue;
            }
        };
        let Ok(parsed) = parse_class(&bytes) else {
            skipped_classes += 1;
            first_skip.get_or_insert("class_format");
            continue;
        };
        let source_class_name = binary_name(&parsed.this_class);
        if source_class_name == "module-info" {
            strings.intern(&source_class_name);
            let other = fact_bytes + strings.held_bytes();
            collect_module_providers(&parsed.attributes, entry_path, &mut |provider| {
                claim.cover_facts((other + providers.insert(provider)) as u64)
            })?;
            continue;
        }
        // Constant pool items are converted only while they are iterated, which can panic
        // like the parser (see `parse_class`). They are collected before anything of the class
        // is interned: a skipped class leaves no string that the memory claim would not cover.
        let Some(items) = catch_parser_panic(|| parsed.constantpool_iter().collect::<Vec<_>>())
        else {
            skipped_classes += 1;
            first_skip.get_or_insert("class_format");
            continue;
        };
        let source_class = strings.intern(&source_class_name);
        let mut parents = Vec::new();
        if let Some(super_class) = &parsed.super_class {
            parents.push(IndexedTypeParent {
                parent: strings.intern(&binary_name(super_class)),
                relation: TypeRelation::Extends,
            });
        }
        for interface in &parsed.interfaces {
            parents.push(IndexedTypeParent {
                parent: strings.intern(&binary_name(interface)),
                relation: TypeRelation::Implements,
            });
        }
        parents.sort_unstable();
        parents.dedup();
        let mut references = items
            .into_iter()
            .filter_map(|item| indexed_reference(&source_class_name, item, &mut strings))
            .collect::<Vec<_>>();
        references.sort_unstable();
        references.dedup();
        let source_file = source_file_name(&parsed.attributes).map(|name| strings.intern(name));
        if source_file.is_some() || !parents.is_empty() || !references.is_empty() {
            let facts = IndexedClassFacts {
                source_class,
                source_file,
                parents,
                references,
            };
            fact_bytes += size_of::<IndexedClassFacts>() + memory::class_fact_bytes(&facts);
            class_facts.push(facts);
        }
        claim.cover_facts((fact_bytes + providers.bytes + strings.held_bytes()) as u64)?;
    }
    for entry_path in entries.iter().filter(|entry| is_provider_descriptor(entry)) {
        crate::blocking::checkpoint_token(cancel)?;
        let Ok(Some(mut entry)) = archive.by_name(entry_path) else {
            continue;
        };
        if entry.size() > max_entry_bytes as u64 {
            continue;
        }
        let mut bytes = Vec::new();
        match entry.read_bounded(max_entry_bytes, &mut bytes) {
            Ok(()) => {}
            Err(error) if error.is::<ArchiveLimit>() => return Err(error),
            Err(_) => continue,
        }
        bytes.truncate(max_entry_bytes);
        if let Ok(text) = String::from_utf8(bytes) {
            let other = fact_bytes + strings.held_bytes();
            collect_text_providers(entry_path, &text, &mut |provider| {
                claim.cover_facts((other + providers.insert(provider)) as u64)
            })?;
        }
    }
    if let Some(error_kind) = first_skip {
        warn_skipped_classes(skipped_classes, skipped_oversized_classes, error_kind);
    }
    Ok(JarFacts {
        class_facts,
        providers: providers.values.into_iter().collect(),
        fact_strings: strings.into_values(),
        skipped_classes,
        skipped_oversized_classes,
    })
}

/// Selects the one effective classfile entry per logical class path.
///
/// Every classfile-based tool shares this rule. Base entries are always
/// candidates. When the manifest declares `Multi-Release: true`, entries under
/// `META-INF/versions/<N>/` with `N >= 9` also compete and the highest `N` wins;
/// the server does not target a specific Java runtime. Without the flag every
/// versioned entry is ignored, as the JVM does, so a class that exists only under
/// `META-INF/versions/` is not indexed. Entries whose version directory is not a
/// canonical decimal number (digits only, no sign or leading zero) or is `< 9`
/// are never selected, because the JVM never looks them up.
fn effective_class_entries(entries: &[String], multi_release: bool) -> BTreeMap<String, String> {
    let mut selected = BTreeMap::<String, (u32, String)>::new();
    for entry in entries.iter().filter(|entry| entry.ends_with(".class")) {
        let (version, logical) = if let Some(rest) = entry.strip_prefix(VERSIONED_ENTRY_PREFIX) {
            if !multi_release {
                continue;
            }
            let Some((version, logical)) = rest.split_once('/') else {
                continue;
            };
            if version.is_empty()
                || version.starts_with('0')
                || !version.bytes().all(|byte| byte.is_ascii_digit())
            {
                continue;
            }
            let Ok(version) = version.parse::<u32>() else {
                continue;
            };
            if version < MIN_MULTI_RELEASE_VERSION {
                continue;
            }
            (version, logical)
        } else {
            (0, entry.as_str())
        };
        let candidate = selected
            .entry(logical.to_owned())
            .or_insert_with(|| (version, entry.clone()));
        if version > candidate.0 {
            *candidate = (version, entry.clone());
        }
    }
    selected
        .into_iter()
        .map(|(logical, (_, entry))| (logical, entry))
        .collect()
}

fn manifest_lines(manifest: &str) -> impl Iterator<Item = &str> {
    let mut rest = manifest;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let Some(end) = rest.find(['\r', '\n']) else {
            return Some(std::mem::take(&mut rest));
        };
        let line = &rest[..end];
        let separator = if rest[end..].starts_with("\r\n") {
            2
        } else {
            1
        };
        rest = &rest[end + separator..];
        Some(line)
    })
}

const VERSIONED_ENTRY_PREFIX: &str = "META-INF/versions/";
const MIN_MULTI_RELEASE_VERSION: u32 = 9;
const MAX_MANIFEST_BYTES: u64 = 1_048_576;

/// Reads the main manifest section; lines end with CRLF, LF, or a CR not followed
/// by LF, matching the JAR specification and the JDK manifest parser.
fn manifest_declares_multi_release(manifest: &str) -> bool {
    let mut unfolded = Vec::<String>::new();
    for line in manifest_lines(manifest) {
        if line.is_empty() {
            break;
        }
        match (line.strip_prefix(' '), unfolded.last_mut()) {
            (Some(continuation), Some(previous)) => previous.push_str(continuation),
            _ => unfolded.push(line.to_owned()),
        }
    }
    unfolded.iter().any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("Multi-Release")
                && value.trim().eq_ignore_ascii_case("true")
        })
    })
}

fn indexed_reference(
    source_class: &str,
    item: ConstantPoolItem<'_>,
    strings: &mut FactStringPool,
) -> Option<IndexedReference> {
    let (target_owner, target_name, target_descriptor, kind) = match item {
        ConstantPoolItem::ClassInfo(class_name) => (
            normalize_constant_class(&class_name)?,
            None,
            None,
            ClassReferenceKind::Class,
        ),
        ConstantPoolItem::FieldRef(reference) => (
            binary_name(&reference.class_name),
            Some(reference.name_and_type.name.into_owned()),
            Some(reference.name_and_type.descriptor.into_owned()),
            ClassReferenceKind::Field,
        ),
        ConstantPoolItem::MethodRef(reference) => (
            binary_name(&reference.class_name),
            Some(reference.name_and_type.name.into_owned()),
            Some(reference.name_and_type.descriptor.into_owned()),
            ClassReferenceKind::Method,
        ),
        ConstantPoolItem::InterfaceMethodRef(reference) => (
            binary_name(&reference.class_name),
            Some(reference.name_and_type.name.into_owned()),
            Some(reference.name_and_type.descriptor.into_owned()),
            ClassReferenceKind::InterfaceMethod,
        ),
        _ => return None,
    };
    if kind == ClassReferenceKind::Class && target_owner == source_class {
        return None;
    }
    Some(IndexedReference {
        target_owner: strings.intern(&target_owner),
        target_name: target_name.map(|name| strings.intern(&name)),
        target_descriptor: target_descriptor.map(|descriptor| strings.intern(&descriptor)),
        kind,
    })
}

fn normalize_constant_class(class_name: &str) -> Option<String> {
    if class_name.starts_with('[') {
        let class = class_name
            .trim_start_matches('[')
            .strip_prefix('L')?
            .strip_suffix(';')?;
        Some(binary_name(class))
    } else {
        Some(binary_name(class_name))
    }
}

fn collect_module_providers(
    attributes: &[AttributeInfo<'_>],
    entry: &str,
    add: &mut AddProvider<'_>,
) -> Result<(), MemoryBudgetExceeded> {
    for module in attributes
        .iter()
        .filter_map(|attribute| match &attribute.data {
            AttributeData::Module(module) => Some(module),
            _ => None,
        })
    {
        for service in &module.uses {
            add(IndexedProvider {
                service: binary_name(service),
                provider: None,
                descriptor_kind: ProviderDescriptorKind::ModuleUses,
                entry: entry.to_owned(),
            })?;
        }
        for provided in &module.provides {
            for provider in &provided.provides_with {
                add(IndexedProvider {
                    service: binary_name(&provided.service_interface_name),
                    provider: Some(binary_name(provider)),
                    descriptor_kind: ProviderDescriptorKind::ModuleProvides,
                    entry: entry.to_owned(),
                })?;
            }
        }
    }
    Ok(())
}

fn is_provider_descriptor(entry: &str) -> bool {
    entry.starts_with("META-INF/services/")
        || entry == "META-INF/spring.factories"
        || (entry.starts_with("META-INF/spring/") && entry.ends_with(".imports"))
}

fn collect_text_providers(
    entry: &str,
    text: &str,
    add: &mut AddProvider<'_>,
) -> Result<(), MemoryBudgetExceeded> {
    if let Some(service) = entry.strip_prefix("META-INF/services/") {
        collect_line_providers(
            service,
            text,
            ProviderDescriptorKind::ServiceLoader,
            entry,
            add,
        )?;
    } else if entry == "META-INF/spring.factories" {
        collect_spring_factories(text, entry, add)?;
    } else if let Some(service) = entry
        .strip_prefix("META-INF/spring/")
        .and_then(|name| name.strip_suffix(".imports"))
    {
        collect_line_providers(
            service,
            text,
            ProviderDescriptorKind::SpringImports,
            entry,
            add,
        )?;
    }
    Ok(())
}

fn collect_line_providers(
    service: &str,
    text: &str,
    descriptor_kind: ProviderDescriptorKind,
    entry: &str,
    add: &mut AddProvider<'_>,
) -> Result<(), MemoryBudgetExceeded> {
    for provider in text.lines().filter_map(clean_descriptor_line) {
        add(IndexedProvider {
            service: service.to_owned(),
            provider: Some(provider.to_owned()),
            descriptor_kind,
            entry: entry.to_owned(),
        })?;
    }
    Ok(())
}

fn clean_descriptor_line(line: &str) -> Option<&str> {
    let value = line.split('#').next()?.trim();
    (!value.is_empty() && !value.chars().any(char::is_whitespace)).then_some(value)
}

fn collect_spring_factories(
    text: &str,
    entry: &str,
    add: &mut AddProvider<'_>,
) -> Result<(), MemoryBudgetExceeded> {
    let mut logical = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        logical.push_str(line.trim_end_matches('\\'));
        if line.ends_with('\\') {
            continue;
        }
        if let Some((service, values)) = logical.split_once('=') {
            let service = service.trim();
            for provider in values
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty() && !value.chars().any(char::is_whitespace))
            {
                add(IndexedProvider {
                    service: service.to_owned(),
                    provider: Some(provider.to_owned()),
                    descriptor_kind: ProviderDescriptorKind::SpringFactories,
                    entry: entry.to_owned(),
                })?;
            }
        }
        logical.clear();
    }
    Ok(())
}

fn parse_coordinate(root: &Path, path: &Path) -> Option<(ArtifactKey, Option<String>)> {
    let relative = path.strip_prefix(root).ok()?;
    let components = relative
        .components()
        .map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    if components.len() < 4 {
        return None;
    }
    let file_name = components.last()?.strip_suffix(".jar")?;
    let version = components.get(components.len() - 2)?.clone();
    let artifact_id = components.get(components.len() - 3)?.clone();
    let group_id = components[..components.len() - 3].join(".");
    let prefix = format!("{artifact_id}-{version}");
    let suffix = file_name
        .strip_prefix(&prefix)
        .or_else(|| timestamped_snapshot_suffix(file_name, &artifact_id, &version))?;
    let classifier = if suffix.is_empty() {
        None
    } else {
        Some(suffix.strip_prefix('-')?.to_owned())
    };
    Some((
        ArtifactKey {
            group_id,
            artifact_id,
            version,
        },
        classifier,
    ))
}

/// What follows `{artifactId}-{baseVersion}-{yyyyMMdd.HHmmss}-{buildNumber}` in the name of a
/// file that a remote repository published for the `-SNAPSHOT` version `version`; `None` for
/// every other name.
fn timestamped_snapshot_suffix<'a>(
    file_name: &'a str,
    artifact_id: &str,
    version: &str,
) -> Option<&'a str> {
    let digits = |value: &str| value.bytes().take_while(u8::is_ascii_digit).count();
    let base = version.strip_suffix("-SNAPSHOT")?;
    let rest = file_name
        .strip_prefix(artifact_id)?
        .strip_prefix('-')?
        .strip_prefix(base)?
        .strip_prefix('-')?;
    let (date, rest) = rest.split_once('.')?;
    let (time, rest) = rest.split_once('-')?;
    if date.len() != 8 || digits(date) != 8 || time.len() != 6 || digits(time) != 6 {
        return None;
    }
    let build_number = digits(rest);
    (build_number > 0).then(|| &rest[build_number..])
}

/// The archive limits an index build or API comparison starts with.
#[derive(Debug, Clone, Copy)]
struct ArchiveLimits {
    entries: usize,
    names: usize,
    jar_entries: usize,
    /// Bytes that entry reads may inflate in the whole build.
    inflated: u64,
    /// Bytes that entry reads may inflate from one archive.
    jar_inflated: u64,
}

impl ArchiveLimits {
    fn configured() -> Self {
        Self {
            entries: crate::config::max_index_entries(),
            names: crate::config::max_index_name_bytes(),
            jar_entries: crate::config::max_jar_entries(),
            inflated: crate::config::max_index_inflated_bytes(),
            jar_inflated: crate::config::max_jar_inflated_bytes(),
        }
    }

    fn budget(self) -> ArchiveBudget {
        ArchiveBudget {
            build: Arc::new(BuildRemaining {
                entries: AtomicU64::new(self.entries as u64),
                names: AtomicU64::new(self.names as u64),
                inflated: Arc::new(AtomicU64::new(self.inflated)),
                limits: self,
            }),
            jar_entries: self.jar_entries,
            jar_inflated: self.jar_inflated,
            charged: persisted::PreflightCharge::default(),
            decoded_name_bytes: 0,
        }
    }
}

/// What is left of the build-wide limits.
#[derive(Debug)]
struct BuildRemaining {
    entries: AtomicU64,
    names: AtomicU64,
    inflated: Arc<AtomicU64>,
    /// The limits the build started with.
    limits: ArchiveLimits,
}

/// A handle on the archive limits of one build. Every handle of a build, one per JAR that the
/// index workers read, charges the same remaining totals.
#[derive(Debug)]
struct ArchiveBudget {
    build: Arc<BuildRemaining>,
    jar_entries: usize,
    jar_inflated: u64,
    /// What was charged through this handle; the index cache stores it with a record.
    charged: persisted::PreflightCharge,
    /// Upper bound of the bytes of the names charged through this handle once decoded.
    decoded_name_bytes: u64,
}

impl ArchiveBudget {
    fn configured() -> Self {
        ArchiveLimits::configured().budget()
    }

    /// A handle of the same build through which nothing was charged yet.
    fn for_jar(&self) -> Self {
        Self {
            build: Arc::clone(&self.build),
            jar_entries: self.jar_entries,
            jar_inflated: self.jar_inflated,
            charged: persisted::PreflightCharge::default(),
            decoded_name_bytes: 0,
        }
    }

    /// Records what was read through `archive`, which [`ClassArchive::limit_to`] already
    /// charged against the build while it was read.
    fn charge_inflated(&mut self, archive: &ClassArchive) {
        self.charged.inflated_bytes += archive.inflated.inflated();
    }

    fn remaining_entries(&self) -> u64 {
        self.build.entries.load(Ordering::Relaxed)
    }

    fn jar_entries_limit(&self, path: &Path, entries: u64) -> ArchiveLimit {
        ArchiveLimit::new(path, "MAX_JAR_ENTRIES", entries, self.jar_entries as u64)
    }

    /// The violation of the build-wide entry limit by `entries` more from the archive at `path`.
    fn index_entries_limit(&self, path: &Path, entries: u64) -> ArchiveLimit {
        let maximum = self.build.limits.entries as u64;
        ArchiveLimit::new(
            path,
            "MAX_INDEX_ENTRIES",
            total_with(maximum, &self.build.entries, entries),
            maximum,
        )
    }

    fn take_entries(&mut self, path: &Path, entries: usize) -> Result<()> {
        if !take(&self.build.entries, entries as u64) {
            return Err(self.index_entries_limit(path, entries as u64).into());
        }
        self.charged.entries += entries;
        Ok(())
    }

    fn take_names(&mut self, path: &Path, name_bytes: usize) -> Result<()> {
        if !take(&self.build.names, name_bytes as u64) {
            let maximum = self.build.limits.names as u64;
            return Err(ArchiveLimit::new(
                path,
                "MAX_INDEX_NAME_BYTES",
                total_with(maximum, &self.build.names, name_bytes as u64),
                maximum,
            )
            .into());
        }
        self.charged.name_bytes += name_bytes;
        Ok(())
    }

    /// The violation of the build-wide inflation limit by `bytes` more from the archive at
    /// `path`.
    fn index_inflated_limit(&self, path: &Path, bytes: u64) -> ArchiveLimit {
        let maximum = self.build.limits.inflated;
        ArchiveLimit::new(
            path,
            "MAX_INDEX_INFLATED_BYTES",
            total_with(maximum, &self.build.inflated, bytes),
            maximum,
        )
    }

    /// Takes bytes that a reused record inflated when it was read; `false` when the build
    /// has fewer left.
    fn take_inflated(&mut self, bytes: u64) -> bool {
        let taken = take(&self.build.inflated, bytes);
        if taken {
            self.charged.inflated_bytes += bytes;
        }
        taken
    }

    /// Charges one entry with the raw bytes of its name.
    fn reserve(&mut self, path: &Path, name: &[u8]) -> Result<()> {
        self.take_entries(path, 1)?;
        self.take_names(path, name.len())?;
        // A byte outside ASCII decodes to at most three bytes, in any name encoding.
        let non_ascii = name.iter().filter(|byte| !byte.is_ascii()).count();
        self.decoded_name_bytes += (name.len() + 2 * non_ascii) as u64;
        Ok(())
    }
}

/// Groups every child-to-parent fact by its ASCII-lowercased parent name. Each group is sorted
/// by child name, JAR path, and relation (stable, so equal keys keep JAR and class order),
/// which is the order a hierarchy search reports children in. A group holds one fact per child
/// name, compared without letter case, and artifact coordinate: the first in that order.
fn build_children_by_parent(jars: &[JarRecord]) -> HashMap<String, Vec<HierarchyEdge>> {
    let mut children: HashMap<String, Vec<HierarchyEdge>> = HashMap::new();
    for (jar_index, jar) in jars.iter().enumerate() {
        for (class_index, class) in jar.class_facts.iter().enumerate() {
            for (parent_index, fact) in class.parents.iter().enumerate() {
                children
                    .entry(jar.fact_string(fact.parent).to_ascii_lowercase())
                    .or_default()
                    .push(HierarchyEdge {
                        jar: jar_index,
                        class: class_index,
                        parent: parent_index,
                    });
            }
        }
    }
    let sort_key = |edge: &HierarchyEdge| {
        let jar = &jars[edge.jar];
        let class = &jar.class_facts[edge.class];
        (
            jar.fact_string(class.source_class),
            jar.relative_path.as_str(),
            class.parents[edge.parent].relation,
        )
    };
    for edges in children.values_mut() {
        edges.sort_by_key(sort_key);
        if edges.len() > 1 {
            let mut reported = HashSet::new();
            edges.retain(|edge| {
                let jar = &jars[edge.jar];
                let child = jar.fact_string(jar.class_facts[edge.class].source_class);
                reported.insert((child.to_lowercase(), &jar.key, jar.classifier.as_deref()))
            });
        }
        edges.shrink_to_fit();
    }
    children
}

/// A class archive: a JAR or a reactor output directory such as `target/classes`. Entry
/// names always use `/` and are relative to the archive root.
struct ClassArchive {
    source: ArchiveSource,
    /// Counts every entry read through this handle.
    inflated: InflateBudget,
    #[cfg(test)]
    path: PathBuf,
}

enum ArchiveSource {
    Zip(NamedArchive),
    Directory(PathBuf),
}

#[cfg(test)]
thread_local! {
    /// Number of `ClassArchive::open` calls on this thread, for open-count regressions.
    static ARCHIVE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Number of units (class files, class facts or hierarchy edges) the full-scan searches
    /// visited on this thread, for scan-free and cancellation regressions.
    static SCANNED_UNITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The job to cancel once [`SCANNED_UNITS`] reaches the given count.
    static CANCEL_AT_UNIT: std::cell::RefCell<Option<(usize, tokio_util::sync::CancellationToken)>> =
        const { std::cell::RefCell::new(None) };
    /// Number of result JAR summaries built on this thread, for materialization regressions.
    static SUMMARIES_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The most candidates a member search retained on this thread, for retention
    /// regressions.
    static MEMBER_CANDIDATES_PEAK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Marks one unit of a full-scan search as visited; does nothing outside unit tests.
fn note_scanned_unit() {
    #[cfg(test)]
    {
        let visited = SCANNED_UNITS.with(|units| {
            units.set(units.get() + 1);
            units.get()
        });
        CANCEL_AT_UNIT.with(|cancel| {
            if let Some((unit, token)) = cancel.borrow().as_ref()
                && visited == *unit
            {
                token.cancel();
            }
        });
    }
}

enum ArchiveEntry<'a> {
    Zip(zip::read::ZipFile<'a, ArchiveFile>),
    File { file: File, size: u64 },
}

impl ArchiveEntry<'_> {
    fn size(&self) -> u64 {
        match self {
            Self::Zip(entry) => entry.size(),
            Self::File { size, .. } => *size,
        }
    }
}

impl BoundedEntryReader<'_, ArchiveEntry<'_>> {
    /// The size the archive or the file system declares for the entry.
    fn size(&self) -> u64 {
        self.entry().size()
    }
}

impl Read for ArchiveEntry<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Zip(entry) => entry.read(buffer),
            Self::File { file, .. } => file.read(buffer),
        }
    }
}

impl ClassArchive {
    fn open(path: &Path) -> Result<Self> {
        if path.is_dir() {
            let root = path
                .canonicalize()
                .with_context(|| format!("cannot open class directory {}", file_label(path)))?;
            return Ok(Self::of_source(path, ArchiveSource::Directory(root)));
        }
        let file =
            ArchiveFile::open(path).with_context(|| format!("cannot open {}", file_label(path)))?;
        Self::open_zip(path, file)
    }

    /// Opens the JAR at `path` through `file`, which serves what the preflight loaded.
    fn open_zip(path: &Path, file: ArchiveFile) -> Result<Self> {
        let archive = NamedArchive::open(file)
            .with_context(|| format!("invalid ZIP/JAR: {}", file_label(path)))?;
        Ok(Self::of_source(path, ArchiveSource::Zip(archive)))
    }

    fn of_source(path: &Path, source: ArchiveSource) -> Self {
        #[cfg(test)]
        {
            ARCHIVE_OPENS.with(|opens| opens.set(opens.get() + 1));
            probe::emit(path, probe::Event::Opened);
        }
        Self {
            source,
            inflated: InflateBudget::of_archive(path),
            #[cfg(test)]
            path: path.to_owned(),
        }
    }

    /// Keeps the entry reads from here on also within what is left of `budget`.
    fn limit_to(&mut self, path: &Path, budget: &ArchiveBudget) {
        self.inflated = InflateBudget::new(
            path,
            budget.jar_inflated,
            budget.build.limits.inflated,
            Arc::clone(&budget.build.inflated),
        );
    }

    /// The names of the regular files in the archive. Directories and, for class
    /// directories, symbolic links are not entries.
    fn entry_names(&mut self) -> Result<EntryNames> {
        match &mut self.source {
            ArchiveSource::Zip(archive) => archive.entry_names(),
            ArchiveSource::Directory(root) => directory_entry_names(root),
        }
    }

    /// Opens a regular file entry; `None` when the archive has no such file.
    fn by_name(&mut self, name: &str) -> Result<Option<BoundedEntryReader<'_, ArchiveEntry<'_>>>> {
        let entry = match &mut self.source {
            ArchiveSource::Zip(archive) => match archive.by_name(name) {
                Ok(entry) if entry.is_dir() => return Ok(None),
                Ok(entry) => ArchiveEntry::Zip(entry),
                Err(zip::result::ZipError::FileNotFound) => return Ok(None),
                Err(error) => return Err(error.into()),
            },
            ArchiveSource::Directory(root) => {
                let Some(path) = directory_entry_path(root, name) else {
                    return Ok(None);
                };
                let file = File::open(&path)
                    .with_context(|| format!("cannot open class directory entry {name}"))?;
                let size = file.metadata()?.len();
                ArchiveEntry::File { file, size }
            }
        };
        Ok(Some(BoundedEntryReader::new(entry, &mut self.inflated)))
    }

    /// Opens an entry the index recorded; its absence means the archive changed.
    fn indexed_entry(&mut self, name: &str) -> Result<BoundedEntryReader<'_, ArchiveEntry<'_>>> {
        self.by_name(name)?
            .with_context(|| format!("indexed entry {name} is no longer present"))
    }
}

/// A name that is not UTF-8 or holds a literal backslash cannot be written as a requested
/// entry name, so its file is counted instead of listed, like every name that is not
/// [`is_addressable`].
fn directory_entry_names(root: &Path) -> Result<EntryNames> {
    let mut entries = EntryNames::default();
    for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry.context("cannot read class directory")?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .context("class directory entry escaped its root")?;
        match relative.to_str() {
            Some(name) if !name.contains('\\') && is_addressable(name) => {
                entries.names.push(name.to_owned());
            }
            _ => entries.unaddressable += 1,
        }
    }
    entries.names.sort();
    Ok(entries)
}

/// Resolves an entry name inside a class directory without leaving it: every component must
/// be a plain name, and the resolved file must still be a regular file below the root.
pub(crate) fn directory_entry_path(root: &Path, name: &str) -> Option<PathBuf> {
    let relative = Path::new(name);
    if name.is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let canonical = path.canonicalize().ok()?;
    canonical.starts_with(root).then_some(canonical)
}

/// Applies the archive budget to a class directory before its names are collected.
fn preflight_directory(
    path: &Path,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut entries = 0usize;
    let walk = WalkDir::new(path).follow_links(false).min_depth(1);
    for (visited, entry) in walk.into_iter().enumerate() {
        if visited.is_multiple_of(ENTRIES_PER_CHECKPOINT) {
            crate::blocking::checkpoint_token(cancel)?;
        }
        let entry = entry.context("cannot read class directory")?;
        if !entry.file_type().is_file() {
            continue;
        }
        entries += 1;
        if entries > budget.jar_entries {
            return Err(budget.jar_entries_limit(path, entries as u64).into());
        }
        let name = entry
            .path()
            .strip_prefix(path)
            .map_or(&[][..], |relative| relative.as_os_str().as_bytes());
        if name.len() > crate::config::MAX_ENTRY_NAME_BYTES {
            return Err(entry_name_limit(path, name.len()).into());
        }
        budget.reserve(path, name)?;
    }
    Ok(())
}

struct JarIndex {
    classes: Vec<String>,
    entries: Vec<String>,
    class_entries: BTreeMap<String, String>,
    multi_release: bool,
    duplicate_entries: usize,
    unaddressable_entries: usize,
}

fn read_jar_index_from(archive: &mut ClassArchive) -> Result<JarIndex> {
    let EntryNames {
        names: entries,
        duplicates: duplicate_entries,
        unaddressable: unaddressable_entries,
    } = archive.entry_names()?;
    let multi_release = read_multi_release_flag(archive, &entries)?;
    let class_entries = effective_class_entries(&entries, multi_release);
    let classes = class_entries
        .keys()
        .filter_map(|logical| class_name_from_entry(logical))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(JarIndex {
        classes,
        entries,
        class_entries,
        multi_release,
        duplicate_entries,
        unaddressable_entries,
    })
}

/// Only a resource limit is an error: an unreadable manifest declares nothing.
fn read_multi_release_flag(archive: &mut ClassArchive, entries: &[String]) -> Result<bool> {
    let Some(manifest_path) = entries
        .iter()
        .find(|entry| entry.eq_ignore_ascii_case("META-INF/MANIFEST.MF"))
    else {
        return Ok(false);
    };
    let Ok(Some(mut entry)) = archive.by_name(manifest_path) else {
        return Ok(false);
    };
    let limit = usize::try_from(MAX_MANIFEST_BYTES).unwrap_or(usize::MAX);
    let mut bytes = Vec::new();
    match entry.read_bounded(limit, &mut bytes) {
        Ok(()) => {}
        Err(error) if error.is::<ArchiveLimit>() => return Err(error),
        Err(_) => return Ok(false),
    }
    bytes.truncate(limit);
    Ok(manifest_declares_multi_release(&String::from_utf8_lossy(
        &bytes,
    )))
}

/// Logical class name of an effective (already version-resolved) entry path.
fn class_name_from_entry(entry: &str) -> Option<String> {
    let class = entry.strip_suffix(".class")?;
    if class == "module-info" || class.ends_with("/module-info") || class.ends_with("package-info")
    {
        return None;
    }
    Some(class.replace('/', "."))
}

fn normalize_class_query(value: &str) -> String {
    value
        .trim()
        .trim_end_matches(".class")
        .replace(['/', '\\'], ".")
}

fn matches_selector(jar: &JarRecord, selector: &str) -> bool {
    let selector = selector.trim();
    jar.coordinate().eq_ignore_ascii_case(selector)
        || jar.relative_path.eq_ignore_ascii_case(selector)
        || jar
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(selector))
}

/// Source entry names that may declare one indexed class, in resolution order.
///
/// The classfile `SourceFile` attribute in the package directory comes first, then the
/// class-name convention `{outer}.java` and `{outer}.kt`. Each name also matches below any
/// leading directory prefix (for example `commonMain/` or `commonMain/kotlin/`) when the
/// class has a package.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceEntryNames {
    names: Vec<String>,
    allow_source_set_prefix: bool,
}

impl SourceEntryNames {
    fn new(class_name: &str, source_file: Option<&str>) -> Self {
        let outer_class = class_name.split('$').next().unwrap_or(class_name);
        let outer_path = outer_class.replace('.', "/");
        let package_directory = outer_path
            .rfind('/')
            .map_or("", |position| &outer_path[..=position]);
        let mut names = Vec::new();
        if let Some(source_file) = source_file {
            names.push(format!("{package_directory}{source_file}"));
        }
        for convention in [format!("{outer_path}.java"), format!("{outer_path}.kt")] {
            if !names.contains(&convention) {
                names.push(convention);
            }
        }
        Self {
            allow_source_set_prefix: !package_directory.is_empty(),
            names,
        }
    }

    /// The most specific expected entry, reported when none of the names exists.
    fn primary(&self) -> &str {
        // `new` always adds the two class-name convention names.
        self.names.first().map_or("", String::as_str)
    }

    /// Resolution rank of a source JAR entry; lower is better and `None` is no match. The
    /// exact form of a name ranks directly before its source-set prefixed form.
    fn rank(&self, entry: &str) -> Option<usize> {
        self.names.iter().enumerate().find_map(|(index, name)| {
            if entry == name {
                Some(2 * index)
            } else if self.allow_source_set_prefix && has_directory_prefix(entry, name) {
                Some(2 * index + 1)
            } else {
                None
            }
        })
    }
}

/// Whether `entry` is `name` below a non-empty directory prefix of any depth.
fn has_directory_prefix(entry: &str, name: &str) -> bool {
    entry
        .strip_suffix(name)
        .and_then(|rest| rest.strip_suffix('/'))
        .is_some_and(|prefix| !prefix.is_empty())
}

/// The classfile `SourceFile` attribute when it is a plain `.java` or `.kt` file name;
/// any other value (a path, another language, or an empty name) is ignored.
fn source_file_name<'a>(attributes: &'a [AttributeInfo<'a>]) -> Option<&'a str> {
    attributes
        .iter()
        .find_map(|attribute| match &attribute.data {
            AttributeData::SourceFile(name) => {
                let name = name.as_ref();
                let stem = name
                    .strip_suffix(".java")
                    .or_else(|| name.strip_suffix(".kt"))?;
                (!stem.is_empty() && !name.contains(['/', '\\'])).then_some(name)
            }
            _ => None,
        })
}

/// The inflate budgets of the sources JARs that one tool call reads. Several binary JARs can
/// share one sources JAR, so all of its reads count against one budget.
struct SourceBudgets {
    jar_limit: u64,
    by_source: HashMap<usize, InflateBudget>,
}

impl SourceBudgets {
    fn new(jar_limit: u64) -> Self {
        Self {
            jar_limit,
            by_source: HashMap::new(),
        }
    }

    fn configured() -> Self {
        Self::new(crate::config::max_jar_inflated_bytes())
    }

    /// The budget of the sources JAR at `path`, which the index holds at `source_index`.
    fn of(&mut self, source_index: usize, path: &Path) -> &mut InflateBudget {
        self.by_source
            .entry(source_index)
            .or_insert_with(|| InflateBudget::within_jar(path, self.jar_limit))
    }
}

/// Compiles a `search_source` regular expression; the server validates a request with it too.
pub(crate) fn source_regex(query: &str, case_sensitive: bool) -> Result<Regex, regex::Error> {
    RegexBuilder::new(query)
        .case_insensitive(!case_sensitive)
        .build()
}

/// How `search_source` matches one source line.
enum LineMatcher {
    Exact(String),
    /// A lower-cased substring, compared with the lower-cased line.
    Folded(String),
    Pattern(Regex),
}

impl LineMatcher {
    fn new(query: &str, regex: bool, case_sensitive: bool) -> Result<Self, regex::Error> {
        Ok(if regex {
            Self::Pattern(source_regex(query, case_sensitive)?)
        } else if case_sensitive {
            Self::Exact(query.to_owned())
        } else {
            Self::Folded(query.to_lowercase())
        })
    }

    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Exact(query) => line.contains(query),
            Self::Folded(query) => line.to_lowercase().contains(query),
            Self::Pattern(pattern) => pattern.is_match(line),
        }
    }
}

/// The progress of `search_source` in one sources JAR.
struct SourceScan<'a> {
    jar: &'a JarRecord,
    /// The Java and Kotlin entries, in the order in which they are read.
    entries: Vec<&'a str>,
    /// The first entry that is not yet searched.
    next: usize,
    /// The budget that the entry at `next` needs; `0` before it is known.
    next_cost: usize,
    /// Some entry was only partly read.
    truncated: bool,
    inflated: InflateBudget,
    matches: Vec<SourceMatch>,
}

impl<'a> SourceScan<'a> {
    /// `None` for a sources JAR without a source to search, which takes no budget share.
    fn new(jar: &'a JarRecord) -> Result<Option<Self>, Cancelled> {
        let mut entries = Vec::new();
        for (position, entry) in jar.entries.iter().enumerate() {
            if position.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                crate::blocking::checkpoint()?;
            }
            note_scanned_unit();
            if entry.ends_with(".java") || entry.ends_with(".kt") {
                entries.push(entry.as_str());
            }
        }
        Ok((!entries.is_empty()).then(|| Self {
            jar,
            entries,
            next: 0,
            next_cost: 0,
            truncated: false,
            inflated: InflateBudget::of_archive(&jar.path),
            matches: Vec::new(),
        }))
    }

    fn is_finished(&self) -> bool {
        self.next == self.entries.len()
    }

    fn is_incomplete(&self) -> bool {
        self.truncated || !self.is_finished()
    }
}

/// Reads the best ranked entry of `names` from a sources JAR; ties go to the smallest name.
fn read_source(
    path: &Path,
    names: &SourceEntryNames,
    max_bytes: usize,
    inflated: &mut InflateBudget,
) -> Result<Option<(String, String, bool)>> {
    let mut archive = NamedArchive::open(ArchiveFile::open(path)?)?;
    let mut selected: Option<(usize, String)> = None;
    for name in archive.file_names() {
        let name = name.context("cannot decode source JAR entry name")?;
        let Some(rank) = names.rank(&name) else {
            continue;
        };
        if selected
            .as_ref()
            .is_none_or(|(best, best_name)| (rank, &name) < (*best, best_name))
        {
            selected = Some((rank, name));
        }
    }
    let Some((_, name)) = selected else {
        return Ok(None);
    };
    let entry = archive
        .by_name(&name)
        .context("cannot read source JAR entry")?;
    let mut entry = BoundedEntryReader::new(ArchiveEntry::Zip(entry), inflated);
    let declared_size = usize::try_from(entry.size()).unwrap_or(usize::MAX);
    let mut bytes = Vec::with_capacity(declared_size.min(max_bytes));
    entry.read_bounded(max_bytes, &mut bytes)?;
    let truncated = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    Ok(Some((
        name,
        String::from_utf8_lossy(&bytes).into_owned(),
        truncated,
    )))
}

struct BoundedEntryContent {
    kind: JarEntryContentKind,
    text: Option<String>,
    bytes: Option<Vec<u8>>,
    original_size: u64,
    truncated: bool,
}

fn read_jar_entry(
    path: &Path,
    entry_path: &str,
    max_bytes: usize,
) -> Result<Option<BoundedEntryContent>> {
    let mut archive = ClassArchive::open(path).with_context(|| {
        format!(
            "indexed JAR is no longer a valid ZIP or class directory: {}",
            file_label(path)
        )
    })?;
    let Some(mut entry) = archive.by_name(entry_path)? else {
        return Ok(None);
    };

    let original_size = entry.size();
    let mut bytes = Vec::with_capacity(
        usize::try_from(original_size)
            .unwrap_or(usize::MAX)
            .min(max_bytes),
    );
    entry.read_bounded(max_bytes, &mut bytes).map_err(|error| {
        // The limit error names the JAR itself and must stay the reported message.
        if error.is::<ArchiveLimit>() {
            error
        } else {
            error.context(format!("cannot read JAR entry {entry_path}"))
        }
    })?;
    let truncated = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);

    let (kind, text, binary) = match String::from_utf8(bytes) {
        Ok(text) => (JarEntryContentKind::Text, Some(text), None),
        Err(error) if truncated && error.utf8_error().error_len().is_none() => {
            let valid_length = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid_length);
            let text = String::from_utf8(bytes).context("validated UTF-8 prefix became invalid")?;
            (JarEntryContentKind::Text, Some(text), None)
        }
        Err(error) => (JarEntryContentKind::Binary, None, Some(error.into_bytes())),
    };

    Ok(Some(BoundedEntryContent {
        kind,
        text,
        bytes: binary,
        original_size,
        truncated,
    }))
}

fn normalize_member_name(value: &str) -> String {
    let value = value.trim();
    value
        .rsplit_once('#')
        .or_else(|| value.rsplit_once('.'))
        .map_or(value, |(_, name)| name)
        .to_owned()
}

/// A classfile declaration with whether the compiler generated it (a bridge or synthetic
/// method), in which case it has no source declaration of its own.
struct ClassfileDeclaration {
    candidate: DeclarationCandidate,
    is_compiler_generated: bool,
}

fn declaration_candidates(
    jar: &JarRecord,
    class_name: &str,
    member_name: Option<&str>,
    max_bytes: usize,
) -> Result<Vec<ClassfileDeclaration>> {
    let Some(member_name) = member_name else {
        return Ok(vec![ClassfileDeclaration {
            candidate: DeclarationCandidate {
                kind: DeclarationKind::Class,
                name: class_name.to_owned(),
                descriptor: None,
            },
            is_compiler_generated: false,
        }]);
    };
    let mut archive = ClassArchive::open(&jar.path)?;
    let entry_path = select_class_entry(jar, class_name)
        .with_context(|| format!("indexed class entry is missing for {class_name}"))?;
    let mut entry = archive.indexed_entry(entry_path)?;
    if entry.size() > max_bytes as u64 {
        bail!("class entry exceeds configured MAX_SOURCE_BYTES limit");
    }
    let mut bytes = Vec::with_capacity(usize::try_from(entry.size()).unwrap_or(max_bytes));
    entry.read_bounded(max_bytes, &mut bytes)?;
    if bytes.len() > max_bytes {
        bail!("class entry exceeds configured MAX_SOURCE_BYTES limit");
    }
    let parsed =
        parse_class(&bytes).with_context(|| format!("cannot parse classfile for {class_name}"))?;
    let simple_class_name = class_name.rsplit(['.', '$']).next().unwrap_or(class_name);
    let mut candidates = Vec::new();
    candidates.extend(
        parsed
            .fields
            .iter()
            .filter(|field| field.name.as_ref() == member_name)
            .map(|field| ClassfileDeclaration {
                candidate: DeclarationCandidate {
                    kind: DeclarationKind::Field,
                    name: member_name.to_owned(),
                    descriptor: Some(field.descriptor.to_string()),
                },
                is_compiler_generated: false,
            }),
    );
    candidates.extend(
        parsed
            .methods
            .iter()
            .filter(|method| {
                method.name.as_ref() == member_name
                    || (method.name.as_ref() == "<init>" && member_name == simple_class_name)
            })
            .map(|method| ClassfileDeclaration {
                candidate: DeclarationCandidate {
                    kind: DeclarationKind::Method,
                    name: if method.name.as_ref() == "<init>" {
                        simple_class_name.to_owned()
                    } else {
                        member_name.to_owned()
                    },
                    descriptor: Some(method.descriptor.to_string()),
                },
                is_compiler_generated: method
                    .access_flags
                    .intersects(MethodAccessFlags::BRIDGE | MethodAccessFlags::SYNTHETIC),
            }),
    );
    Ok(candidates)
}

/// The source file context shared by the declarations located in it.
struct LocatedSource<'a> {
    class_name: &'a str,
    source_jar: JarSummary,
    entry: &'a str,
    truncated: bool,
}

impl LocatedSource<'_> {
    fn found(
        self,
        candidate: DeclarationCandidate,
        slice: declaration_source::SourceSlice,
    ) -> DeclarationSource {
        DeclarationSource {
            class_name: self.class_name.to_owned(),
            kind: candidate.kind,
            name: candidate.name,
            descriptor: candidate.descriptor,
            source_jar: self.source_jar,
            entry: self.entry.to_owned(),
            start_line: slice.start_line,
            end_line: slice.end_line,
            source: slice.source,
            truncated: self.truncated,
        }
    }

    fn documented(
        self,
        candidate: DeclarationCandidate,
        slice: declaration_source::SourceSlice,
    ) -> DeclarationDoc {
        let declaration_line = slice.start_line;
        let (start_line, end_line, doc) = match slice.documentation {
            Some(documentation) => (
                Some(documentation.start_line),
                Some(documentation.end_line),
                Some(documentation.text),
            ),
            None => (None, None, None),
        };
        DeclarationDoc {
            class_name: self.class_name.to_owned(),
            kind: candidate.kind,
            name: candidate.name,
            descriptor: candidate.descriptor,
            source: DocumentationOrigin::SourcesJar,
            jar: self.source_jar,
            entry: self.entry.to_owned(),
            documented: doc.is_some(),
            declaration_line: Some(declaration_line),
            start_line,
            end_line,
            doc,
            truncated: self.truncated,
        }
    }

    fn unresolved(
        self,
        candidate: DeclarationCandidate,
        reason: UnresolvedDeclarationReason,
        candidate_lines: Vec<usize>,
    ) -> UnresolvedDeclaration {
        UnresolvedDeclaration {
            class_name: self.class_name.to_owned(),
            kind: candidate.kind,
            name: candidate.name,
            descriptor: candidate.descriptor,
            source_jar: self.source_jar,
            entry: self.entry.to_owned(),
            reason,
            candidate_lines,
            truncated: self.truncated,
        }
    }
}

fn read_class_description(
    jar: &JarRecord,
    jar_summary: JarSummary,
    class_name: &str,
    max_bytes: usize,
    public_only: bool,
) -> Result<ClassDescription> {
    let mut archive = ClassArchive::open(&jar.path)?;
    read_class_description_from(
        &mut archive,
        jar,
        jar_summary,
        class_name,
        max_bytes,
        public_only,
    )
}

/// Describes one class through an already opened archive of `jar`, so a caller that visits
/// many classes of the same JAR opens it and reads its central directory only once.
fn read_class_description_from(
    archive: &mut ClassArchive,
    jar: &JarRecord,
    jar_summary: JarSummary,
    class_name: &str,
    max_bytes: usize,
    public_only: bool,
) -> Result<ClassDescription> {
    let entry_path = select_class_entry(jar, class_name)
        .with_context(|| format!("indexed class entry is missing for {class_name}"))?;
    let mut entry = archive.indexed_entry(entry_path)?;
    if entry.size() > max_bytes as u64 {
        bail!("class entry exceeds configured MAX_SOURCE_BYTES limit");
    }
    let mut bytes = Vec::with_capacity(usize::try_from(entry.size()).unwrap_or(max_bytes));
    entry.read_bounded(max_bytes, &mut bytes)?;
    if bytes.len() > max_bytes {
        bail!("class entry exceeds configured MAX_SOURCE_BYTES limit");
    }

    let parsed =
        parse_class(&bytes).with_context(|| format!("cannot parse classfile for {class_name}"))?;

    let mut interfaces = parsed
        .interfaces
        .iter()
        .map(|interface| binary_name(interface))
        .collect::<Vec<_>>();
    interfaces.sort();
    let this_class: &str = &parsed.this_class;
    // A nested class has an `InnerClasses` entry for itself with the declared modifiers; its
    // class access flags are widened (`protected` to public, `private` to package-private).
    let (visibility, modifiers) = match inner_class_entries(&parsed.attributes)
        .iter()
        .find(|entry| entry.inner_class_info.as_ref() == this_class)
    {
        Some(entry) => (
            member_visibility(entry.access_flags.bits()),
            inner_class_modifiers(entry.access_flags),
        ),
        None => (
            if parsed.access_flags.contains(ClassAccessFlags::PUBLIC) {
                "public"
            } else {
                "package_private"
            },
            class_modifiers(parsed.access_flags),
        ),
    };
    let mut inner_classes = inner_class_entries(&parsed.attributes)
        .iter()
        .filter(|entry| entry.outer_class_info.as_deref() == Some(this_class))
        .filter(|entry| entry.inner_class_info.as_ref() != this_class)
        .filter(|entry| !public_only || entry.access_flags.contains(InnerClassAccessFlags::PUBLIC))
        .map(|entry| InnerClassDescription {
            class_name: binary_name(&entry.inner_class_info),
            visibility: member_visibility(entry.access_flags.bits()).to_owned(),
            modifiers: inner_class_modifiers(entry.access_flags),
        })
        .collect::<Vec<_>>();
    inner_classes.sort_by(|left, right| left.class_name.cmp(&right.class_name));
    let mut record_components = Vec::new();
    let mut permitted_subclasses = Vec::new();
    let mut nest_host = None;
    let mut is_record = false;
    for attribute in &parsed.attributes {
        match &attribute.data {
            AttributeData::Record(components) => {
                is_record = true;
                record_components.extend(components.iter().map(|component| {
                    RecordComponentDescription {
                        name: component.name.to_string(),
                        descriptor: component.descriptor.to_string(),
                        generic_signature: generic_signature(&component.attributes),
                        annotations: annotation_names(&component.attributes),
                    }
                }));
            }
            AttributeData::PermittedSubclasses(classes) => {
                permitted_subclasses.extend(classes.iter().map(|class| binary_name(class)));
            }
            AttributeData::NestHost(host) => nest_host = Some(binary_name(host)),
            _ => {}
        }
    }
    permitted_subclasses.sort();
    let kind = if parsed.access_flags.contains(ClassAccessFlags::ANNOTATION) {
        ClassKind::Annotation
    } else if parsed.access_flags.contains(ClassAccessFlags::INTERFACE) {
        ClassKind::Interface
    } else if parsed.access_flags.contains(ClassAccessFlags::ENUM)
        && parsed.super_class.as_deref() == Some("java/lang/Enum")
    {
        // The body class of an enum constant has the enum flag too, but extends the enum.
        ClassKind::Enum
    } else if is_record {
        ClassKind::Record
    } else {
        ClassKind::Class
    };
    let mut constructors = Vec::new();
    let mut methods = Vec::new();
    for method in &parsed.methods {
        if method.name.as_ref() == "<clinit>"
            || (public_only && !method.access_flags.contains(MethodAccessFlags::PUBLIC))
        {
            continue;
        }
        let description = ClassMemberDescription {
            name: if method.name.as_ref() == "<init>" {
                binary_name(&parsed.this_class)
                    .rsplit('.')
                    .next()
                    .unwrap_or("<init>")
                    .to_owned()
            } else {
                method.name.to_string()
            },
            descriptor: method.descriptor.to_string(),
            generic_signature: generic_signature(&method.attributes),
            visibility: member_visibility(method.access_flags.bits()).to_owned(),
            modifiers: method_modifiers(method.access_flags),
            annotations: annotation_names(&method.attributes),
            throws: thrown_exceptions(&method.attributes),
        };
        if method.name.as_ref() == "<init>" {
            constructors.push(description);
        } else {
            methods.push(description);
        }
    }
    let mut fields = parsed
        .fields
        .iter()
        .filter(|field| !public_only || field.access_flags.contains(FieldAccessFlags::PUBLIC))
        .map(|field| ClassMemberDescription {
            name: field.name.to_string(),
            descriptor: field.descriptor.to_string(),
            generic_signature: generic_signature(&field.attributes),
            visibility: member_visibility(field.access_flags.bits()).to_owned(),
            modifiers: field_modifiers(field.access_flags),
            annotations: annotation_names(&field.attributes),
            throws: Vec::new(),
        })
        .collect::<Vec<_>>();
    constructors.sort_by(|left, right| left.descriptor.cmp(&right.descriptor));
    methods.sort_by(|left, right| {
        (&left.name, &left.descriptor).cmp(&(&right.name, &right.descriptor))
    });
    fields.sort_by(|left, right| {
        (&left.name, &left.descriptor).cmp(&(&right.name, &right.descriptor))
    });

    Ok(ClassDescription {
        class_name: binary_name(&parsed.this_class),
        jar: jar_summary,
        class_file_version: parsed.major_version,
        kind,
        visibility: visibility.to_owned(),
        modifiers,
        generic_signature: generic_signature(&parsed.attributes),
        super_class: parsed.super_class.as_ref().map(|class| binary_name(class)),
        interfaces,
        record_components,
        permitted_subclasses,
        nest_host,
        inner_classes,
        constructors,
        methods,
        fields,
        annotations: annotation_names(&parsed.attributes),
    })
}

fn select_class_entry<'a>(jar: &'a JarRecord, class_name: &str) -> Option<&'a str> {
    let logical = format!("{}.class", class_name.replace('.', "/"));
    jar.class_entries.get(&logical).map(String::as_str)
}

fn binary_name(value: &str) -> String {
    value.replace('/', ".")
}

fn member_visibility(bits: u16) -> &'static str {
    if bits & 0x0001 != 0 {
        "public"
    } else if bits & 0x0004 != 0 {
        "protected"
    } else if bits & 0x0002 != 0 {
        "private"
    } else {
        "package_private"
    }
}

fn class_modifiers(flags: ClassAccessFlags) -> Vec<String> {
    modifier_names(&[
        (flags.contains(ClassAccessFlags::FINAL), "final"),
        (flags.contains(ClassAccessFlags::INTERFACE), "interface"),
        (flags.contains(ClassAccessFlags::ABSTRACT), "abstract"),
        (flags.contains(ClassAccessFlags::SYNTHETIC), "synthetic"),
        (flags.contains(ClassAccessFlags::ANNOTATION), "annotation"),
        (flags.contains(ClassAccessFlags::ENUM), "enum"),
    ])
}

fn inner_class_modifiers(flags: InnerClassAccessFlags) -> Vec<String> {
    modifier_names(&[
        (flags.contains(InnerClassAccessFlags::STATIC), "static"),
        (flags.contains(InnerClassAccessFlags::FINAL), "final"),
        (
            flags.contains(InnerClassAccessFlags::INTERFACE),
            "interface",
        ),
        (flags.contains(InnerClassAccessFlags::ABSTRACT), "abstract"),
        (
            flags.contains(InnerClassAccessFlags::SYNTHETIC),
            "synthetic",
        ),
        (
            flags.contains(InnerClassAccessFlags::ANNOTATION),
            "annotation",
        ),
        (flags.contains(InnerClassAccessFlags::ENUM), "enum"),
    ])
}

fn inner_class_entries<'a, 'b>(attributes: &'b [AttributeInfo<'a>]) -> &'b [InnerClassEntry<'a>] {
    attributes
        .iter()
        .find_map(|attribute| match &attribute.data {
            AttributeData::InnerClasses(entries) => Some(entries.as_slice()),
            _ => None,
        })
        .unwrap_or_default()
}

/// The exception types of the `Exceptions` attribute, sorted.
fn thrown_exceptions(attributes: &[AttributeInfo<'_>]) -> Vec<String> {
    let mut names = attributes
        .iter()
        .filter_map(|attribute| match &attribute.data {
            AttributeData::Exceptions(classes) => Some(classes),
            _ => None,
        })
        .flatten()
        .map(|class| binary_name(class))
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

fn method_modifiers(flags: MethodAccessFlags) -> Vec<String> {
    modifier_names(&[
        (flags.contains(MethodAccessFlags::STATIC), "static"),
        (flags.contains(MethodAccessFlags::FINAL), "final"),
        (
            flags.contains(MethodAccessFlags::SYNCHRONIZED),
            "synchronized",
        ),
        (flags.contains(MethodAccessFlags::BRIDGE), "bridge"),
        (flags.contains(MethodAccessFlags::VARARGS), "varargs"),
        (flags.contains(MethodAccessFlags::NATIVE), "native"),
        (flags.contains(MethodAccessFlags::ABSTRACT), "abstract"),
        (flags.contains(MethodAccessFlags::STRICT), "strict"),
        (flags.contains(MethodAccessFlags::SYNTHETIC), "synthetic"),
    ])
}

fn field_modifiers(flags: FieldAccessFlags) -> Vec<String> {
    modifier_names(&[
        (flags.contains(FieldAccessFlags::STATIC), "static"),
        (flags.contains(FieldAccessFlags::FINAL), "final"),
        (flags.contains(FieldAccessFlags::VOLATILE), "volatile"),
        (flags.contains(FieldAccessFlags::TRANSIENT), "transient"),
        (flags.contains(FieldAccessFlags::SYNTHETIC), "synthetic"),
        (flags.contains(FieldAccessFlags::ENUM), "enum"),
    ])
}

fn modifier_names(values: &[(bool, &str)]) -> Vec<String> {
    values
        .iter()
        .filter(|(enabled, _)| *enabled)
        .map(|(_, name)| (*name).to_owned())
        .collect()
}

fn generic_signature(attributes: &[AttributeInfo<'_>]) -> Option<String> {
    attributes
        .iter()
        .find_map(|attribute| match &attribute.data {
            AttributeData::Signature(signature) => Some(signature.to_string()),
            _ => None,
        })
}

pub(crate) fn annotation_names(attributes: &[AttributeInfo<'_>]) -> Vec<String> {
    let mut names = attributes
        .iter()
        .flat_map(|attribute| match &attribute.data {
            AttributeData::RuntimeVisibleAnnotations(annotations)
            | AttributeData::RuntimeInvisibleAnnotations(annotations) => annotations.as_slice(),
            _ => &[],
        })
        .map(annotation_name)
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

fn annotation_name(annotation: &Annotation<'_>) -> String {
    annotation
        .type_descriptor
        .to_string()
        .trim_start_matches('L')
        .trim_end_matches(';')
        .replace('/', ".")
}

fn is_checksum_file(file_name: &str) -> bool {
    [".md5", ".sha1", ".sha256", ".sha512"]
        .iter()
        .any(|suffix| file_name.ends_with(suffix))
}

/// Calls `found` with the kind, name and signature of every member and annotation of
/// `description` that matches `query`.
fn collect_member_matches(
    description: &ClassDescription,
    query: &str,
    found: &mut impl FnMut(ClassMemberMatchKind, &str, &str),
) {
    for method in description
        .constructors
        .iter()
        .chain(description.methods.iter())
    {
        if method.name.to_lowercase().contains(query) {
            found(
                ClassMemberMatchKind::Method,
                &method.name,
                &method.descriptor,
            );
        }
        collect_annotation_matches(
            &method.annotations,
            &format!("method:{}{}", method.name, method.descriptor),
            query,
            found,
        );
    }
    for field in &description.fields {
        if field.name.to_lowercase().contains(query) {
            found(ClassMemberMatchKind::Field, &field.name, &field.descriptor);
        }
        collect_annotation_matches(
            &field.annotations,
            &format!("field:{}:{}", field.name, field.descriptor),
            query,
            found,
        );
    }
    collect_annotation_matches(&description.annotations, "class", query, found);
}

fn collect_annotation_matches(
    annotations: &[String],
    target: &str,
    query: &str,
    found: &mut impl FnMut(ClassMemberMatchKind, &str, &str),
) {
    for annotation in annotations
        .iter()
        .filter(|annotation| annotation.to_lowercase().contains(query))
    {
        found(ClassMemberMatchKind::Annotation, annotation, target);
    }
}

fn is_api_visibility(visibility: &str) -> bool {
    matches!(visibility, "public" | "protected")
}

/// The identity of an API member: its spelling by kind, name and descriptor, and whether it
/// is a constructor, which is spelled like a method that is named after its class.
type ApiMemberKey = (String, bool);

/// The public and protected members of a class.
fn api_members(description: &ClassDescription) -> BTreeMap<ApiMemberKey, &ClassMemberDescription> {
    let method_key = |member: &ClassMemberDescription, is_constructor| {
        let spelling = format!("method:{}{}", member.name, member.descriptor);
        (spelling, is_constructor)
    };
    let constructors = description
        .constructors
        .iter()
        .map(|member| (method_key(member, true), member));
    let methods = description
        .methods
        .iter()
        .map(|member| (method_key(member, false), member));
    let fields = description.fields.iter().map(|member| {
        let spelling = format!("field:{}:{}", member.name, member.descriptor);
        ((spelling, false), member)
    });
    constructors
        .chain(methods)
        .chain(fields)
        .filter(|(_, member)| is_api_visibility(&member.visibility))
        .collect()
}

/// The modifiers that are part of the API contract: visibility, `static`, `final`, `abstract`.
fn api_modifiers(visibility: &str, modifiers: &[String]) -> Vec<String> {
    std::iter::once(visibility)
        .chain(
            modifiers
                .iter()
                .map(String::as_str)
                .filter(|modifier| matches!(*modifier, "static" | "final" | "abstract")),
        )
        .map(str::to_owned)
        .collect()
}

/// Changes of a class and of its members that exist in both versions, in a deterministic
/// order: the class first, then the members by key.
fn api_changes(
    previous: &ClassDescription,
    current: &ClassDescription,
    previous_members: &BTreeMap<ApiMemberKey, &ClassMemberDescription>,
    current_members: &BTreeMap<ApiMemberKey, &ClassMemberDescription>,
) -> Vec<ApiChange> {
    let mut changes = Vec::new();
    let mut compare = |change_kind, member: Option<&str>, previous: Vec<String>, current| {
        if previous != current {
            changes.push(ApiChange {
                change_kind,
                member: member.map(str::to_owned),
                previous,
                current,
            });
        }
    };
    compare(
        ApiChangeKind::ClassModifiersChanged,
        None,
        api_modifiers(&previous.visibility, &previous.modifiers),
        api_modifiers(&current.visibility, &current.modifiers),
    );
    compare(
        ApiChangeKind::PermittedSubclassesChanged,
        None,
        previous.permitted_subclasses.clone(),
        current.permitted_subclasses.clone(),
    );
    for (key, previous_member) in previous_members {
        let Some(current_member) = current_members.get(key) else {
            continue;
        };
        // A bridge method is a compiler artifact without a declaration of its own.
        if [previous_member, current_member]
            .iter()
            .any(|member| member.modifiers.iter().any(|modifier| modifier == "bridge"))
        {
            continue;
        }
        compare(
            ApiChangeKind::MemberModifiersChanged,
            Some(&key.0),
            api_modifiers(&previous_member.visibility, &previous_member.modifiers),
            api_modifiers(&current_member.visibility, &current_member.modifiers),
        );
        compare(
            ApiChangeKind::ThrowsChanged,
            Some(&key.0),
            previous_member.throws.clone(),
            current_member.throws.clone(),
        );
    }
    changes
}

fn is_text_resource(entry: &str) -> bool {
    if entry == "META-INF/MANIFEST.MF" || entry.starts_with("META-INF/services/") {
        return true;
    }
    let extension = entry.rsplit_once('.').map(|(_, extension)| extension);
    matches!(
        extension,
        Some(
            "conf"
                | "config"
                | "factories"
                | "imports"
                | "json"
                | "list"
                | "properties"
                | "txt"
                | "xml"
                | "yaml"
                | "yml"
        )
    )
}

/// Length of `bytes` without a trailing UTF-8 sequence cut off by truncation;
/// invalid bytes elsewhere are kept for lossy decoding.
fn complete_utf8_prefix_len(bytes: &[u8]) -> usize {
    let mut offset = 0;
    loop {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => match error.error_len() {
                Some(invalid_len) => offset += error.valid_up_to() + invalid_len,
                None => return offset + error.valid_up_to(),
            },
        }
    }
}

fn matching_context(text: &str, query: &str) -> Option<(usize, String)> {
    text.lines().enumerate().find_map(|(index, line)| {
        line.to_lowercase().contains(query).then(|| {
            let context = line.chars().take(240).collect::<String>();
            (index + 1, context)
        })
    })
}

fn artifact_file_status(
    key: &ArtifactKey,
    file_name: &str,
    path: &Path,
) -> Option<ArtifactFileStatus> {
    let (stem, extension) = file_name.rsplit_once('.')?;
    if !matches!(extension, "jar" | "pom" | "module" | "xml") {
        return None;
    }
    let expected_stem = format!("{}-{}", key.artifact_id, key.version);
    let classifier = stem
        .strip_prefix(&expected_stem)
        .and_then(|suffix| suffix.strip_prefix('-'))
        .filter(|suffix| !suffix.is_empty())
        .map(str::to_owned)
        .or_else(|| (stem != expected_stem).then(|| "snapshot_variant".to_owned()));
    let readable = (extension == "jar").then(|| {
        File::open(path)
            .ok()
            .and_then(|file| ZipArchive::new(file).ok())
            .is_some()
    });
    Some(ArtifactFileStatus {
        file_name: file_name.to_owned(),
        kind: extension.to_owned(),
        classifier,
        readable,
        skipped_oversized_classes: None,
    })
}

/// The effective class files of one binary JAR above `max_entry_bytes`, the ones the index
/// skips for their size; `None` when the archive cannot be read or its central directory is
/// above the preflight limits. An entry read that exceeds an archive limit is an error.
/// Each JAR has its own budget, so the count does not depend on the other files.
fn count_oversized_classes(path: &Path, max_entry_bytes: usize) -> Result<Option<usize>> {
    let cancel = crate::blocking::current_token();
    let file = match preflight_archive(path, &mut ArchiveBudget::configured(), &cancel) {
        Ok(file) => file,
        Err(error) if error.is::<Cancelled>() => return Err(error),
        Err(_) => return Ok(None),
    };
    let Ok(mut archive) = ClassArchive::open_zip(path, file) else {
        return Ok(None);
    };
    let class_entries = match read_jar_index_from(&mut archive) {
        Ok(index) => index.class_entries,
        Err(error) if error.is::<ArchiveLimit>() => return Err(error),
        Err(_) => return Ok(None),
    };
    let mut oversized = 0;
    for entry_path in class_entries.values() {
        crate::blocking::checkpoint()?;
        if archive
            .indexed_entry(entry_path)
            .is_ok_and(|entry| entry.size() > max_entry_bytes as u64)
        {
            oversized += 1;
        }
    }
    Ok(Some(oversized))
}

#[cfg(test)]
#[path = "../tests/unit/index.rs"]
mod tests;
