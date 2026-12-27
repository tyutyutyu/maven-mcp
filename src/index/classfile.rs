//! Parsing of class files and the description of one class.

use std::{cell::Cell, panic::AssertUnwindSafe};

use anyhow::{Context, Result};
use cafebabe::{
    ClassAccessFlags, ClassFile, FieldAccessFlags, MethodAccessFlags, ParseOptions,
    attributes::{
        Annotation, AttributeData, AttributeInfo, InnerClassAccessFlags, InnerClassEntry,
    },
};

use super::{
    ClassArchive, ClassDescription, ClassKind, ClassMemberDescription, InnerClassDescription,
    JarRecord, JarSummary, RecordComponentDescription, read_whole_entry,
};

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
pub(super) fn catch_parser_panic<T>(step: impl FnOnce() -> T) -> Option<T> {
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

pub(super) fn read_class_description(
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

/// The bytes of the indexed class file of `class_name` in `jar`, read through `archive`; a
/// class file above `max_bytes` is an error.
pub(super) fn read_indexed_class(
    archive: &mut ClassArchive,
    jar: &JarRecord,
    class_name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let entry_path = select_class_entry(jar, class_name)
        .with_context(|| format!("indexed class entry is missing for {class_name}"))?;
    let mut entry = archive.indexed_entry(entry_path)?;
    read_whole_entry(&mut entry, max_bytes)?
        .context("class entry exceeds configured MAX_SOURCE_BYTES limit")
}

/// Describes one class through an already opened archive of `jar`, so a caller that visits
/// many classes of the same JAR opens it and reads its central directory only once.
pub(super) fn read_class_description_from(
    archive: &mut ClassArchive,
    jar: &JarRecord,
    jar_summary: JarSummary,
    class_name: &str,
    max_bytes: usize,
    public_only: bool,
) -> Result<ClassDescription> {
    let bytes = read_indexed_class(archive, jar, class_name, max_bytes)?;
    let parsed =
        parse_class(&bytes).with_context(|| format!("cannot parse classfile for {class_name}"))?;
    Ok(describe(&parsed, jar_summary, public_only))
}

fn describe(
    parsed: &ClassFile<'_>,
    jar_summary: JarSummary,
    public_only: bool,
) -> ClassDescription {
    let mut interfaces = parsed
        .interfaces
        .iter()
        .map(|interface| binary_name(interface))
        .collect::<Vec<_>>();
    interfaces.sort();
    let (visibility, modifiers) = declared_access(parsed);
    let types = declared_types(parsed);
    let kind = class_kind(parsed, types.record_components.is_some());
    let (constructors, methods) = executable_members(parsed, public_only);
    ClassDescription {
        class_name: binary_name(&parsed.this_class),
        jar: jar_summary,
        class_file_version: parsed.major_version,
        kind,
        visibility: visibility.to_owned(),
        modifiers,
        generic_signature: generic_signature(&parsed.attributes),
        super_class: parsed.super_class.as_ref().map(|class| binary_name(class)),
        interfaces,
        record_components: types.record_components.unwrap_or_default(),
        permitted_subclasses: types.permitted_subclasses,
        nest_host: types.nest_host,
        inner_classes: member_classes(parsed, public_only),
        constructors,
        methods,
        fields: field_members(parsed, public_only),
        annotations: annotation_names(&parsed.attributes),
    }
}

/// The visibility and modifiers with which the class is declared.
fn declared_access(parsed: &ClassFile<'_>) -> (&'static str, Vec<String>) {
    let this_class: &str = &parsed.this_class;
    // A nested class has an `InnerClasses` entry for itself with the declared modifiers; its
    // class access flags are widened (`protected` to public, `private` to package-private).
    match inner_class_entries(&parsed.attributes)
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
    }
}

/// The member classes that the class declares, ordered by name.
fn member_classes(parsed: &ClassFile<'_>, public_only: bool) -> Vec<InnerClassDescription> {
    let this_class: &str = &parsed.this_class;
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
    inner_classes
}

/// What the class attributes say about the types around the class.
#[derive(Default)]
struct DeclaredTypes {
    /// `None` when the class has no `Record` attribute.
    record_components: Option<Vec<RecordComponentDescription>>,
    permitted_subclasses: Vec<String>,
    nest_host: Option<String>,
}

fn declared_types(parsed: &ClassFile<'_>) -> DeclaredTypes {
    let mut types = DeclaredTypes::default();
    for attribute in &parsed.attributes {
        match &attribute.data {
            AttributeData::Record(components) => {
                types
                    .record_components
                    .get_or_insert_default()
                    .extend(
                        components
                            .iter()
                            .map(|component| RecordComponentDescription {
                                name: component.name.to_string(),
                                descriptor: component.descriptor.to_string(),
                                generic_signature: generic_signature(&component.attributes),
                                annotations: annotation_names(&component.attributes),
                            }),
                    );
            }
            AttributeData::PermittedSubclasses(classes) => {
                types
                    .permitted_subclasses
                    .extend(classes.iter().map(|class| binary_name(class)));
            }
            AttributeData::NestHost(host) => types.nest_host = Some(binary_name(host)),
            _ => {}
        }
    }
    types.permitted_subclasses.sort();
    types
}

fn class_kind(parsed: &ClassFile<'_>, is_record: bool) -> ClassKind {
    if parsed.access_flags.contains(ClassAccessFlags::ANNOTATION) {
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
    }
}

/// The constructors and the methods, each in result order.
fn executable_members(
    parsed: &ClassFile<'_>,
    public_only: bool,
) -> (Vec<ClassMemberDescription>, Vec<ClassMemberDescription>) {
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
    constructors.sort_by(|left, right| left.descriptor.cmp(&right.descriptor));
    methods.sort_by(|left, right| {
        (&left.name, &left.descriptor).cmp(&(&right.name, &right.descriptor))
    });
    (constructors, methods)
}

/// The fields in result order.
fn field_members(parsed: &ClassFile<'_>, public_only: bool) -> Vec<ClassMemberDescription> {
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
    fields.sort_by(|left, right| {
        (&left.name, &left.descriptor).cmp(&(&right.name, &right.descriptor))
    });
    fields
}

pub(super) fn select_class_entry<'a>(jar: &'a JarRecord, class_name: &str) -> Option<&'a str> {
    let logical = format!("{}.class", class_name.replace('.', "/"));
    jar.class_entries.get(&logical).map(String::as_str)
}

pub(super) fn binary_name(value: &str) -> String {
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

pub(super) fn generic_signature(attributes: &[AttributeInfo<'_>]) -> Option<String> {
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

/// The classfile `SourceFile` attribute when it is a plain `.java` or `.kt` file name;
/// any other value (a path, another language, or an empty name) is ignored.
pub(super) fn source_file_name<'a>(attributes: &'a [AttributeInfo<'a>]) -> Option<&'a str> {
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
