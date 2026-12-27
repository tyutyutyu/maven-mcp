//! The project index: Maven layout recognition, JAR and class directory processing, the
//! in-memory index and all search operations. Each topic lives in its own module below
//! `index/`; this file only declares them and names what they share.

mod api_diff;
mod archive;
mod archive_scan;
mod bounded_read;
mod build;
mod classfile;
mod declaration_source;
mod entry_names;
mod facts;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;
mod health;
mod index_workers;
mod instrumentation;
mod javadoc_jar;
mod layout;
mod maven_index;
mod memory;
mod model;
mod persisted;
mod pom;
#[cfg(test)]
#[path = "../tests/unit/index_probe.rs"]
mod probe;
mod reactor;
mod record;
pub(crate) mod repository_root;
mod search;

pub use build::{BuildResources, RecordReuse, ScopedIndex};
pub use classfile::in_class_parser;
pub use layout::{ArtifactOutsideRepository, validate_exact_coordinate};
pub use maven_index::{AmbiguousClassName, MavenIndex};
pub use memory::{BuildMemory, MemoryBudgetExceeded, UnlimitedMemory};
pub use model::{
    ApiChange, ApiChangeKind, ArtifactApiDiff, ArtifactFileStatus, ArtifactHealth, ClassApiChange,
    ClassDescription, ClassKind, ClassList, ClassLocation, ClassMemberDescription,
    ClassMemberMatch, ClassMemberMatchKind, ClassReference, ClassReferenceKind,
    DeclarationCandidate, DeclarationDoc, DeclarationDocLookup, DeclarationKind, DeclarationSource,
    DeclarationSourceLookup, DocumentationOrigin, EntryMatch, IndexStats, InnerClassDescription,
    JarContentMatch, JarContentSearch, JarEntryContent, JarEntryContentKind, JarSummary,
    PomCoordinate, PomDependency, PomDescriptor, PomDescriptorLookup, PomExclusion,
    ProviderDescriptorKind, ProviderFact, RecordComponentDescription, ReferenceDirection,
    SourceMatch, SourceResult, SourceSearch, TypeHierarchyMatch, TypeRelation,
    UnresolvedDeclaration, UnresolvedDeclarationReason,
};
pub use persisted::{
    FreshRecord, PersistableRecord, PersistedRecords, SETTLED_AGE, is_settled, was_settled_at,
};
pub use reactor::{ReactorLayout, UnindexedClasspathEntry, UnindexedReason};

pub(crate) use archive::directory_entry_path;
pub(crate) use bounded_read::ArchiveLimit;
pub(crate) use classfile::{annotation_names, parse_class};
pub(crate) use index_workers::extra_worker_bytes;
pub(crate) use layout::{relative_slash_path, source_jar_candidates};
pub(crate) use reactor::source_jar_stamp_paths;
pub(crate) use search::content::source_regex;

#[cfg(any(test, feature = "fuzzing"))]
use api_diff::public_class_api;
#[cfg(any(test, feature = "fuzzing"))]
use archive::ArchiveLimits;
#[cfg(test)]
use archive::manifest_declares_multi_release;
use archive::{
    ArchiveBudget, ArchiveEntry, ClassArchive, JarIndex, VERSIONED_ENTRY_PREFIX,
    class_name_from_entry, effective_class_entries, file_label, preflight_directory,
    read_jar_index_from, read_whole_entry,
};
use archive_scan::{ArchiveFile, ENTRIES_PER_CHECKPOINT, entry_name_limit, preflight_archive};
use bounded_read::{BoundedEntryReader, InflateBudget, take, total_with};
#[cfg(test)]
use build::load_jar_record;
use classfile::{
    binary_name, catch_parser_panic, read_class_description, read_class_description_from,
    read_indexed_class, source_file_name,
};
use declaration_source::{SliceOutcome, SourceLanguage, SourceOutline};
use entry_names::{EntryNames, NamedArchive, is_addressable};
use facts::{JarFacts, collect_jar_facts};
use instrumentation::note_scanned_unit;
#[cfg(test)]
use instrumentation::{
    ARCHIVE_OPENS, CANCEL_AT_UNIT, MEMBER_CANDIDATES_PEAK, SCANNED_UNITS, SUMMARIES_BUILT,
};
#[cfg(test)]
use layout::parse_coordinate;
use layout::{
    JAVADOC_CLASSIFIER, SOURCES_CLASSIFIER, TEST_JAVADOC_CLASSIFIER, TEST_SOURCES_CLASSIFIER,
    TESTS_CLASSIFIER, attached_jar_candidates, collect_repository_jars, contained_artifact_path,
    documented_classifier, exact_binary_jar_path, parse_exact_coordinate, repository_identity,
};
use maven_index::{matches_selector, normalize_class_query};
use memory::Claim;
use reactor::scoped_identity;
use record::{
    AddProvider, ArtifactKey, ClassEntry, FactStringId, FactStringPool, HierarchyEdge,
    IndexedClassFacts, IndexedProvider, IndexedReference, IndexedTypeParent, JarIdentity,
    JarRecord, ProviderPool,
};
#[cfg(test)]
use search::classes::collect_member_matches;
use search::source::{SourceBudgets, SourceEntryNames, read_source};

/// How many classes, hierarchy edges or JAR entries a search over the in-memory facts visits
/// between two cancellation checkpoints; one unit costs a few comparisons. A search that reads class
/// files checks before every one.
const SCAN_CHECKPOINT_INTERVAL: usize = 256;

// The names that the unit tests below `tests/unit/index/` take through `use super::*`.
#[cfg(test)]
use {
    crate::blocking::Cancelled,
    anyhow::{Result, bail},
    archive_scan::MAX_CENTRAL_DIRECTORY_BYTES,
    std::{
        collections::BTreeSet,
        fs::{self, File},
        io::Read,
        mem::size_of,
        os::unix::ffi::OsStrExt,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    },
    tokio_util::sync::CancellationToken,
    zip::ZipArchive,
};

#[cfg(test)]
#[path = "../tests/unit/index.rs"]
mod tests;
