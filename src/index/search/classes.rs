//! Name searches over JARs, classes and members, and class descriptions.

use std::collections::{BTreeMap, BinaryHeap};

use anyhow::Result;

#[cfg(test)]
use crate::index::MEMBER_CANDIDATES_PEAK;
use crate::index::{
    ArchiveLimit, ClassArchive, ClassDescription, ClassEntry, ClassList, ClassLocation,
    ClassMemberMatch, ClassMemberMatchKind, EntryMatch, JarSummary, MavenIndex,
    normalize_class_query, note_scanned_unit, read_class_description, read_class_description_from,
};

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
    pub(in crate::index) fn new(limit: usize) -> Self {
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

/// Calls `found` with the kind, name and signature of every member and annotation of
/// `description` that matches `query`.
pub(in crate::index) fn collect_member_matches(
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

impl MavenIndex {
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
}
