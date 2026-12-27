//! What a project index holds in memory: the deterministic size estimate of its parts, the
//! upper bound known before an artifact is read, and the claims a running build makes on the
//! memory budget of its caller.
//!
//! The estimate models the heap blocks of the containers, with the block rounding of glibc and
//! the node and table sizes of the standard library maps. `tests/index_memory.rs` compares it
//! with a measured allocation.

use std::{collections::HashSet, error::Error, fmt, mem::size_of, path::Path, sync::Arc};

use super::{
    ArtifactKey, ClassEntry, HierarchyEdge, IndexedClassFacts, IndexedProvider, IndexedReference,
    IndexedTypeParent, JarRecord, MavenIndex, documented_classifier,
};

/// Class facts one artifact may accumulate beyond its claim while it is read.
const UNCOVERED_FACT_BYTES: u64 = 1 << 20;

/// Upper bound of what one artifact adds besides its entries and its paths.
const BOUND_PER_ARTIFACT: u64 = 2_048;
/// Upper bound of the containers that one entry adds, a class included, besides its name.
const BOUND_PER_ENTRY: u64 = 512;
/// How often the index holds an entry name: the entry list, the class list, both sides of the
/// effective class entries and the class lookup.
const BOUND_NAME_COPIES: u64 = 5;

/// The memory budget a build charges while it runs, owned by the caller.
pub trait BuildMemory: Sync {
    /// Claims `bytes` more; an error ends the build.
    fn grow(&self, bytes: u64) -> Result<(), MemoryBudgetExceeded>;
    /// Gives back `bytes` of what was claimed.
    fn shrink(&self, bytes: u64);
}

/// A build that no budget limits.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnlimitedMemory;

impl BuildMemory for UnlimitedMemory {
    fn grow(&self, _bytes: u64) -> Result<(), MemoryBudgetExceeded> {
        Ok(())
    }

    fn shrink(&self, _bytes: u64) {}
}

/// The memory budget cannot hold the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudgetExceeded {
    pub needed: u64,
    pub limit: u64,
}

impl fmt::Display for MemoryBudgetExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "building this project index needs an estimated {} bytes, which exceeds MAX_PROJECT_INDEX_BYTES ({})",
            self.needed, self.limit
        )
    }
}

impl Error for MemoryBudgetExceeded {}

/// What one artifact holds of the build's budget: first the upper bound of its preflight,
/// then its measured size. A claim that is dropped unsettled is given back.
pub(super) struct Claim<'a> {
    memory: &'a dyn BuildMemory,
    bound: u64,
    held: u64,
}

impl<'a> Claim<'a> {
    pub(super) fn new(
        memory: &'a dyn BuildMemory,
        bound: u64,
    ) -> Result<Self, MemoryBudgetExceeded> {
        memory.grow(bound)?;
        Ok(Self {
            memory,
            bound,
            held: bound,
        })
    }

    /// Extends the claim while class facts accumulate, which the entry names do not bound.
    pub(super) fn cover_facts(&mut self, facts: u64) -> Result<(), MemoryBudgetExceeded> {
        let wanted = self.bound.saturating_add(facts);
        if wanted > self.held.saturating_add(UNCOVERED_FACT_BYTES) {
            self.memory.grow(wanted - self.held)?;
            self.held = wanted;
        }
        Ok(())
    }

    /// Keeps exactly `bytes` for the rest of the build.
    pub(super) fn settle(mut self, bytes: u64) -> Result<(), MemoryBudgetExceeded> {
        if bytes > self.held {
            self.memory.grow(bytes - self.held)?;
        } else {
            self.memory.shrink(self.held - bytes);
        }
        self.held = 0;
        Ok(())
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if self.held > 0 {
            self.memory.shrink(self.held);
        }
    }
}

/// Upper bound, known after the preflight and before the entry names are collected, of what
/// the artifact at `path` with `entries` entries and `name_bytes` of decoded names adds to
/// the index. Class facts are not part of it.
pub(super) fn preflight_bound(path: &Path, entries: u64, name_bytes: u64) -> u64 {
    // The index holds the absolute and the repository-relative path, and the coordinate.
    let paths = 3 * path.as_os_str().len() as u64;
    (BOUND_PER_ARTIFACT + paths)
        .saturating_add(entries.saturating_mul(BOUND_PER_ENTRY))
        .saturating_add(name_bytes.saturating_mul(BOUND_NAME_COPIES))
}

/// Bytes of the heap block of an allocation: an 8-byte header, rounded up to 16, at least 32.
pub(super) fn block(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        (bytes + 8).next_multiple_of(16).max(32)
    }
}

fn text(value: &str) -> usize {
    block(value.len())
}

pub(super) fn array<T>(length: usize) -> usize {
    block(length * size_of::<T>())
}

/// The one table of a `HashMap` of `length` entries of type `T`.
pub(super) fn hash_table<T>(length: usize) -> usize {
    let buckets = match length {
        0 => return 0,
        1..=3 => 4,
        4..=7 => 8,
        8..=14 => 16,
        _ => (length * 8 / 7).next_power_of_two(),
    };
    // One control byte per bucket and one group of them more.
    block(buckets * (size_of::<T>() + 1) + 16)
}

/// The nodes of a `BTreeMap` or `BTreeSet` of `length` elements of type `T`, each of which
/// holds up to eleven.
fn tree<T>(length: usize) -> usize {
    let leaf = 11 * size_of::<T>() + 16;
    let leaves = length.div_ceil(11);
    let parents = if leaves > 1 { leaves.div_ceil(12) } else { 0 };
    leaves * block(leaf) + parents * block(leaf + 12 * size_of::<usize>())
}

/// The heap blocks of one record.
fn record_bytes(jar: &JarRecord) -> usize {
    let strings = |values: &[String]| {
        array::<String>(values.len()) + values.iter().map(|value| text(value)).sum::<usize>()
    };
    text(&jar.key.group_id)
        + text(&jar.key.artifact_id)
        + text(&jar.key.version)
        + jar.classifier.as_deref().map_or(0, text)
        + text(&jar.relative_path)
        + block(jar.path.as_os_str().len())
        + strings(&jar.classes)
        + strings(&jar.entries)
        + tree::<(String, String)>(jar.class_entries.len())
        + jar
            .class_entries
            .iter()
            .map(|(logical, physical)| text(logical) + text(physical))
            .sum::<usize>()
        + array::<Arc<str>>(jar.fact_strings.len())
        + jar
            .fact_strings
            .iter()
            .map(|value| fact_string_bytes(value))
            .sum::<usize>()
        + array::<IndexedClassFacts>(jar.class_facts.len())
        + jar.class_facts.iter().map(class_fact_bytes).sum::<usize>()
        + array::<IndexedProvider>(jar.providers.len())
        + jar.providers.iter().map(provider_text_bytes).sum::<usize>()
}

fn provider_text_bytes(provider: &IndexedProvider) -> usize {
    text(&provider.service) + provider.provider.as_deref().map_or(0, text) + text(&provider.entry)
}

/// What one provider adds while its artifact is read: its slots in the collecting set and in
/// the record's list, and its strings.
pub(super) fn provider_bytes(provider: &IndexedProvider) -> usize {
    2 * size_of::<IndexedProvider>() + provider_text_bytes(provider)
}

/// The shared allocation of one fact string with its two reference counts.
pub(super) fn fact_string_bytes(value: &str) -> usize {
    block(2 * size_of::<usize>() + value.len())
}

/// The heap blocks below the facts of one class.
pub(super) fn class_fact_bytes(facts: &IndexedClassFacts) -> usize {
    array::<IndexedTypeParent>(facts.parents.len())
        + array::<IndexedReference>(facts.references.len())
}

/// What a finished record holds in the index, its share of the lookup tables included. It is
/// rather above that share than below it, because the artifacts share table entries.
pub(super) fn jar_bytes(jar: &JarRecord) -> u64 {
    // A table has at most 16 buckets per 7 entries.
    let slot = |size: usize| 16 * (size + 1) / 7;
    let coordinate = text(&jar.key.group_id) + text(&jar.key.artifact_id) + text(&jar.key.version);
    let mut total = size_of::<JarRecord>() + record_bytes(jar);
    total += coordinate + tree::<String>(1);
    if documented_classifier(jar.classifier.as_deref()).is_some() {
        total += coordinate
            + slot(size_of::<(ArtifactKey, [usize; 6])>())
            + hash_table::<(Option<String>, usize)>(1);
    } else {
        total += jar
            .classes
            .iter()
            .map(|name| {
                text(name) + array::<ClassEntry>(1) + slot(size_of::<(String, Vec<ClassEntry>)>())
            })
            .sum::<usize>();
        let mut parents = HashSet::new();
        for fact in jar.class_facts.iter().flat_map(|facts| &facts.parents) {
            total += size_of::<HierarchyEdge>();
            if parents.insert(fact.parent) {
                total += text(jar.fact_string(fact.parent))
                    + slot(size_of::<(String, Vec<HierarchyEdge>)>());
            }
        }
    }
    total as u64
}

impl MavenIndex {
    /// Deterministic estimate of the heap retained by this index. It is a budgeting figure,
    /// not an allocator measurement.
    pub fn estimated_bytes(&self) -> u64 {
        let mut total = size_of::<Self>()
            + block(self.root.as_os_str().len())
            + array::<JarRecord>(self.jars.len())
            + self.jars.iter().map(record_bytes).sum::<usize>();
        total += hash_table::<(ArtifactKey, [usize; 6])>(self.source_jars.len());
        total += self
            .source_jars
            .iter()
            .map(|(key, by_classifier)| {
                text(&key.group_id)
                    + text(&key.artifact_id)
                    + text(&key.version)
                    + hash_table::<(Option<String>, usize)>(by_classifier.len())
                    + by_classifier
                        .keys()
                        .map(|classifier| classifier.as_deref().map_or(0, text))
                        .sum::<usize>()
            })
            .sum::<usize>();
        total += hash_table::<(String, Vec<ClassEntry>)>(self.class_locations.len());
        total += self
            .class_locations
            .iter()
            .map(|(name, entries)| text(name) + array::<ClassEntry>(entries.len()))
            .sum::<usize>();
        total += hash_table::<(String, Vec<HierarchyEdge>)>(self.children_by_parent.len());
        total += self
            .children_by_parent
            .iter()
            .map(|(parent, edges)| text(parent) + array::<HierarchyEdge>(edges.len()))
            .sum::<usize>();
        total += tree::<((String, String), [usize; 3])>(self.artifacts.len());
        total += self
            .artifacts
            .iter()
            .map(|((group, artifact), versions)| {
                text(group)
                    + text(artifact)
                    + tree::<String>(versions.len())
                    + versions.iter().map(|version| text(version)).sum::<usize>()
            })
            .sum::<usize>();
        total += array::<String>(self.unbuilt_modules.len())
            + self
                .unbuilt_modules
                .iter()
                .map(|selector| text(selector))
                .sum::<usize>();
        total as u64
    }
}
