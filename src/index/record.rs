//! What the index holds of one JAR or class directory.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;

use super::{
    ClassReferenceKind, JarFacts, JarIndex, JarSummary, MemoryBudgetExceeded,
    ProviderDescriptorKind, SourceEntryNames, TypeRelation, documented_classifier, memory,
};

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(super) struct ArtifactKey {
    pub(super) group_id: String,
    pub(super) artifact_id: String,
    pub(super) version: String,
}

/// Where a JAR is located and which Maven artifact it represents.
#[derive(Debug, Clone)]
pub(super) struct JarIdentity {
    pub(super) key: ArtifactKey,
    pub(super) classifier: Option<String>,
    pub(super) relative_path: String,
}

#[derive(Debug, Clone)]
pub(super) struct JarRecord {
    pub(super) key: ArtifactKey,
    pub(super) classifier: Option<String>,
    pub(super) relative_path: String,
    pub(super) path: PathBuf,
    pub(super) classes: Vec<String>,
    pub(super) entries: Vec<String>,
    /// Effective physical classfile entry per logical entry path
    /// (see [`effective_class_entries`](super::effective_class_entries)).
    pub(super) class_entries: BTreeMap<String, String>,
    /// Whether the manifest declares `Multi-Release: true`; `class_entries` follows from it.
    pub(super) multi_release: bool,
    pub(super) fact_strings: Vec<Arc<str>>,
    pub(super) class_facts: Vec<IndexedClassFacts>,
    pub(super) providers: Vec<IndexedProvider>,
    /// Effective class files of this binary JAR that could not be read or parsed, so they
    /// contribute no hierarchy, reference, or provider facts.
    pub(super) skipped_classes: usize,
    /// The part of `skipped_classes` that exceeds `MAX_SOURCE_BYTES`.
    pub(super) skipped_oversized_classes: usize,
    /// Entries that another entry of the same name replaces.
    pub(super) duplicate_entries: usize,
    /// Entries left out because no request could address their name.
    pub(super) unaddressable_entries: usize,
}

impl JarRecord {
    pub(super) fn new(
        path: &Path,
        identity: JarIdentity,
        index: JarIndex,
        facts: JarFacts,
    ) -> Self {
        Self {
            key: identity.key,
            classifier: identity.classifier,
            relative_path: identity.relative_path,
            path: path.to_owned(),
            classes: index.classes,
            entries: index.entries,
            class_entries: index.class_entries,
            multi_release: index.multi_release,
            fact_strings: facts.fact_strings,
            class_facts: facts.class_facts,
            providers: facts.providers,
            skipped_classes: facts.skipped_classes,
            skipped_oversized_classes: facts.skipped_oversized_classes,
            duplicate_entries: index.duplicate_entries,
            unaddressable_entries: index.unaddressable_entries,
        }
    }

    /// Whether this record is a sources JAR rather than a binary JAR.
    pub(super) fn is_source(&self) -> bool {
        documented_classifier(self.classifier.as_deref()).is_some()
    }

    /// Drops the spare capacity that building the lists left, so that the record holds what
    /// its size estimate counts.
    pub(super) fn compact(&mut self) {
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

    pub(super) fn coordinate(&self) -> String {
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

    pub(super) fn fact_string(&self, id: FactStringId) -> &str {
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
    pub(super) fn source_entry_names(&self, class_name: &str) -> SourceEntryNames {
        SourceEntryNames::new(class_name, self.source_file_of(class_name))
    }

    pub(super) fn summary(&self) -> JarSummary {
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

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct IndexedClassFacts {
    pub(super) source_class: FactStringId,
    /// The classfile `SourceFile` attribute when it names a Java or Kotlin file
    /// (see [`source_file_name`](super::source_file_name)).
    pub(super) source_file: Option<FactStringId>,
    pub(super) parents: Vec<IndexedTypeParent>,
    pub(super) references: Vec<IndexedReference>,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct IndexedTypeParent {
    pub(super) parent: FactStringId,
    pub(super) relation: TypeRelation,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct IndexedReference {
    pub(super) target_owner: FactStringId,
    pub(super) target_name: Option<FactStringId>,
    pub(super) target_descriptor: Option<FactStringId>,
    pub(super) kind: ClassReferenceKind,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(super) struct FactStringId(pub(super) NonZeroU32);

#[derive(Default)]
pub(super) struct FactStringPool {
    pub(super) ids: HashMap<Arc<str>, FactStringId>,
    pub(super) values: Vec<Arc<str>>,
    /// Estimated heap bytes of the pooled strings.
    string_bytes: usize,
}

impl FactStringPool {
    pub(super) fn intern(&mut self, value: &str) -> FactStringId {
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
    pub(super) fn held_bytes(&self) -> usize {
        self.string_bytes
            + memory::hash_table::<(Arc<str>, FactStringId)>(self.ids.len())
            + memory::array::<Arc<str>>(self.values.capacity())
    }

    pub(super) fn into_values(self) -> Vec<Arc<str>> {
        self.values
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct IndexedProvider {
    pub(super) service: String,
    pub(super) provider: Option<String>,
    pub(super) descriptor_kind: ProviderDescriptorKind,
    pub(super) entry: String,
}

/// The providers collected from one artifact with their estimated heap bytes.
#[derive(Default)]
pub(super) struct ProviderPool {
    pub(super) values: BTreeSet<IndexedProvider>,
    pub(super) bytes: usize,
}

impl ProviderPool {
    /// Adds `provider` unless it is already there, and returns what the pool holds then.
    pub(super) fn insert(&mut self, provider: IndexedProvider) -> usize {
        let bytes = memory::provider_bytes(&provider);
        if self.values.insert(provider) {
            self.bytes += bytes;
        }
        self.bytes
    }
}

/// Takes each provider as soon as it is parsed, so it is charged before the next one.
pub(super) type AddProvider<'a> =
    dyn FnMut(IndexedProvider) -> Result<(), MemoryBudgetExceeded> + 'a;

/// One class of one binary JAR: `jars[jar].classes[class]`.
#[derive(Debug, Clone, Copy)]
pub(super) struct ClassEntry {
    pub(super) jar: usize,
    pub(super) class: usize,
}

/// Position of one child-to-parent fact: `jars[jar].class_facts[class].parents[parent]`.
#[derive(Debug, Clone, Copy)]
pub(super) struct HierarchyEdge {
    pub(super) jar: usize,
    pub(super) class: usize,
    pub(super) parent: usize,
}
