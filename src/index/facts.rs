//! The hierarchy, reference and provider facts of one binary JAR.

use std::{collections::BTreeMap, mem::size_of, sync::Arc};

use anyhow::Result;
use cafebabe::{
    ClassFile,
    attributes::{AttributeData, AttributeInfo},
    constant_pool::ConstantPoolItem,
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use super::probe;
use super::{
    AddProvider, ArchiveLimit, Claim, ClassArchive, ClassReferenceKind, FactStringPool,
    IndexedClassFacts, IndexedProvider, IndexedReference, IndexedTypeParent, MemoryBudgetExceeded,
    ProviderDescriptorKind, ProviderPool, TypeRelation, binary_name, catch_parser_panic, memory,
    parse_class, read_whole_entry, source_file_name,
};

/// The classfile and descriptor facts of one binary JAR.
#[derive(Default)]
pub(super) struct JarFacts {
    pub(super) class_facts: Vec<IndexedClassFacts>,
    pub(super) providers: Vec<IndexedProvider>,
    pub(super) fact_strings: Vec<Arc<str>>,
    pub(super) skipped_classes: usize,
    pub(super) skipped_oversized_classes: usize,
}

/// The `error_kind` of a class file above `MAX_SOURCE_BYTES`.
const SIZE_LIMIT: &str = "size_limit";

/// Why one class file contributes no facts, as a stable `error_kind` category.
type SkippedClass = &'static str;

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
    match read_whole_entry(&mut entry, max_entry_bytes) {
        Ok(Some(bytes)) => Ok(Ok(bytes)),
        Ok(None) => Ok(Err(SIZE_LIMIT)),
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

pub(super) fn collect_jar_facts(
    archive: &mut ClassArchive,
    entries: &[String],
    class_entries: &BTreeMap<String, String>,
    max_entry_bytes: usize,
    cancel: &CancellationToken,
    claim: &mut Claim<'_>,
) -> Result<JarFacts> {
    let mut collector = FactCollector::default();
    for entry_path in class_entries.values() {
        crate::blocking::checkpoint_token(cancel)?;
        #[cfg(test)]
        probe::emit(&archive.path, probe::Event::ClassFile);
        match read_class_bytes(archive, entry_path, max_entry_bytes)? {
            Ok(bytes) => collector.add_class(&bytes, entry_path, claim)?,
            Err(error_kind) => collector.skip(error_kind),
        }
    }
    for entry_path in entries.iter().filter(|entry| is_provider_descriptor(entry)) {
        crate::blocking::checkpoint_token(cancel)?;
        if let Some(text) = read_descriptor_text(archive, entry_path, max_entry_bytes)? {
            collector.add_descriptor(entry_path, &text, claim)?;
        }
    }
    Ok(collector.finish())
}

/// The text of one provider descriptor, cut at `max_entry_bytes`; `None` for one that is
/// declared larger, cannot be read or is not UTF-8.
fn read_descriptor_text(
    archive: &mut ClassArchive,
    entry_path: &str,
    max_entry_bytes: usize,
) -> Result<Option<String>> {
    let Ok(Some(mut entry)) = archive.by_name(entry_path) else {
        return Ok(None);
    };
    if entry.size() > max_entry_bytes as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    match entry.read_bounded(max_entry_bytes, &mut bytes) {
        Ok(()) => {}
        Err(error) if error.is::<ArchiveLimit>() => return Err(error),
        Err(_) => return Ok(None),
    }
    bytes.truncate(max_entry_bytes);
    Ok(String::from_utf8(bytes).ok())
}

/// The facts collected from one JAR so far.
#[derive(Default)]
struct FactCollector {
    class_facts: Vec<IndexedClassFacts>,
    providers: ProviderPool,
    strings: FactStringPool,
    /// Estimated bytes of `class_facts`.
    fact_bytes: usize,
    skipped_classes: usize,
    skipped_oversized_classes: usize,
    /// The category of the first skipped class file stands for the whole warning.
    first_skip: Option<SkippedClass>,
}

impl FactCollector {
    fn skip(&mut self, error_kind: SkippedClass) {
        self.skipped_classes += 1;
        self.skipped_oversized_classes += usize::from(error_kind == SIZE_LIMIT);
        self.first_skip.get_or_insert(error_kind);
    }

    /// Adds the facts of one class file, or counts it as skipped when it cannot be parsed.
    fn add_class(
        &mut self,
        bytes: &[u8],
        entry_path: &str,
        claim: &mut Claim<'_>,
    ) -> Result<(), MemoryBudgetExceeded> {
        let Ok(parsed) = parse_class(bytes) else {
            self.skip("class_format");
            return Ok(());
        };
        let source_class_name = binary_name(&parsed.this_class);
        if source_class_name == "module-info" {
            return self.add_module(&parsed, entry_path, claim);
        }
        // Constant pool items are converted only while they are iterated, which can panic
        // like the parser (see `parse_class`). They are collected before anything of the class
        // is interned: a skipped class leaves no string that the memory claim would not cover.
        let Some(items) = catch_parser_panic(|| parsed.constantpool_iter().collect::<Vec<_>>())
        else {
            self.skip("class_format");
            return Ok(());
        };
        let source_class = self.strings.intern(&source_class_name);
        let parents = self.type_parents(&parsed);
        let mut references = items
            .into_iter()
            .filter_map(|item| indexed_reference(&source_class_name, item, &mut self.strings))
            .collect::<Vec<_>>();
        references.sort_unstable();
        references.dedup();
        let source_file =
            source_file_name(&parsed.attributes).map(|name| self.strings.intern(name));
        if source_file.is_some() || !parents.is_empty() || !references.is_empty() {
            let facts = IndexedClassFacts {
                source_class,
                source_file,
                parents,
                references,
            };
            self.fact_bytes += size_of::<IndexedClassFacts>() + memory::class_fact_bytes(&facts);
            self.class_facts.push(facts);
        }
        claim.cover_facts(
            (self.fact_bytes + self.providers.bytes + self.strings.held_bytes()) as u64,
        )
    }

    /// The superclass and interfaces of a class.
    fn type_parents(&mut self, parsed: &ClassFile<'_>) -> Vec<IndexedTypeParent> {
        let mut parents = Vec::new();
        if let Some(super_class) = &parsed.super_class {
            parents.push(IndexedTypeParent {
                parent: self.strings.intern(&binary_name(super_class)),
                relation: TypeRelation::Extends,
            });
        }
        for interface in &parsed.interfaces {
            parents.push(IndexedTypeParent {
                parent: self.strings.intern(&binary_name(interface)),
                relation: TypeRelation::Implements,
            });
        }
        parents.sort_unstable();
        parents.dedup();
        parents
    }

    /// The providers that a `module-info` class file declares.
    fn add_module(
        &mut self,
        parsed: &ClassFile<'_>,
        entry_path: &str,
        claim: &mut Claim<'_>,
    ) -> Result<(), MemoryBudgetExceeded> {
        self.strings.intern("module-info");
        let other = self.fact_bytes + self.strings.held_bytes();
        collect_module_providers(&parsed.attributes, entry_path, &mut |provider| {
            claim.cover_facts((other + self.providers.insert(provider)) as u64)
        })
    }

    /// Adds the providers that one text descriptor declares.
    fn add_descriptor(
        &mut self,
        entry_path: &str,
        text: &str,
        claim: &mut Claim<'_>,
    ) -> Result<(), MemoryBudgetExceeded> {
        let other = self.fact_bytes + self.strings.held_bytes();
        collect_text_providers(entry_path, text, &mut |provider| {
            claim.cover_facts((other + self.providers.insert(provider)) as u64)
        })
    }

    fn finish(self) -> JarFacts {
        if let Some(error_kind) = self.first_skip {
            warn_skipped_classes(
                self.skipped_classes,
                self.skipped_oversized_classes,
                error_kind,
            );
        }
        JarFacts {
            class_facts: self.class_facts,
            providers: self.providers.values.into_iter().collect(),
            fact_strings: self.strings.into_values(),
            skipped_classes: self.skipped_classes,
            skipped_oversized_classes: self.skipped_oversized_classes,
        }
    }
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
