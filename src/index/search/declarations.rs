//! The source and documentation of single declarations.

use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
};

use anyhow::{Context, Result};
use cafebabe::MethodAccessFlags;

use crate::index::{
    ArchiveBudget, ClassArchive, DeclarationCandidate, DeclarationDoc, DeclarationDocLookup,
    DeclarationKind, DeclarationSource, DeclarationSourceLookup, DocumentationOrigin,
    JAVADOC_CLASSIFIER, JarRecord, JarSummary, MavenIndex, SliceOutcome, SourceBudgets,
    SourceLanguage, SourceOutline, TEST_JAVADOC_CLASSIFIER, UnresolvedDeclaration,
    UnresolvedDeclarationReason, attached_jar_candidates, declaration_source, file_label,
    javadoc_jar, normalize_class_query, parse_class, read_indexed_class, read_source,
};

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
    let bytes = read_indexed_class(&mut archive, jar, class_name, max_bytes)?;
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
    pub(in crate::index) fn found(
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

    pub(in crate::index) fn documented(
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

    pub(in crate::index) fn unresolved(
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

impl MavenIndex {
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

    pub(in crate::index) fn declaration_source_within(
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
            let mut matching = declaration_candidates(
                binary,
                class_name,
                member_name.as_deref(),
                self.max_source_bytes,
            )?;
            matching.retain(|declaration| {
                descriptor.is_none_or(|expected| {
                    declaration.candidate.descriptor.as_deref() == Some(expected)
                })
            });
            if member_name.is_some() && descriptor.is_none() && matching.len() > 1 {
                ambiguous_candidates.extend(matching.into_iter().map(|value| value.candidate));
                continue;
            }
            let (located, unproven) = self.locate_in_sources(
                (binary, class_name),
                source_index,
                matching,
                budgets,
                &found,
            )?;
            results.extend(located);
            unresolved.extend(unproven);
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

    /// Looks up the `matching` declarations of one class in the sources JAR at
    /// `source_index`: what `found` makes of the located ones, and the ones that cannot be
    /// located.
    fn locate_in_sources<T>(
        &self,
        (binary, class_name): (&JarRecord, &str),
        source_index: usize,
        matching: Vec<ClassfileDeclaration>,
        budgets: &mut SourceBudgets,
        found: &impl Fn(LocatedSource<'_>, DeclarationCandidate, declaration_source::SourceSlice) -> T,
    ) -> Result<(Vec<T>, Vec<UnresolvedDeclaration>)> {
        let source_jar = &self.jars[source_index];
        let names = binary.source_entry_names(class_name);
        let mut results = Vec::new();
        let mut unresolved = Vec::new();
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
            return Ok((results, unresolved));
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
        Ok((results, unresolved))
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
}
