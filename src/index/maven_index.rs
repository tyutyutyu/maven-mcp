//! The project index, its statistics and the selection of its JARs and classes.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
};

use anyhow::Result;

#[cfg(test)]
use super::SUMMARIES_BUILT;
use super::{
    ArtifactKey, ClassEntry, HierarchyEdge, IndexStats, JarRecord, JarSummary, TESTS_CLASSIFIER,
};

#[derive(Debug)]
pub struct MavenIndex {
    pub(super) root: PathBuf,
    pub(super) jars: Vec<JarRecord>,
    /// Sources JAR per artifact, keyed by the binary classifier it documents
    /// (see [`documented_classifier`](super::documented_classifier)).
    pub(super) source_jars: HashMap<ArtifactKey, HashMap<Option<String>, usize>>,
    /// Lower-cased class name to every binary JAR class with that name, ordered by exact
    /// name, then JAR. Names that differ only in letter case share a key.
    pub(super) class_locations: HashMap<String, Vec<ClassEntry>>,
    /// Exact class names among all `class_locations` entries.
    pub(super) unique_class_count: usize,
    /// ASCII-lowercased parent type name to its direct children in the deterministic search
    /// order (child name, JAR path, relation); see `build_children_by_parent` in `build`.
    pub(super) children_by_parent: HashMap<String, Vec<HierarchyEdge>>,
    pub(super) artifacts: BTreeMap<(String, String), BTreeSet<String>>,
    pub(super) max_results: usize,
    pub(super) max_source_bytes: usize,
    /// Set when reactor class directories changed while this index was built from them.
    pub(super) stale_reactor_outputs: bool,
    /// Selectors of the reactor modules whose class directories did not exist.
    pub(super) unbuilt_modules: Vec<String>,
}

pub(super) fn matches_selector(jar: &JarRecord, selector: &str) -> bool {
    let selector = selector.trim();
    jar.coordinate().eq_ignore_ascii_case(selector)
        || jar.relative_path.eq_ignore_ascii_case(selector)
        || jar
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(selector))
}

pub(super) fn normalize_class_query(value: &str) -> String {
    value
        .trim()
        .trim_end_matches(".class")
        .replace(['/', '\\'], ".")
}

/// A single-class lookup whose class name matches several names that differ only in letter
/// case and spells none of them exactly.
#[derive(Debug)]
pub struct AmbiguousClassName {
    /// The first matching names in name order, at most `MAX_RESULTS`.
    pub(super) candidates: Vec<String>,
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

impl MavenIndex {
    /// The classes that a single-class tool acts on. Among the classes of the selected JARs
    /// whose name equals `query` ignoring letter case, these are the ones spelled exactly
    /// like `query`, otherwise all of them when they share one spelling.
    pub(super) fn resolve_class(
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

    pub(super) fn class_name_of(&self, entry: ClassEntry) -> &str {
        &self.jars[entry.jar].classes[entry.class]
    }

    pub fn mark_stale_reactor_outputs(&mut self) {
        self.stale_reactor_outputs = true;
    }

    pub fn has_stale_reactor_outputs(&self) -> bool {
        self.stale_reactor_outputs
    }

    /// Records the reactor modules that the index was built without.
    pub fn set_unbuilt_modules(&mut self, modules: Vec<String>) {
        self.unbuilt_modules = modules;
    }

    /// The reactor modules that the index was built without, because they are not built.
    pub fn unbuilt_modules(&self) -> &[String] {
        &self.unbuilt_modules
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

    /// The index of the sources JAR of `binary`, following [`source_jar_candidates`](super::source_jar_candidates): the one
    /// published for its classifier, otherwise, for a classifier other than `tests`, the one
    /// of the unclassified artifact.
    pub(super) fn source_jar_of(&self, binary: &JarRecord) -> Option<usize> {
        let by_classifier = self.source_jars.get(&binary.key)?;
        let exact = by_classifier.get(&binary.classifier);
        match binary.classifier.as_deref() {
            None | Some(TESTS_CLASSIFIER) => exact,
            Some(_) => exact.or_else(|| by_classifier.get(&None)),
        }
        .copied()
    }

    pub(super) fn source_jar_count(&self) -> usize {
        self.source_jars.values().map(HashMap::len).sum()
    }

    /// Whether the sources JAR at `source_index` is selected: directly by `selector`, or as
    /// the sources JAR of a selected binary JAR (see [`Self::source_jar_of`]).
    pub(super) fn source_matches_selector(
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

    pub(super) fn selected_jars(&self, selector: Option<&str>) -> Vec<&JarRecord> {
        self.jars
            .iter()
            .filter(|jar| selector.is_none_or(|value| matches_selector(jar, value)))
            .collect()
    }

    pub(super) fn limit(&self, requested: Option<usize>) -> usize {
        requested
            .unwrap_or(self.max_results)
            .clamp(1, self.max_results)
    }

    pub(super) fn summary(&self, jar: &JarRecord) -> JarSummary {
        #[cfg(test)]
        SUMMARIES_BUILT.with(|built| built.set(built.get() + 1));
        jar.summary()
    }
}
