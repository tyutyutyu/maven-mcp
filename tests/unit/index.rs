use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Barrier, Mutex, atomic::AtomicUsize};

use tempfile::TempDir;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::*;

#[path = "index/archive_limits.rs"]
mod archive_limits;
#[path = "index/artifact_content.rs"]
mod artifact_content;
#[path = "index/build_budget.rs"]
mod build_budget;
#[path = "index/class_lookup.rs"]
mod class_lookup;
#[path = "index/corpus.rs"]
mod corpus;
#[path = "index/declaration_docs.rs"]
mod declaration_docs;
#[path = "index/declarations.rs"]
mod declarations;
#[path = "index/jar_shapes.rs"]
mod jar_shapes;
#[path = "index/multi_release.rs"]
mod multi_release;
#[path = "index/reactor.rs"]
mod reactor;
#[path = "index/repository_layout.rs"]
mod repository_layout;
#[path = "index/search_bounds.rs"]
mod search_bounds;
#[path = "index/source_lookup.rs"]
mod source_lookup;
#[path = "index/source_search.rs"]
mod source_search;
#[path = "index/type_hierarchy.rs"]
mod type_hierarchy;

pub(super) const MULTI_RELEASE_MANIFEST: (&str, &[u8]) = (
    "META-INF/MANIFEST.MF",
    b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n\r\n",
);

pub(super) fn write_jar(path: &Path, entries: &[(&str, &[u8])]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut writer = ZipWriter::new(File::create(path).unwrap());
    for (name, content) in entries {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap();
}

fn push_u16(bytes: &mut Vec<u8>, value: u16) {
    bytes.extend_from_slice(&value.to_be_bytes());
}

fn push_u32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend_from_slice(&value.to_be_bytes());
}

fn push_utf8(bytes: &mut Vec<u8>, value: &str) {
    bytes.push(1);
    push_u16(bytes, u16::try_from(value.len()).unwrap());
    bytes.extend_from_slice(value.as_bytes());
}

fn push_class(bytes: &mut Vec<u8>, name_index: u16) {
    bytes.push(7);
    push_u16(bytes, name_index);
}

fn inspection_class(class_name: &str) -> Vec<u8> {
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 20);
    push_utf8(&mut bytes, class_name); // #1
    push_class(&mut bytes, 1); // #2
    push_utf8(&mut bytes, "java/lang/Object"); // #3
    push_class(&mut bytes, 3); // #4
    push_utf8(&mut bytes, "java/io/Serializable"); // #5
    push_class(&mut bytes, 5); // #6
    push_utf8(&mut bytes, "<init>"); // #7
    push_utf8(&mut bytes, "()V"); // #8
    push_utf8(&mut bytes, "greet"); // #9
    push_utf8(&mut bytes, "(Ljava/lang/String;)Ljava/lang/String;"); // #10
    push_utf8(&mut bytes, "value"); // #11
    push_utf8(&mut bytes, "Ljava/lang/String;"); // #12
    push_utf8(&mut bytes, "Signature"); // #13
    push_utf8(&mut bytes, "<T:Ljava/lang/Object;>Ljava/lang/Object;"); // #14
    push_utf8(&mut bytes, "(TT;)TT;"); // #15
    push_utf8(&mut bytes, "RuntimeVisibleAnnotations"); // #16
    push_utf8(&mut bytes, "Ljava/lang/Deprecated;"); // #17
    push_utf8(&mut bytes, "secret"); // #18
    push_utf8(&mut bytes, "(I)Ljava/lang/String;"); // #19

    push_u16(&mut bytes, 0x0421); // public, super, abstract
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 6);

    push_u16(&mut bytes, 2); // fields
    push_u16(&mut bytes, 0x0019); // public static final
    push_u16(&mut bytes, 11);
    push_u16(&mut bytes, 12);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 16);
    push_u32(&mut bytes, 6);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 17);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0x0002); // private
    push_u16(&mut bytes, 18);
    push_u16(&mut bytes, 12);
    push_u16(&mut bytes, 0);

    push_u16(&mut bytes, 4); // methods
    push_u16(&mut bytes, 0x0001); // public constructor
    push_u16(&mut bytes, 7);
    push_u16(&mut bytes, 8);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0x0401); // public abstract
    push_u16(&mut bytes, 9);
    push_u16(&mut bytes, 10);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 13);
    push_u32(&mut bytes, 2);
    push_u16(&mut bytes, 15);
    push_u16(&mut bytes, 16);
    push_u32(&mut bytes, 6);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 17);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0x0401); // overloaded public abstract method
    push_u16(&mut bytes, 9);
    push_u16(&mut bytes, 19);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0x0002); // private method
    push_u16(&mut bytes, 18);
    push_u16(&mut bytes, 8);
    push_u16(&mut bytes, 0);

    push_u16(&mut bytes, 2); // class attributes
    push_u16(&mut bytes, 13);
    push_u32(&mut bytes, 2);
    push_u16(&mut bytes, 14);
    push_u16(&mut bytes, 16);
    push_u32(&mut bytes, 6);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 17);
    push_u16(&mut bytes, 0);
    bytes
}

pub(super) fn hierarchy_class(class_name: &str, super_class: &str, interfaces: &[&str]) -> Vec<u8> {
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, u16::try_from(5 + interfaces.len() * 2).unwrap());
    push_utf8(&mut bytes, class_name);
    push_class(&mut bytes, 1);
    push_utf8(&mut bytes, super_class);
    push_class(&mut bytes, 3);
    for (index, interface) in interfaces.iter().enumerate() {
        push_utf8(&mut bytes, interface);
        push_class(&mut bytes, u16::try_from(5 + index * 2).unwrap());
    }
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, u16::try_from(interfaces.len()).unwrap());
    for index in 0..interfaces.len() {
        push_u16(&mut bytes, u16::try_from(6 + index * 2).unwrap());
    }
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    bytes
}

pub(super) fn referencing_class(class_name: &str, target: &str) -> Vec<u8> {
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 11);
    push_utf8(&mut bytes, class_name); // #1
    push_class(&mut bytes, 1); // #2
    push_utf8(&mut bytes, "java/lang/Object"); // #3
    push_class(&mut bytes, 3); // #4
    push_utf8(&mut bytes, target); // #5
    push_class(&mut bytes, 5); // #6
    push_utf8(&mut bytes, "call"); // #7
    push_utf8(&mut bytes, "()V"); // #8
    bytes.push(12); // #9 NameAndType
    push_u16(&mut bytes, 7);
    push_u16(&mut bytes, 8);
    bytes.push(10); // #10 MethodRef
    push_u16(&mut bytes, 6);
    push_u16(&mut bytes, 9);
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    bytes
}

pub(super) fn module_info_class() -> Vec<u8> {
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 12);
    push_utf8(&mut bytes, "module-info"); // #1
    push_class(&mut bytes, 1); // #2
    push_utf8(&mut bytes, "Module"); // #3
    push_utf8(&mut bytes, "example.module"); // #4
    bytes.push(19); // #5 ModuleInfo
    push_u16(&mut bytes, 4);
    push_utf8(&mut bytes, "example/Service"); // #6
    push_class(&mut bytes, 6); // #7
    push_utf8(&mut bytes, "example/Provider"); // #8
    push_class(&mut bytes, 8); // #9
    push_utf8(&mut bytes, "example/Used"); // #10
    push_class(&mut bytes, 10); // #11
    push_u16(&mut bytes, 0x8000);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 3);
    push_u32(&mut bytes, 24);
    push_u16(&mut bytes, 5);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 11);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 7);
    push_u16(&mut bytes, 1);
    push_u16(&mut bytes, 9);
    bytes
}

fn replace_ascii(bytes: &mut [u8], previous: &[u8], current: &[u8]) {
    assert_eq!(previous.len(), current.len());
    let offset = bytes
        .windows(previous.len())
        .position(|window| window == previous)
        .expect("test classfile should contain replacement text");
    bytes[offset..offset + current.len()].copy_from_slice(current);
}

fn fixture() -> (TempDir, MavenIndex) {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.2.0");
    write_jar(
        &base.join("demo-1.2.0.jar"),
        &[
            ("org/example/Foo.class", b"bytecode"),
            ("config/app.conf", b"x"),
        ],
    );
    write_jar(
        &base.join("demo-1.2.0-sources.jar"),
        &[(
            "org/example/Foo.java",
            b"package org.example; public class Foo {}",
        )],
    );
    let index = MavenIndex::build(root.path(), 50, 1024).unwrap();
    (root, index)
}

/// The entries, name bytes and inflated bytes that the build of `budget` may still charge.
pub(super) fn remaining(budget: &ArchiveBudget) -> (u64, u64, u64) {
    (
        budget.build.entries.load(Ordering::Relaxed),
        budget.build.names.load(Ordering::Relaxed),
        budget.build.inflated.load(Ordering::Relaxed),
    )
}

/// Builds the index of the repository `root` with `workers` index workers.
pub(super) fn build_with_workers(
    root: &Path,
    workers: usize,
    persisted: Option<&dyn PersistedRecords>,
) -> Result<(MavenIndex, RecordReuse)> {
    let jars = collect_repository_jars(root)
        .into_iter()
        .filter_map(|path| repository_identity(root, &path).map(|identity| (path, identity)))
        .collect();
    MavenIndex::build_from_jars(
        root,
        jars,
        100,
        64 * 1024,
        BuildResources {
            persisted,
            workers,
            memory: &UnlimitedMemory,
        },
    )
}

fn build_index(root: &TempDir, max_results: usize, max_source_bytes: usize) -> MavenIndex {
    MavenIndex::build(root.path(), max_results, max_source_bytes).unwrap()
}

/// A public class without members whose only class attribute is `SourceFile`.
pub(super) fn source_file_class(class_name: &str, source_file: &str) -> Vec<u8> {
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 7);
    push_utf8(&mut bytes, class_name); // #1
    push_class(&mut bytes, 1); // #2
    push_utf8(&mut bytes, "java/lang/Object"); // #3
    push_class(&mut bytes, 3); // #4
    push_utf8(&mut bytes, "SourceFile"); // #5
    push_utf8(&mut bytes, source_file); // #6
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, 0); // interfaces
    push_u16(&mut bytes, 0); // fields
    push_u16(&mut bytes, 0); // methods
    push_u16(&mut bytes, 1); // class attributes
    push_u16(&mut bytes, 5);
    push_u32(&mut bytes, 2);
    push_u16(&mut bytes, 6);
    bytes
}

const RESULT_KT: &str =
    "package org.example\n\nsealed class Result\n\nclass Success(val value: Int) : Result()\n";

type JarEntries<'a> = &'a [(&'a str, &'a [u8])];

/// One binary JAR and its sources JAR per artifact.
fn write_source_artifacts(root: &TempDir, artifacts: &[(&str, JarEntries<'_>)]) {
    for (artifact, sources) in artifacts {
        let base = root.path().join(format!("org/example/{artifact}/1.0"));
        write_jar(
            &base.join(format!("{artifact}-1.0.jar")),
            &[("org/example/Demo.class", b"unparseable is still indexed")],
        );
        write_jar(&base.join(format!("{artifact}-1.0-sources.jar")), sources);
    }
}

/// Public class with the given `(name, descriptor)` fields and methods.
fn member_class(class_name: &str, fields: &[(&str, &str)], methods: &[(&str, &str)]) -> Vec<u8> {
    let methods = methods
        .iter()
        .map(|(name, descriptor)| (*name, *descriptor, ACC_PUBLIC))
        .collect::<Vec<_>>();
    member_class_with_access(class_name, fields, &methods)
}

const ACC_PUBLIC: u16 = 0x0001;

/// A classfile whose methods carry the given access flags; fields are public.
fn member_class_with_access(
    class_name: &str,
    fields: &[(&str, &str)],
    methods: &[(&str, &str, u16)],
) -> Vec<u8> {
    let members = fields
        .iter()
        .copied()
        .chain(
            methods
                .iter()
                .map(|(name, descriptor, _)| (*name, *descriptor)),
        )
        .collect::<Vec<_>>();
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, u16::try_from(5 + members.len() * 2).unwrap());
    push_utf8(&mut bytes, class_name); // #1
    push_class(&mut bytes, 1); // #2
    push_utf8(&mut bytes, "java/lang/Object"); // #3
    push_class(&mut bytes, 3); // #4
    for (name, descriptor) in &members {
        push_utf8(&mut bytes, name);
        push_utf8(&mut bytes, descriptor);
    }
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, 0); // interfaces
    let field_flags = vec![ACC_PUBLIC; fields.len()];
    let method_flags = methods.iter().map(|(_, _, flags)| *flags).collect();
    let mut member_index = 0u16;
    for flags in [field_flags, method_flags] {
        push_u16(&mut bytes, u16::try_from(flags.len()).unwrap());
        for access in flags {
            push_u16(&mut bytes, access);
            push_u16(&mut bytes, 5 + member_index * 2);
            push_u16(&mut bytes, 6 + member_index * 2);
            push_u16(&mut bytes, 0);
            member_index += 1;
        }
    }
    push_u16(&mut bytes, 0); // class attributes
    bytes
}

fn shape_variant(super_class: &[u8], member: &[u8]) -> Vec<u8> {
    let mut bytes = inspection_class("org/example/Shape");
    replace_ascii(&mut bytes, b"java/lang/Object", super_class);
    replace_ascii(&mut bytes, b"greet", member);
    bytes
}

pub(super) fn write_module_pom(directory: &Path, artifact_id: &str, version: &str) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::write(
        directory.join("pom.xml"),
        format!(
            "<project><parent><groupId>org.reactor</groupId><artifactId>parent</artifactId><version>{version}</version></parent><artifactId>{artifact_id}</artifactId></project>"
        ),
    )
    .unwrap();
}

pub(super) fn write_class_directory(directory: &Path, entries: &[(&str, &[u8])]) {
    for (name, content) in entries {
        let path = directory.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
}

fn build_reactor_index(
    repository: Option<&Path>,
    root: &Path,
    modules: &[&str],
    classpath: &[PathBuf],
) -> ScopedIndex {
    let root = root.canonicalize().unwrap();
    let modules = modules
        .iter()
        .map(|module| root.join(module).canonicalize().unwrap())
        .collect::<Vec<_>>();
    MavenIndex::build_scoped(
        repository,
        &ReactorLayout {
            root: &root,
            modules: &modules,
        },
        classpath,
        50,
        1024,
    )
    .unwrap()
}

fn unindexed_reasons(scoped: &ScopedIndex) -> Vec<(String, UnindexedReason)> {
    scoped
        .unindexed
        .iter()
        .map(|entry| {
            (
                entry
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                entry.reason,
            )
        })
        .collect()
}

fn borrowed_entries(entries: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
    entries
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect()
}

fn scanned_units() -> usize {
    SCANNED_UNITS.with(std::cell::Cell::get)
}

type HierarchyClass<'a> = (&'a str, &'a str, &'a [&'a str]);

fn write_hierarchy_jar(root: &TempDir, artifact: &str, classes: &[HierarchyClass<'_>]) {
    let entries = classes
        .iter()
        .map(|(name, super_class, interfaces)| {
            (
                format!("{name}.class"),
                hierarchy_class(name, super_class, interfaces),
            )
        })
        .collect::<Vec<_>>();
    let entries = entries
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect::<Vec<_>>();
    write_jar(
        &root
            .path()
            .join(format!("org/example/{artifact}/1.0/{artifact}-1.0.jar")),
        &entries,
    );
}

/// A deflated JAR whose central directory points every name at one local header and its
/// stream, with the CRC and uncompressed size declared as given.
fn write_crafted_jar(path: &Path, names: &[String], stream: &[u8], crc: u32, declared: u32) {
    let compressed = u32::try_from(stream.len()).unwrap();
    // Version needed, flags, method, time, date, CRC and both sizes, shared by both headers.
    let mut common = Vec::new();
    for value in [20, 0, 8, 0, 0x21] {
        common.extend(u16::to_le_bytes(value));
    }
    for value in [crc, compressed, declared] {
        common.extend(u32::to_le_bytes(value));
    }
    let name_length = |name: &str| u16::try_from(name.len()).unwrap();

    let mut jar = Vec::new();
    jar.extend(u32::to_le_bytes(0x0403_4b50));
    jar.extend(&common);
    jar.extend(u16::to_le_bytes(name_length(&names[0])));
    jar.extend(u16::to_le_bytes(0));
    jar.extend(names[0].as_bytes());
    jar.extend(stream);
    let directory_offset = jar.len();
    for name in names {
        jar.extend(u32::to_le_bytes(0x0201_4b50));
        jar.extend(u16::to_le_bytes(20));
        jar.extend(&common);
        jar.extend(u16::to_le_bytes(name_length(name)));
        // Extra, comment, disk, both attributes and the local header offset are zero.
        jar.extend([0; 16]);
        jar.extend(name.as_bytes());
    }
    let directory_size = jar.len() - directory_offset;
    jar.extend(u32::to_le_bytes(0x0605_4b50));
    let count = u16::try_from(names.len()).unwrap();
    for value in [0, 0, count, count] {
        jar.extend(u16::to_le_bytes(value));
    }
    jar.extend(u32::to_le_bytes(u32::try_from(directory_size).unwrap()));
    jar.extend(u32::to_le_bytes(u32::try_from(directory_offset).unwrap()));
    jar.extend(u16::to_le_bytes(0));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, jar).unwrap();
}

/// `count` class entry names that all point at one honestly declared stream of `size` bytes.
fn write_shared_stream_jar(path: &Path, count: usize, size: usize) {
    write_jar(path, &[("x", &vec![0; size])]);
    let mut archive = ZipArchive::new(File::open(path).unwrap()).unwrap();
    let mut entry = archive.by_index_raw(0).unwrap();
    let compressed = entry.compressed_size();
    let mut stream = Vec::new();
    entry
        .by_ref()
        .take(compressed + 1)
        .read_to_end(&mut stream)
        .unwrap();
    assert_eq!(stream.len() as u64, compressed);
    let crc = entry.crc32();
    let names = (0..count)
        .map(|number| format!("org/example/C{number:04}.class"))
        .collect::<Vec<_>>();
    write_crafted_jar(path, &names, &stream, crc, u32::try_from(size).unwrap());
}

fn demo_identity() -> JarIdentity {
    JarIdentity {
        key: parse_exact_coordinate("org.example:demo:1.0").unwrap(),
        classifier: None,
        relative_path: "org/example/demo/1.0/demo-1.0.jar".to_owned(),
    }
}

/// A build budget of `limit` bytes that remembers what is held.
pub(super) struct LimitedMemory {
    limit: u64,
    held: AtomicU64,
}

impl LimitedMemory {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            held: AtomicU64::new(0),
        }
    }

    pub(super) fn held(&self) -> u64 {
        self.held.load(Ordering::Relaxed)
    }
}

impl BuildMemory for LimitedMemory {
    fn grow(&self, bytes: u64) -> Result<(), MemoryBudgetExceeded> {
        let needed = self.held() + bytes;
        if needed > self.limit {
            return Err(MemoryBudgetExceeded {
                needed,
                limit: self.limit,
            });
        }
        self.held.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }

    fn shrink(&self, bytes: u64) {
        self.held.fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// A JAR written record by record with stored entries, for what `ZipWriter` refuses to
/// write: repeated names and names that are not UTF-8.
pub(super) fn raw_jar(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let short = |value: usize| u16::try_from(value).unwrap().to_le_bytes();
    let long = |value: usize| u32::try_from(value).unwrap().to_le_bytes();
    let mut jar = Vec::new();
    let mut directory = Vec::new();
    for (name, content) in entries {
        let mut crc = flate2::Crc::new();
        crc.update(content);
        // Version needed, flags, method, time and date, then CRC, sizes and name length.
        let mut fields = [20u16, 0, 0, 0, 0x21]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        fields.extend(crc.sum().to_le_bytes());
        fields.extend(long(content.len()));
        fields.extend(long(content.len()));
        fields.extend(short(name.len()));
        fields.extend(short(0));

        directory.extend(b"PK\x01\x02");
        directory.extend(short(20));
        directory.extend(&fields);
        // Comment length, disk number and file attributes.
        directory.extend([0; 10]);
        directory.extend(long(jar.len()));
        directory.extend(*name);

        jar.extend(b"PK\x03\x04");
        jar.extend(&fields);
        jar.extend(*name);
        jar.extend(*content);
    }
    let offset = jar.len();
    jar.extend(&directory);
    jar.extend(end_record(entries.len(), directory.len(), offset));
    jar
}

/// An end of central directory record without a comment.
fn end_record(entries: usize, size: usize, offset: usize) -> Vec<u8> {
    let entries = u16::try_from(entries).unwrap().to_le_bytes();
    let mut record = b"PK\x05\x06\0\0\0\0".to_vec();
    record.extend(entries);
    record.extend(entries);
    record.extend(u32::try_from(size).unwrap().to_le_bytes());
    record.extend(u32::try_from(offset).unwrap().to_le_bytes());
    record.extend([0; 2]);
    record
}

pub(super) fn write_raw_jar(path: &Path, entries: &[(&[u8], &[u8])]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, raw_jar(entries)).unwrap();
}
