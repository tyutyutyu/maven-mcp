use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Barrier, Mutex, atomic::AtomicUsize};

use tempfile::TempDir;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::*;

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

#[test]
fn artifact_pom_enforces_xml_byte_and_structure_limits() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("x", b"")]);
    let index = build_index(&root, 10, 1024);
    let pom = jar.with_extension("pom");
    for (xml, limit) in [
        (
            " ".repeat(crate::config::DEFAULT_MAX_XML_BYTES + 1),
            "MAX_XML_BYTES",
        ),
        (
            format!(
                "{}{}",
                "<a>".repeat(crate::config::MAX_XML_DEPTH + 1),
                "</a>".repeat(crate::config::MAX_XML_DEPTH + 1)
            ),
            "MAX_XML_DEPTH",
        ),
    ] {
        std::fs::write(&pom, xml).unwrap();
        assert!(
            index
                .pom_descriptor("org.example:demo:1.0")
                .unwrap_err()
                .to_string()
                .contains(limit)
        );
    }
}

#[test]
fn archive_preflight_enforces_entry_and_name_boundaries_including_directories() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("tiny.jar");
    let mut writer = ZipWriter::new(File::create(&path).unwrap());
    writer
        .add_directory("dir/", SimpleFileOptions::default())
        .unwrap();
    writer
        .start_file("x", SimpleFileOptions::default())
        .unwrap();
    writer.finish().unwrap();
    let limits = || ArchiveLimits {
        entries: 2,
        names: 5,
        jar_entries: 2,
        ..ArchiveLimits::configured()
    };
    let mut exact = limits().budget();
    preflight_archive(&path, &mut exact, &CancellationToken::new()).unwrap();
    let (entries, names, _) = remaining(&exact);
    assert_eq!((entries, names), (0, 0));
    for (limited, expected) in [
        (
            ArchiveLimits {
                jar_entries: 1,
                ..limits()
            },
            "MAX_JAR_ENTRIES",
        ),
        (
            ArchiveLimits {
                entries: 1,
                ..limits()
            },
            "MAX_INDEX_ENTRIES",
        ),
        (
            ArchiveLimits {
                names: 4,
                ..limits()
            },
            "MAX_INDEX_NAME_BYTES",
        ),
    ] {
        assert!(
            preflight_archive(&path, &mut limited.budget(), &CancellationToken::new())
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
    }
    let mut total = ArchiveLimits {
        entries: 4,
        names: 10,
        jar_entries: 2,
        ..ArchiveLimits::configured()
    }
    .budget();
    preflight_archive(&path, &mut total, &CancellationToken::new()).unwrap();
    preflight_archive(&path, &mut total, &CancellationToken::new()).unwrap();
    assert!(
        preflight_archive(&path, &mut total, &CancellationToken::new())
            .unwrap_err()
            .to_string()
            .contains("MAX_INDEX_ENTRIES")
    );
    let mut total_names = ArchiveLimits {
        entries: 10,
        names: 9,
        jar_entries: 2,
        ..ArchiveLimits::configured()
    }
    .budget();
    preflight_archive(&path, &mut total_names, &CancellationToken::new()).unwrap();
    assert!(
        preflight_archive(&path, &mut total_names, &CancellationToken::new())
            .unwrap_err()
            .to_string()
            .contains("MAX_INDEX_NAME_BYTES")
    );
    for length in [
        crate::config::MAX_ENTRY_NAME_BYTES,
        crate::config::MAX_ENTRY_NAME_BYTES + 1,
    ] {
        write_jar(&path, &[(&"a".repeat(length), b"")]);
        let result = preflight_archive(
            &path,
            &mut ArchiveBudget::configured(),
            &CancellationToken::new(),
        );
        assert_eq!(
            result.is_ok(),
            length == crate::config::MAX_ENTRY_NAME_BYTES
        );
    }
}

#[test]
fn an_archive_limit_names_the_archive_file_the_variable_and_the_observed_value() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("a", b""), ("b", b""), ("c", b"")]);
    let classes = root.path().join("classes");
    fs::create_dir(&classes).unwrap();
    fs::write(classes.join("a"), b"").unwrap();
    fs::write(classes.join("b"), b"").unwrap();
    let mut budget = ArchiveLimits {
        jar_entries: 1,
        ..ArchiveLimits::configured()
    }
    .budget();
    let cancel = CancellationToken::new();

    let error = preflight_archive(&jar, &mut budget, &cancel).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(
        error.to_string(),
        "archive `demo-1.0.jar` exceeds `MAX_JAR_ENTRIES` (3 > 1)"
    );
    // A class directory is counted only until it is past the limit.
    assert_eq!(
        preflight_directory(&classes, &mut budget, &cancel)
            .unwrap_err()
            .to_string(),
        "archive `classes` exceeds `MAX_JAR_ENTRIES` (2 > 1)"
    );
}

#[test]
fn archive_preflight_supports_zip64_and_bounds_central_directory_bytes() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("zip64.jar");
    write_jar(&path, &[("a", b""), ("b", b"")]);
    let mut bytes = std::fs::read(&path).unwrap();
    let mut end = bytes.split_off(bytes.len() - 22);
    let size = u32::from_le_bytes(end[12..16].try_into().unwrap()) as u64;
    let offset = u32::from_le_bytes(end[16..20].try_into().unwrap()) as u64;
    let zip64_offset = bytes.len() as u64;
    let mut zip64 = vec![0; 56];
    zip64[..4].copy_from_slice(b"PK\x06\x06");
    zip64[4..12].copy_from_slice(&44u64.to_le_bytes());
    zip64[12..14].copy_from_slice(&45u16.to_le_bytes());
    zip64[14..16].copy_from_slice(&45u16.to_le_bytes());
    zip64[24..32].copy_from_slice(&2u64.to_le_bytes());
    zip64[32..40].copy_from_slice(&2u64.to_le_bytes());
    zip64[40..48].copy_from_slice(&size.to_le_bytes());
    zip64[48..56].copy_from_slice(&offset.to_le_bytes());
    bytes.extend(zip64);
    bytes.extend(b"PK\x06\x07");
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(zip64_offset.to_le_bytes());
    bytes.extend(1u32.to_le_bytes());
    end[8..12].fill(255);
    end[12..20].fill(255);
    bytes.extend(end);
    std::fs::write(&path, &bytes).unwrap();
    preflight_archive(
        &path,
        &mut ArchiveBudget::configured(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut archive = ClassArchive::open(&path).unwrap();
    assert_eq!(
        read_jar_index_from(&mut archive).unwrap().entries,
        ["a", "b"]
    );
    let size_offset = zip64_offset as usize + 40;
    bytes[size_offset..size_offset + 8]
        .copy_from_slice(&(MAX_CENTRAL_DIRECTORY_BYTES + 1).to_le_bytes());
    std::fs::write(&path, bytes).unwrap();
    assert!(
        preflight_archive(
            &path,
            &mut ArchiveBudget::configured(),
            &CancellationToken::new()
        )
        .unwrap_err()
        .to_string()
        .contains("MAX_CENTRAL_DIRECTORY_BYTES")
    );
}

#[test]
fn archive_preflight_rejects_many_tiny_entries_and_forged_counts() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("tiny.jar");
    let mut writer = ZipWriter::new(File::create(&path).unwrap());
    for i in 0..10_000 {
        writer
            .start_file(format!("{i}/"), SimpleFileOptions::default())
            .unwrap();
    }
    writer.finish().unwrap();
    let limits = || ArchiveLimits {
        entries: 10_000,
        names: 100_000,
        jar_entries: 10_000,
        ..ArchiveLimits::configured()
    };
    preflight_archive(&path, &mut limits().budget(), &CancellationToken::new()).unwrap();
    assert!(
        preflight_archive(
            &path,
            &mut ArchiveLimits {
                jar_entries: 9999,
                ..limits()
            }
            .budget(),
            &CancellationToken::new()
        )
        .unwrap_err()
        .is::<ArchiveLimit>()
    );
    let mut bytes = std::fs::read(&path).unwrap();
    let end = bytes.len() - 22;
    bytes[end + 8..end + 12].fill(0);
    std::fs::write(&path, bytes).unwrap();
    assert!(
        preflight_archive(
            &path,
            &mut ArchiveLimits {
                entries: 9999,
                ..limits()
            }
            .budget(),
            &CancellationToken::new()
        )
        .unwrap_err()
        .to_string()
        .contains("MAX_INDEX_ENTRIES")
    );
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

#[test]
fn indexes_classes_and_artifact_versions() {
    let (_root, index) = fixture();
    let matches = index.search_classes("Foo", None);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].jar.coordinate, "org.example:demo:1.2.0");
    assert_eq!(
        index.artifact_versions("demo", Some("org.example"))["org.example:demo"],
        vec!["1.2.0"]
    );
}

#[test]
fn reads_source_and_searches_entries() {
    let (_root, index) = fixture();
    let source = index.class_source("org.example.Foo", None, None).unwrap();
    assert!(source[0].source.contains("class Foo"));
    assert_eq!(index.search_entries("app.conf", None, None).len(), 1);
}

#[test]
fn reads_exact_text_and_binary_entries_without_extracting_them() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(
        &jar,
        &[
            ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"),
            ("META-INF/services/example.Service", b"org.example.Foo\n"),
            ("native/image.bin", &[0, 159, 146, 150]),
        ],
    );
    let index = build_index(&root, 10, 1024);

    let manifest = index
        .jar_entry("org.example:demo:1.0", "META-INF/MANIFEST.MF")
        .unwrap();
    assert_eq!(manifest.len(), 1);
    assert_eq!(manifest[0].content_kind, JarEntryContentKind::Text);
    assert_eq!(manifest[0].text.as_deref(), Some("Manifest-Version: 1.0\n"));
    assert_eq!(manifest[0].bytes, None);
    assert_eq!(manifest[0].original_size, 22);
    assert!(!manifest[0].truncated);

    let binary = index.jar_entry("demo-1.0.jar", "native/image.bin").unwrap();
    assert_eq!(binary[0].content_kind, JarEntryContentKind::Binary);
    assert_eq!(
        binary[0].bytes.as_deref(),
        Some([0, 159, 146, 150].as_slice())
    );
    assert_eq!(binary[0].text, None);
    assert!(
        index
            .jar_entry("demo-1.0.jar", "missing.txt")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn exact_entry_reading_applies_the_byte_limit_and_preserves_utf8() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("utf8.txt", "árvíztűrő".as_bytes())]);
    let index = build_index(&root, 10, 3);

    let result = index.jar_entry("demo-1.0.jar", "utf8.txt").unwrap();
    assert_eq!(result[0].content_kind, JarEntryContentKind::Text);
    assert_eq!(result[0].text.as_deref(), Some("ár"));
    assert_eq!(result[0].original_size, 13);
    assert!(result[0].truncated);
}

#[test]
fn exact_entry_reading_surfaces_changes_that_corrupt_an_indexed_jar() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("config.txt", b"value")]);
    let index = build_index(&root, 10, 1024);
    std::fs::write(&jar, b"not a zip anymore").unwrap();

    let error = index
        .jar_entry("demo-1.0.jar", "config.txt")
        .expect_err("a real ZIP read error must not become an empty result");
    assert!(error.to_string().contains("no longer a valid ZIP"));
}

#[test]
fn parses_structured_pom_metadata_and_sorts_declared_content() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(&base.join("demo-1.0.jar"), &[("Demo.class", b"bytecode")]);
    std::fs::write(
        base.join("demo-1.0.pom"),
        r#"<project>
            <modelVersion>4.0.0</modelVersion>
            <parent>
                <groupId>org.example.parent</groupId>
                <artifactId>parent</artifactId>
                <version>3.0</version>
            </parent>
            <groupId>org.example</groupId>
            <artifactId>demo</artifactId>
            <version>1.0</version>
            <packaging>maven-plugin</packaging>
            <properties>
                <library.version>2.4</library.version>
                <java.version>21</java.version>
            </properties>
            <dependencyManagement><dependencies>
                <dependency>
                    <groupId>org.platform</groupId><artifactId>bom</artifactId>
                    <version>5.0</version><type>pom</type><scope>import</scope>
                </dependency>
                <dependency>
                    <groupId>org.example</groupId><artifactId>managed</artifactId>
                    <version>${library.version}</version>
                </dependency>
            </dependencies></dependencyManagement>
            <dependencies>
                <dependency>
                    <groupId>org.example</groupId><artifactId>runtime</artifactId>
                    <version>${library.version}</version><scope>runtime</scope>
                    <optional>true</optional><classifier>linux</classifier><type>zip</type>
                    <exclusions>
                        <exclusion><groupId>z.group</groupId><artifactId>last</artifactId></exclusion>
                        <exclusion><groupId>a.group</groupId><artifactId>first</artifactId></exclusion>
                    </exclusions>
                </dependency>
            </dependencies>
        </project>"#,
    )
    .unwrap();
    let index = build_index(&root, 10, 1024);

    let result = index.pom_descriptor("org.example:demo:1.0").unwrap();
    assert!(result.found);
    let descriptor = result.descriptor.unwrap();
    assert_eq!(descriptor.packaging, "maven-plugin");
    assert_eq!(descriptor.parent.unwrap().artifact_id, "parent");
    assert_eq!(descriptor.properties["java.version"], "21");
    assert_eq!(
        descriptor.dependencies[0].version.as_deref(),
        Some("${library.version}")
    );
    assert!(descriptor.dependencies[0].optional);
    assert_eq!(
        descriptor.dependencies[0].classifier.as_deref(),
        Some("linux")
    );
    assert_eq!(descriptor.dependencies[0].r#type.as_deref(), Some("zip"));
    assert_eq!(descriptor.dependencies[0].exclusions[0].group_id, "a.group");
    assert_eq!(descriptor.dependency_management.len(), 1);
    assert_eq!(descriptor.bom_imports.len(), 1);
    assert_eq!(descriptor.bom_imports[0].artifact_id, "bom");
}

#[test]
fn pom_lookup_distinguishes_missing_invalid_and_malformed_descriptors() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(&base.join("demo-1.0.jar"), &[("Demo.class", b"bytecode")]);
    let index = build_index(&root, 10, 1024);

    let missing = index.pom_descriptor("org.example:demo:1.0").unwrap();
    assert!(!missing.found);
    assert_eq!(missing.descriptor, None);
    assert!(index.pom_descriptor("../../outside:demo:1.0").is_err());

    std::fs::write(base.join("demo-1.0.pom"), "<project><broken></project>").unwrap();
    let error = index
        .pom_descriptor("org.example:demo:1.0")
        .expect_err("malformed POM XML must remain an error");
    assert!(error.to_string().contains("cannot parse POM"));
}

#[test]
fn describes_classfile_api_without_a_sources_jar() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    let class = inspection_class("org/example/Inspectable");
    write_jar(&jar, &[("org/example/Inspectable.class", &class)]);
    let index = build_index(&root, 10, 64 * 1024);

    let public = index
        .describe_class("org.example.Inspectable", None, None, true)
        .unwrap();
    assert_eq!(public.len(), 1);
    assert_eq!(public[0].class_name, "org.example.Inspectable");
    assert_eq!(public[0].visibility, "public");
    assert_eq!(public[0].super_class.as_deref(), Some("java.lang.Object"));
    assert_eq!(public[0].interfaces, vec!["java.io.Serializable"]);
    assert_eq!(
        public[0].generic_signature.as_deref(),
        Some("<T:Ljava/lang/Object;>Ljava/lang/Object;")
    );
    assert_eq!(public[0].annotations, vec!["java.lang.Deprecated"]);
    assert_eq!(public[0].constructors.len(), 1);
    assert_eq!(public[0].methods.len(), 2);
    let generic_method = public[0]
        .methods
        .iter()
        .find(|method| method.generic_signature.is_some())
        .unwrap();
    assert_eq!(generic_method.name, "greet");
    assert_eq!(
        generic_method.generic_signature.as_deref(),
        Some("(TT;)TT;")
    );
    assert_eq!(public[0].fields.len(), 1);
    assert_eq!(
        public[0].fields[0].annotations,
        vec!["java.lang.Deprecated"]
    );

    let all = index
        .describe_class(
            "org.example.Inspectable",
            Some("demo-1.0.jar"),
            Some("1.0"),
            false,
        )
        .unwrap();
    assert_eq!(all[0].methods.len(), 3);
    assert_eq!(all[0].fields.len(), 2);
    assert!(
        index
            .describe_class("org.example.Missing", None, None, true)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn describes_inner_and_multi_release_classes_once() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    let inner = inspection_class("org/example/Outer$Inner");
    let versioned = inspection_class("org/example/VersionOnly");
    write_jar(
        &jar,
        &[
            MULTI_RELEASE_MANIFEST,
            ("org/example/Outer$Inner.class", &inner),
            (
                "META-INF/versions/17/org/example/VersionOnly.class",
                &versioned,
            ),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);

    let inner_result = index
        .describe_class("org.example.Outer$Inner", None, None, true)
        .unwrap();
    assert_eq!(inner_result[0].class_name, "org.example.Outer$Inner");
    let versioned_result = index
        .describe_class("org.example.VersionOnly", None, None, true)
        .unwrap();
    assert_eq!(versioned_result.len(), 1);
}

#[test]
fn diagnoses_complete_snapshot_and_corrupt_artifact_states_without_paths() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0-SNAPSHOT");
    write_jar(
        &base.join("demo-1.0-SNAPSHOT.jar"),
        &[("Demo.class", b"bytecode")],
    );
    write_jar(
        &base.join("demo-1.0-SNAPSHOT-sources.jar"),
        &[("Demo.java", b"class Demo {}")],
    );
    std::fs::write(base.join("demo-1.0-SNAPSHOT-javadoc.jar"), b"corrupt").unwrap();
    std::fs::write(base.join("demo-1.0-SNAPSHOT.pom"), "<project/>").unwrap();
    std::fs::write(base.join("demo-1.0-SNAPSHOT.jar.sha256"), "checksum").unwrap();
    std::fs::write(base.join("demo-1.0-SNAPSHOT.pom.lastUpdated"), "failure").unwrap();
    std::fs::write(
        base.join("_remote.repositories"),
        "demo-1.0-SNAPSHOT.jar>central=\ndemo-1.0-SNAPSHOT.pom>private-repo=\n",
    )
    .unwrap();
    let index = build_index(&root, 10, 64 * 1024);

    let health = index
        .artifact_health("org.example:demo:1.0-SNAPSHOT")
        .unwrap();
    assert!(health.found);
    assert!(health.snapshot);
    assert_eq!(health.files.len(), 4);
    assert_eq!(health.checksums, vec!["demo-1.0-SNAPSHOT.jar.sha256"]);
    assert_eq!(
        health.last_updated_markers,
        vec!["demo-1.0-SNAPSHOT.pom.lastUpdated"]
    );
    assert_eq!(health.repository_ids, vec!["central", "private-repo"]);
    let corrupt = health
        .files
        .iter()
        .find(|file| file.classifier.as_deref() == Some("javadoc"))
        .unwrap();
    assert_eq!(corrupt.readable, Some(false));
    assert!(
        health
            .files
            .iter()
            .all(|file| !file.file_name.contains('/'))
    );

    let missing = index.artifact_health("org.example:missing:1.0").unwrap();
    assert!(!missing.found);
    assert!(missing.files.is_empty());
}

#[test]
fn searches_class_members_and_annotations_deterministically_with_limits() {
    let root = TempDir::new().unwrap();
    for (artifact, class_name) in [
        ("first", "org/example/First"),
        ("second", "org/example/Second"),
    ] {
        let jar = root
            .path()
            .join("org/example")
            .join(artifact)
            .join("1.0")
            .join(format!("{artifact}-1.0.jar"));
        let class = inspection_class(class_name);
        let entry = format!("{class_name}.class");
        write_jar(&jar, &[(entry.as_str(), &class)]);
    }
    let index = build_index(&root, 10, 64 * 1024);

    let methods = index.search_class_members("GREET", None, None).unwrap();
    assert_eq!(methods.len(), 4);
    assert_eq!(methods[0].kind, ClassMemberMatchKind::Method);
    assert_eq!(methods[0].jar.artifact_id, "first");
    assert_eq!(methods[1].jar.artifact_id, "first");
    assert_eq!(methods[2].jar.artifact_id, "second");
    assert_eq!(methods[3].jar.artifact_id, "second");
    assert_eq!(
        methods
            .iter()
            .map(|method| method.signature.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "(I)Ljava/lang/String;",
            "(Ljava/lang/String;)Ljava/lang/String;"
        ])
    );
    let fields = index
        .search_class_members("value", Some("first-1.0.jar"), None)
        .unwrap();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].kind, ClassMemberMatchKind::Field);
    let annotations = index
        .search_class_members("deprecated", None, Some(2))
        .unwrap();
    assert_eq!(annotations.len(), 2);
    assert!(
        annotations
            .iter()
            .all(|item| item.kind == ClassMemberMatchKind::Annotation)
    );
    assert!(
        index
            .search_class_members("missing", None, None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn searches_members_with_inherited_name_collisions() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/base/1.0/base-1.0.jar");
    let child = root.path().join("org/example/child/1.0/child-1.0.jar");
    let base_class = inspection_class("org/example/Base");
    let mut child_class = inspection_class("org/example/Child");
    replace_ascii(&mut child_class, b"java/lang/Object", b"org/example/Base");
    write_jar(&base, &[("org/example/Base.class", &base_class)]);
    write_jar(&child, &[("org/example/Child.class", &child_class)]);
    let index = build_index(&root, 10, 64 * 1024);

    let child_description = index
        .describe_class("org.example.Child", Some("child-1.0.jar"), None, true)
        .unwrap();
    assert_eq!(
        child_description[0].super_class.as_deref(),
        Some("org.example.Base")
    );

    let matches = index.search_class_members("greet", None, None).unwrap();
    assert_eq!(matches.len(), 4);
    assert_eq!(
        matches
            .iter()
            .filter(|item| item.class_name == "org.example.Base")
            .count(),
        2
    );
    assert_eq!(
        matches
            .iter()
            .filter(|item| item.class_name == "org.example.Child")
            .count(),
        2
    );
}

#[test]
fn compares_added_removed_and_changed_public_api_between_versions() {
    let root = TempDir::new().unwrap();
    let version_one = root.path().join("org/example/demo/1.0");
    let version_two = root.path().join("org/example/demo/2.0");
    let common_v1 = inspection_class("org/example/Common");
    let old_only = inspection_class("org/example/OldOnly");
    write_jar(
        &version_one.join("demo-1.0.jar"),
        &[
            ("org/example/Common.class", &common_v1),
            ("org/example/OldOnly.class", &old_only),
        ],
    );
    let mut common_v2 = inspection_class("org/example/Common");
    replace_ascii(&mut common_v2, b"java/lang/Object", b"java/lang/Number");
    replace_ascii(
        &mut common_v2,
        b"java/io/Serializable",
        b"java/lang/Comparable",
    );
    replace_ascii(&mut common_v2, b"greet", b"other");
    replace_ascii(&mut common_v2, b"value", b"other");
    let new_only = inspection_class("org/example/NewOnly");
    write_jar(
        &version_two.join("demo-2.0.jar"),
        &[
            ("org/example/Common.class", &common_v2),
            ("org/example/NewOnly.class", &new_only),
        ],
    );

    let diff = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "1.0",
        "2.0",
    )
    .unwrap();
    assert_eq!(diff.added_classes, vec!["org.example.NewOnly"]);
    assert_eq!(diff.removed_classes, vec!["org.example.OldOnly"]);
    assert_eq!(diff.changed_classes.len(), 1);
    let changed = &diff.changed_classes[0];
    assert_eq!(changed.class_name, "org.example.Common");
    assert_eq!(
        changed.added_members,
        vec![
            "field:other:Ljava/lang/String;",
            "method:other(I)Ljava/lang/String;",
            "method:other(Ljava/lang/String;)Ljava/lang/String;"
        ]
    );
    assert_eq!(
        changed.removed_members,
        vec![
            "field:value:Ljava/lang/String;",
            "method:greet(I)Ljava/lang/String;",
            "method:greet(Ljava/lang/String;)Ljava/lang/String;"
        ]
    );
    assert_eq!(
        changed.previous_super_class.as_deref(),
        Some("java.lang.Object")
    );
    assert_eq!(
        changed.current_super_class.as_deref(),
        Some("java.lang.Number")
    );
    assert_eq!(changed.added_interfaces, vec!["java.lang.Comparable"]);
    assert_eq!(changed.removed_interfaces, vec!["java.io.Serializable"]);

    let unchanged = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "2.0",
        "2.0",
    )
    .unwrap();
    assert!(unchanged.added_classes.is_empty());
    assert!(unchanged.removed_classes.is_empty());
    assert!(unchanged.changed_classes.is_empty());
    assert!(
        MavenIndex::compare_artifact_api_at(
            root.path(),
            64 * 1024,
            "org.example",
            "demo",
            "1.0",
            "missing"
        )
        .is_err()
    );
}

#[test]
fn compares_exact_versions_without_indexing_other_repository_artifacts() {
    let root = TempDir::new().unwrap();
    let old_only = inspection_class("org/example/OldOnly");
    let new_only = inspection_class("org/example/NewOnly");
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[("org/example/OldOnly.class", &old_only)],
    );
    write_jar(
        &root.path().join("org/example/demo/2.0/demo-2.0.jar"),
        &[("org/example/NewOnly.class", &new_only)],
    );
    let unrelated = inspection_class("org/other/Unrelated");
    write_jar(
        &root.path().join("org/other/lib/9.0/lib-9.0.jar"),
        &[("org/other/Unrelated.class", &unrelated)],
    );
    // Only 1.0 is part of the project search; 2.0 and the unrelated artifact are not.
    let one = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    let identity = repository_identity(root.path(), &one).unwrap();
    let index = MavenIndex::build_from_jars(
        root.path(),
        vec![(one, identity)],
        20,
        64 * 1024,
        BuildResources {
            persisted: None,
            workers: 2,
            memory: &UnlimitedMemory,
        },
    )
    .unwrap()
    .0;
    assert_eq!(index.search_classes("NewOnly", None).len(), 0);

    let diff = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "1.0",
        "2.0",
    )
    .unwrap();
    assert_eq!(diff.added_classes, vec!["org.example.NewOnly"]);
    assert_eq!(diff.removed_classes, vec!["org.example.OldOnly"]);
    assert!(diff.changed_classes.is_empty());

    // The comparison neither extends the existing index nor reads it.
    assert_eq!(index.search_classes("NewOnly", None).len(), 0);
    assert_eq!(index.search_classes("Unrelated", None).len(), 0);
    assert_eq!(index.stats().jar_count, 1);
}

#[test]
fn exact_version_comparison_reports_missing_versions_and_empty_same_version_diffs() {
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Common");
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[("org/example/Common.class", &class)],
    );
    let compare = |previous: &str, current: &str| {
        MavenIndex::compare_artifact_api_at(
            root.path(),
            64 * 1024,
            "org.example",
            "demo",
            previous,
            current,
        )
    };

    let same = compare("1.0", "1.0").unwrap();
    assert!(same.added_classes.is_empty());
    assert!(same.removed_classes.is_empty());
    assert!(same.changed_classes.is_empty());
    for (previous, current, missing) in [("1.0", "2.0", "2.0"), ("2.0", "1.0", "2.0")] {
        let error = compare(previous, current).expect_err("a missing version is an error");
        assert_eq!(
            error.to_string(),
            format!("binary artifact version is not locally available: org.example:demo:{missing}")
        );
    }
    // The same missing version on both sides is still an error, never an empty diff.
    assert!(compare("2.0", "2.0").is_err());
    // A sources-only or classified JAR is not the binary artifact.
    write_jar(
        &root
            .path()
            .join("org/example/demo/3.0/demo-3.0-sources.jar"),
        &[("org/example/Common.java", b"class Common {}")],
    );
    assert!(compare("1.0", "3.0").is_err());
    // A directory in place of the JAR file is not a binary artifact either.
    std::fs::create_dir_all(root.path().join("org/example/demo/4.0/demo-4.0.jar")).unwrap();
    assert!(compare("1.0", "4.0").is_err());
    let error = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "1.0",
        "../2.0",
    )
    .expect_err("a traversal version is invalid");
    assert!(
        error
            .to_string()
            .contains("exact groupId:artifactId:version")
    );
}

#[test]
fn exact_version_comparison_applies_the_class_size_limit() {
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Common");
    for version in ["1.0", "2.0"] {
        write_jar(
            &root
                .path()
                .join(format!("org/example/demo/{version}/demo-{version}.jar")),
            &[("org/example/Common.class", &class)],
        );
    }
    let error =
        MavenIndex::compare_artifact_api_at(root.path(), 3, "org.example", "demo", "1.0", "2.0")
            .expect_err("an oversized class entry must stay an error");
    assert!(error.to_string().contains("MAX_SOURCE_BYTES"), "{error:#}");
}

#[test]
fn exact_version_comparison_rejects_archives_the_budget_preflight_cannot_verify() {
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Common");
    for version in ["1.0", "2.0"] {
        write_jar(
            &root
                .path()
                .join(format!("org/example/demo/{version}/demo-{version}.jar")),
            &[("org/example/Common.class", &class)],
        );
    }
    // The ZIP reader accepts an end record that counts no entry of a non-empty central
    // directory, but the preflight cannot verify the entry budget: the indexer skips the JAR.
    let path = root.path().join("org/example/demo/2.0/demo-2.0.jar");
    let mut bytes = std::fs::read(&path).unwrap();
    let end = bytes.len() - 22;
    bytes[end + 8..end + 12].fill(0);
    std::fs::write(&path, bytes).unwrap();
    assert!(ClassArchive::open(&path).is_ok());

    let error = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "1.0",
        "2.0",
    )
    .expect_err("an archive without a verified budget must stay an error");
    assert_eq!(error.to_string(), "invalid ZIP/JAR");
    assert!(!error.is::<ArchiveLimit>(), "{error:#}");
}

#[test]
fn exact_version_comparison_reads_jars_under_the_shared_archive_budget() {
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Common");
    let path = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&path, &[("org/example/Common.class", &class)]);
    let key = || ArtifactKey {
        group_id: "org.example".to_owned(),
        artifact_id: "demo".to_owned(),
        version: "1.0".to_owned(),
    };
    let budget = |jar_entries| {
        ArchiveLimits {
            entries: 100,
            names: 10_000,
            jar_entries,
            ..ArchiveLimits::configured()
        }
        .budget()
    };

    let api = public_class_api(root.path(), &path, key(), &mut budget(100), 64 * 1024).unwrap();
    assert_eq!(api.keys().collect::<Vec<_>>(), ["org.example.Common"]);
    let error = public_class_api(root.path(), &path, key(), &mut budget(0), 64 * 1024)
        .expect_err("an archive over the entry limit must stay an error");
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
}

#[cfg(unix)]
#[test]
fn exact_version_comparison_does_not_follow_symlinks_outside_the_repository() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let class = inspection_class("org/example/Common");
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[("org/example/Common.class", &class)],
    );
    write_jar(
        &outside.path().join("demo-2.0.jar"),
        &[("org/example/Common.class", &class)],
    );
    // A symlinked JAR file, a symlinked version directory, and a dangling link.
    let linked_file = root.path().join("org/example/demo/2.0");
    std::fs::create_dir_all(&linked_file).unwrap();
    symlink(
        outside.path().join("demo-2.0.jar"),
        linked_file.join("demo-2.0.jar"),
    )
    .unwrap();
    symlink(outside.path(), root.path().join("org/example/demo/3.0")).unwrap();
    let dangling = root.path().join("org/example/demo/4.0");
    std::fs::create_dir_all(&dangling).unwrap();
    symlink(
        outside.path().join("absent.jar"),
        dangling.join("demo-4.0.jar"),
    )
    .unwrap();

    for version in ["2.0", "3.0", "4.0"] {
        let error = MavenIndex::compare_artifact_api_at(
            root.path(),
            64 * 1024,
            "org.example",
            "demo",
            "1.0",
            version,
        )
        .expect_err(version);
        assert!(
            error.is::<ArtifactOutsideRepository>(),
            "{version}: {error:#}"
        );
        assert!(!error.to_string().contains(outside.path().to_str().unwrap()));
    }
}

#[test]
fn searches_supported_text_resources_with_context_and_budgets() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(
        &jar,
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\nDemo-Key: Found\n",
            ),
            ("META-INF/services/example.Service", b"org.example.Foo\n"),
            ("config/application.properties", b"feature.name=Found\n"),
            (
                "config/data.json",
                b"this content is deliberately too large: Found",
            ),
            ("config/binary.properties", &[0xff, 0xfe, 0xfd]),
            ("image.bin", b"Found but unsupported"),
        ],
    );
    let index = build_index(&root, 10, 40);

    let service = index
        .search_jar_content("EXAMPLE.FOO", Some("demo-1.0.jar"), None)
        .unwrap();
    assert_eq!(service.results.len(), 1);
    assert_eq!(
        service.results[0].entry,
        "META-INF/services/example.Service"
    );
    assert_eq!(service.results[0].line, 1);
    assert_eq!(service.results[0].context, "org.example.Foo");
    let found = index.search_jar_content("found", None, None).unwrap();
    assert_eq!(found.results.len(), 2);
    assert!(found.incomplete);
    assert!(found.results.iter().all(|item| item.entry != "image.bin"));
    let limited = index.search_jar_content("found", None, Some(1)).unwrap();
    assert_eq!(limited.results.len(), 1);
    assert!(limited.incomplete);
    assert!(
        index
            .search_jar_content("missing", None, None)
            .unwrap()
            .results
            .is_empty()
    );
}

#[test]
fn searches_spring_auto_configuration_descriptors_as_text_resources() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(
        &jar,
        &[
            (
                "META-INF/spring/org.springframework.boot.autoconfigure.AutoConfiguration.imports",
                b"org.example.AutoConfiguration\n",
            ),
            (
                "META-INF/spring.factories",
                b"org.springframework.boot.autoconfigure.EnableAutoConfiguration=org.example.LegacyFactory\n",
            ),
        ],
    );
    let index = build_index(&root, 10, 4096);

    let imports = index
        .search_jar_content("org.example.AutoConfiguration", None, None)
        .unwrap();
    assert_eq!(imports.results.len(), 1);
    assert!(imports.results[0].entry.ends_with(".imports"));

    let factories = index
        .search_jar_content("org.example.LegacyFactory", None, None)
        .unwrap();
    assert_eq!(factories.results.len(), 1);
    assert_eq!(factories.results[0].entry, "META-INF/spring.factories");
}

#[test]
fn jar_content_search_surfaces_zip_errors_after_indexing() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("config.txt", b"searchable")]);
    let index = build_index(&root, 10, 1024);
    std::fs::write(&jar, b"corrupt after startup").unwrap();

    assert!(index.search_jar_content("searchable", None, None).is_err());
}

#[test]
fn recognizes_effective_class_names() {
    assert_eq!(
        class_name_from_entry("org/example/Foo.class"),
        Some("org.example.Foo".to_owned())
    );
    assert_eq!(class_name_from_entry("module-info.class"), None);
    assert_eq!(
        class_name_from_entry("org/example/package-info.class"),
        None
    );
}

#[test]
fn class_search_is_case_insensitive_and_respects_result_limit() {
    let root = TempDir::new().unwrap();
    let first = root.path().join("org/example/first/1.0/first-1.0.jar");
    let second = root.path().join("org/example/second/1.0/second-1.0.jar");
    write_jar(&first, &[("org/example/Foo.class", b"one")]);
    write_jar(&second, &[("org/example/Foo.class", b"two")]);
    let index = build_index(&root, 1, 1024);

    let matches = index.search_classes("fOo", Some(20));
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].class_name, "org.example.Foo");
    assert!(index.search_classes("   ", None).is_empty());
}

/// One JAR with `a/B` and `a/b`, and with `a/Ab` and `a/aB`, whose lower-cased name `a.ab`
/// spells neither of them, plus the sources of all four.
fn case_colliding_fixture(max_results: usize) -> (TempDir, MavenIndex) {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let names = ["a/Ab", "a/B", "a/aB", "a/b"];
    let classes = names.map(|name| {
        (
            format!("{name}.class"),
            member_class(name, &[], &[("run", "()V")]),
        )
    });
    let sources = names.map(|name| {
        let simple = name.trim_start_matches("a/");
        (
            format!("{name}.java"),
            format!("package a;\npublic class {simple} {{ public void run() {{}} }}\n")
                .into_bytes(),
        )
    });
    write_jar(&base.join("demo-1.0.jar"), &borrowed_entries(&classes));
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &borrowed_entries(&sources),
    );
    let index = build_index(&root, max_results, 64 * 1024);
    (root, index)
}

fn found_class_names(index: &MavenIndex, query: &str) -> Vec<String> {
    index
        .search_classes(query, None)
        .into_iter()
        .map(|found| found.class_name)
        .collect()
}

#[test]
fn classes_that_differ_only_in_case_are_listed_and_counted_once_each() {
    let (_root, index) = case_colliding_fixture(10);

    assert_eq!(found_class_names(&index, "a.b"), ["a.b", "a.B"]);
    assert_eq!(found_class_names(&index, "a.B"), ["a.B", "a.b"]);
    assert_eq!(found_class_names(&index, "A.B"), ["a.B", "a.b"]);
    assert_eq!(index.search_classes("a.B", Some(1))[0].class_name, "a.B");
    assert_eq!(index.stats().class_count, 4);
    assert_eq!(index.stats().unique_class_count, 4);
}

#[test]
fn single_class_tools_address_each_case_colliding_class_by_its_exact_name() {
    let (_root, index) = case_colliding_fixture(10);

    for name in ["a.B", "a.b", "a.Ab", "a.aB"] {
        let described = index.describe_class(name, None, None, true).unwrap();
        assert_eq!(described.len(), 1, "{name}");
        assert_eq!(described[0].class_name, name);

        let sources = index.class_source(name, None, None).unwrap();
        assert_eq!(sources.len(), 1, "{name}");
        assert_eq!(sources[0].class_name, name);
        assert_eq!(sources[0].entry, format!("{}.java", name.replace('.', "/")));

        let declarations = index
            .get_declaration_source(name, Some("run"), None, None, None)
            .unwrap();
        assert_eq!(declarations.results.len(), 1, "{name}");
        assert_eq!(declarations.results[0].class_name, name);
    }
}

#[test]
fn single_class_tools_reject_a_name_that_matches_several_spellings() {
    let (_root, index) = case_colliding_fixture(10);

    for (query, candidates) in [("a.ab", "a.Ab, a.aB"), ("A.b", "a.B, a.b")] {
        let errors = [
            index.describe_class(query, None, None, true).unwrap_err(),
            index.class_source(query, None, None).unwrap_err(),
            index
                .get_declaration_source(query, None, None, None, None)
                .unwrap_err(),
        ];
        for error in errors {
            assert!(error.is::<AmbiguousClassName>(), "{error:#}");
            assert!(
                error
                    .to_string()
                    .ends_with(&format!("exact names: {candidates}")),
                "{error}"
            );
        }
    }

    let (_root, bounded) = case_colliding_fixture(1);
    let error = bounded
        .describe_class("a.ab", None, None, true)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .ends_with("exact names: a.Ab (and 1 more)"),
        "{error}"
    );
}

#[test]
fn a_selector_resolves_spellings_that_differ_between_artifacts() {
    let root = TempDir::new().unwrap();
    for (artifact, version, name) in [("first", "1.0", "a/Foo"), ("second", "2.0", "a/FOO")] {
        let class = member_class(name, &[], &[]);
        write_jar(
            &root.path().join(format!(
                "org/example/{artifact}/{version}/{artifact}-{version}.jar"
            )),
            &[(&format!("{name}.class"), &class)],
        );
    }
    let index = build_index(&root, 10, 64 * 1024);
    let described = |name: &str, jar: Option<&str>, version: Option<&str>| {
        index.describe_class(name, jar, version, true).map(|found| {
            found
                .into_iter()
                .map(|found| found.class_name)
                .collect::<Vec<_>>()
        })
    };

    assert_eq!(index.stats().unique_class_count, 2);
    assert_eq!(described("a.FOO", None, None).unwrap(), ["a.FOO"]);
    assert!(described("a.foo", None, None).is_err());
    assert_eq!(
        described("a.foo", Some("org.example:first:1.0"), None).unwrap(),
        ["a.Foo"]
    );
    assert_eq!(described("a.foo", None, Some("2.0")).unwrap(), ["a.FOO"]);
}

#[test]
fn jar_selection_supports_coordinate_filename_and_relative_path() {
    let (_root, index) = fixture();
    let coordinate = index.list_classes("org.example:demo:1.2.0", 0, None);
    let filename = index.list_classes("demo-1.2.0.jar", 0, None);
    let path = index.list_classes("org/example/demo/1.2.0/demo-1.2.0.jar", 0, None);

    assert_eq!(coordinate, filename);
    assert_eq!(filename, path);
    assert!(index.list_classes("missing.jar", 0, None).is_empty());
}

#[test]
fn class_listing_paginates_and_entry_search_can_target_one_jar() {
    let root = TempDir::new().unwrap();
    let first = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    let second = root.path().join("org/example/other/1.0/other-1.0.jar");
    write_jar(
        &first,
        &[
            ("org/example/Alpha.class", b"a"),
            ("org/example/Beta.class", b"b"),
            ("config/shared.conf", b"first"),
        ],
    );
    write_jar(&second, &[("other/shared.conf", b"second")]);
    let index = build_index(&root, 10, 1024);

    let page = index.list_classes("demo-1.0.jar", 1, Some(1));
    assert_eq!(page[0].total, 2);
    assert_eq!(page[0].classes, vec!["org.example.Beta"]);
    let entries = index.search_entries("shared.conf", Some("demo-1.0.jar"), None);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].jar.artifact_id, "demo");
}

#[test]
fn source_lookup_supports_inner_classes_filters_and_truncation() {
    let root = TempDir::new().unwrap();
    let version_one = root.path().join("org/example/demo/1.0");
    let version_two = root.path().join("org/example/demo/2.0");
    for base in [&version_one, &version_two] {
        let version = base.file_name().unwrap().to_str().unwrap();
        write_jar(
            &base.join(format!("demo-{version}.jar")),
            &[("org/example/Outer$Inner.class", b"bytecode")],
        );
        write_jar(
            &base.join(format!("demo-{version}-sources.jar")),
            &[(
                "org/example/Outer.java",
                b"public class Outer { class Inner {} }",
            )],
        );
    }
    let index = build_index(&root, 10, 12);

    let sources = index
        .class_source("org.example.Outer$Inner", None, Some("2.0"))
        .unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_jar.version, "2.0");
    assert!(sources[0].truncated);
    assert_eq!(sources[0].source.len(), 12);
    assert!(
        index
            .class_source("org.example.Outer$Inner", Some("demo-1.0.jar"), Some("2.0"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn jar_names_and_source_lookup_support_unicode_java_and_kotlin() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[
            ("org/example/Árvíz.class", b"java bytecode"),
            ("org/example/Tükör.class", b"kotlin bytecode"),
        ],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Árvíz.java", b"// Java source"),
            ("org/example/Tükör.kt", b"// Kotlin source"),
        ],
    );
    let index = build_index(&root, 10, 1024);

    assert_eq!(index.search_classes("Árvíz", None).len(), 1);
    assert_eq!(index.search_classes("Tükör", None).len(), 1);
    for (class_name, entry_path, source) in [
        (
            "org.example.Árvíz",
            "org/example/Árvíz.java",
            "// Java source",
        ),
        (
            "org.example.Tükör",
            "org/example/Tükör.kt",
            "// Kotlin source",
        ),
    ] {
        let sources = index.class_source(class_name, None, None).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].entry, entry_path);
        assert_eq!(sources[0].source, source);
        assert!(!sources[0].truncated);
    }
    assert!(
        index
            .class_source("org.example.Missing", None, None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn source_lookup_surfaces_corrupt_local_entry_headers_after_indexing() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let source_jar = base.join("demo-1.0-sources.jar");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Foo.class", b"bytecode")],
    );
    write_jar(&source_jar, &[("org/example/Foo.java", b"// source")]);
    let index = build_index(&root, 10, 1024);

    // Keep the central directory readable, but break the local entry header.
    let mut bytes = std::fs::read(&source_jar).unwrap();
    assert_eq!(&bytes[..4], b"PK\x03\x04");
    bytes[..4].fill(0);
    std::fs::write(&source_jar, bytes).unwrap();
    assert!(ZipArchive::new(File::open(&source_jar).unwrap()).is_ok());

    let error = index
        .class_source("org.example.Foo", None, None)
        .expect_err("an unreadable source entry must not become a missing result");
    assert!(error.to_string().contains("cannot read source JAR entry"));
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
const UTILS_KT: &str =
    "@file:JvmName(\"UtilsKt\")\npackage org.example\n\nfun greet(): String = \"hi\"\n";
const PRIMARY_JAVA: &str =
    "package org.example;\n\npublic class Primary {}\n\nclass Secondary {}\n";

/// A demo artifact whose classes are declared in differently named source files.
fn source_file_fixture() -> (TempDir, MavenIndex) {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[
            (
                "org/example/Success.class",
                &source_file_class("org/example/Success", "Result.kt"),
            ),
            (
                "org/example/UtilsKt.class",
                &source_file_class("org/example/UtilsKt", "Utils.kt"),
            ),
            (
                "org/example/Secondary.class",
                &source_file_class("org/example/Secondary", "Primary.java"),
            ),
            (
                "org/example/Orphan.class",
                &source_file_class("org/example/Orphan", "Gone.kt"),
            ),
            (
                "org/example/Bare.class",
                &member_class("org/example/Bare", &[], &[("run", "()V")]),
            ),
        ],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Result.kt", RESULT_KT.as_bytes()),
            ("org/example/Utils.kt", UTILS_KT.as_bytes()),
            ("org/example/Primary.java", PRIMARY_JAVA.as_bytes()),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);
    (root, index)
}

#[test]
fn class_source_follows_the_classfile_source_file_attribute() {
    let (_root, index) = source_file_fixture();

    for (class_name, entry, source) in [
        ("org.example.Success", "org/example/Result.kt", RESULT_KT),
        ("org.example.UtilsKt", "org/example/Utils.kt", UTILS_KT),
        (
            "org.example.Secondary",
            "org/example/Primary.java",
            PRIMARY_JAVA,
        ),
    ] {
        let sources = index.class_source(class_name, None, None).unwrap();
        assert_eq!(sources.len(), 1, "{class_name}");
        assert_eq!(sources[0].class_name, class_name);
        assert_eq!(sources[0].entry, entry);
        assert_eq!(sources[0].source, source);
        assert_eq!(
            sources[0].source_jar.coordinate,
            "org.example:demo:1.0:sources"
        );
    }
    assert!(
        index
            .class_source("org.example.Orphan", None, None)
            .unwrap()
            .is_empty(),
        "a class whose source entry is absent has no source result"
    );
}

#[test]
fn declaration_source_slices_classes_from_their_source_file_attribute() {
    let (_root, index) = source_file_fixture();

    let success = index
        .get_declaration_source("org.example.Success", None, None, None, None)
        .unwrap();
    assert_eq!(success.results.len(), 1);
    assert_eq!(success.results[0].entry, "org/example/Result.kt");
    assert_eq!(
        success.results[0].source.trim(),
        "class Success(val value: Int) : Result()"
    );
    let secondary = index
        .get_declaration_source("org.example.Secondary", None, None, None, None)
        .unwrap();
    assert_eq!(secondary.results.len(), 1);
    assert_eq!(secondary.results[0].entry, "org/example/Primary.java");
    assert_eq!(secondary.results[0].start_line, 5);
}

#[test]
fn source_lookup_is_case_insensitive_and_reports_the_binary_name() {
    let (_root, index) = source_file_fixture();

    let exact = index
        .class_source("org.example.Success", None, None)
        .unwrap();
    let lower = index
        .class_source("org.example.success", None, None)
        .unwrap();
    assert_eq!(lower, exact);
    assert_eq!(lower[0].class_name, "org.example.Success");

    let exact = index
        .get_declaration_source("org/example/Bare", Some("run"), None, None, None)
        .unwrap();
    let upper = index
        .get_declaration_source("ORG.EXAMPLE.BARE", Some("run"), None, None, None)
        .unwrap();
    assert_eq!(upper, exact);
    assert_eq!(upper.unresolved[0].class_name, "org.example.Bare");
}

#[test]
fn declaration_lookup_reports_a_missing_source_entry_as_unresolved() {
    let (_root, index) = source_file_fixture();

    let orphan = index
        .get_declaration_source("org.example.Orphan", None, None, None, None)
        .unwrap();
    assert!(orphan.results.is_empty());
    assert_eq!(
        orphan.unresolved,
        vec![UnresolvedDeclaration {
            class_name: "org.example.Orphan".to_owned(),
            kind: DeclarationKind::Class,
            name: "org.example.Orphan".to_owned(),
            descriptor: None,
            source_jar: orphan.unresolved[0].source_jar.clone(),
            entry: "org/example/Gone.kt".to_owned(),
            reason: UnresolvedDeclarationReason::SourceEntryMissing,
            candidate_lines: Vec::new(),
            truncated: false,
        }]
    );
    assert_eq!(
        orphan.unresolved[0].source_jar.coordinate,
        "org.example:demo:1.0:sources"
    );

    let member = index
        .get_declaration_source("org.example.Bare", Some("run"), None, None, None)
        .unwrap();
    assert!(member.results.is_empty());
    assert_eq!(member.unresolved.len(), 1);
    let unresolved = &member.unresolved[0];
    assert_eq!(
        (
            unresolved.kind,
            unresolved.name.as_str(),
            unresolved.descriptor.as_deref()
        ),
        (DeclarationKind::Method, "run", Some("()V"))
    );
    assert_eq!(
        (unresolved.entry.as_str(), unresolved.reason),
        (
            "org/example/Bare.java",
            UnresolvedDeclarationReason::SourceEntryMissing
        ),
        "without a SourceFile attribute the class-name convention is expected"
    );
}

#[test]
fn source_lookup_finds_entries_below_a_source_set_directory() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/x/kmp/1.0");
    write_jar(
        &base.join("kmp-1.0.jar"),
        &[
            ("org/x/Foo.class", &source_file_class("org/x/Foo", "Foo.kt")),
            ("org/x/Bar.class", b"bytecode without a SourceFile"),
            (
                "org/x/Exact.class",
                &source_file_class("org/x/Exact", "Exact.kt"),
            ),
            (
                "org/x/Both.class",
                &source_file_class("org/x/Both", "Both.kt"),
            ),
            ("Top.class", &source_file_class("Top", "Top.kt")),
            (
                "org/x/Deep.class",
                &source_file_class("org/x/Deep", "Deep.kt"),
            ),
        ],
    );
    write_jar(
        &base.join("kmp-1.0-sources.jar"),
        &[
            ("commonMain/org/x/Foo.kt", b"// common Foo"),
            ("jvmMain/org/x/Bar.kt", b"// jvm Bar"),
            ("commonMain/org/x/Exact.kt", b"// prefixed Exact"),
            ("org/x/Exact.kt", b"// exact Exact"),
            ("jvmMain/org/x/Both.kt", b"// jvm Both"),
            ("commonMain/org/x/Both.kt", b"// common Both"),
            ("commonMain/Top.kt", b"// default package"),
            (
                "commonMain/kotlin/org/x/Deep.kt",
                b"// two directories deep",
            ),
        ],
    );
    let index = build_index(&root, 10, 1024);
    let entry = |class_name: &str| {
        index
            .class_source(class_name, None, None)
            .unwrap()
            .into_iter()
            .map(|source| (source.entry, source.source))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        entry("org.x.Foo"),
        vec![(
            "commonMain/org/x/Foo.kt".to_owned(),
            "// common Foo".to_owned()
        )]
    );
    assert_eq!(
        entry("org.x.Bar"),
        vec![("jvmMain/org/x/Bar.kt".to_owned(), "// jvm Bar".to_owned())],
        "the class-name fallback also accepts a source-set directory"
    );
    assert_eq!(
        entry("org.x.Exact"),
        vec![("org/x/Exact.kt".to_owned(), "// exact Exact".to_owned())],
        "an unprefixed entry wins over a prefixed one"
    );
    assert_eq!(
        entry("org.x.Both"),
        vec![(
            "commonMain/org/x/Both.kt".to_owned(),
            "// common Both".to_owned()
        )],
        "equally ranked entries resolve to the smallest name"
    );
    assert!(
        entry("Top").is_empty(),
        "default-package classes match exactly"
    );
    assert_eq!(
        entry("org.x.Deep"),
        vec![(
            "commonMain/kotlin/org/x/Deep.kt".to_owned(),
            "// two directories deep".to_owned()
        )],
        "the prefix may span several directories"
    );
}

#[test]
fn source_entry_names_rank_the_source_file_before_the_class_name_convention() {
    let names = SourceEntryNames::new("org.x.Success$Inner", Some("Result.kt"));
    assert_eq!(names.primary(), "org/x/Result.kt");
    assert_eq!(names.rank("org/x/Result.kt"), Some(0));
    assert_eq!(names.rank("commonMain/org/x/Result.kt"), Some(1));
    assert_eq!(names.rank("commonMain/kotlin/org/x/Result.kt"), Some(1));
    assert_eq!(names.rank("commonMain/kotlin/xorg/x/Result.kt"), None);
    assert_eq!(names.rank("org/x/Success.java"), Some(2));
    assert_eq!(names.rank("jvmMain/org/x/Success.kt"), Some(5));
    assert_eq!(names.rank("/org/x/Result.kt"), None);
    assert_eq!(names.rank("org/x/Inner.kt"), None);

    let conventional = SourceEntryNames::new("org.x.Foo", Some("Foo.java"));
    assert_eq!(conventional.names, ["org/x/Foo.java", "org/x/Foo.kt"]);
    let default_package = SourceEntryNames::new("Top", None);
    assert_eq!(default_package.primary(), "Top.java");
    assert_eq!(default_package.rank("main/Top.java"), None);
}

#[test]
fn only_plain_java_and_kotlin_source_file_names_are_recorded() {
    let recorded = |source_file: &str| {
        let bytes = source_file_class("org/x/Foo", source_file);
        let parsed = cafebabe::parse_class(&bytes).unwrap();
        source_file_name(&parsed.attributes).map(str::to_owned)
    };
    assert_eq!(recorded("Foo.kt").as_deref(), Some("Foo.kt"));
    assert_eq!(recorded("Bar.java").as_deref(), Some("Bar.java"));
    for ignored in ["../Foo.kt", "dir\\Foo.java", ".kt", "Foo.scala", ""] {
        assert_eq!(recorded(ignored), None, "{ignored:?}");
    }
}

#[test]
fn artifact_versions_are_group_scoped_and_sorted() {
    let root = TempDir::new().unwrap();
    for (group, version) in [
        ("com/acme", "2.0"),
        ("com/acme", "1.0"),
        ("org/demo", "9.0"),
    ] {
        write_jar(
            &root
                .path()
                .join(group)
                .join("shared")
                .join(version)
                .join(format!("shared-{version}.jar")),
            &[("Shared.class", b"x")],
        );
    }
    let index = build_index(&root, 10, 1024);

    assert_eq!(index.artifact_versions("shared", None).len(), 2);
    assert_eq!(
        index.artifact_versions("shared", Some("com.acme"))["com.acme:shared"],
        vec!["1.0", "2.0"]
    );
    assert!(index.artifact_versions("missing", None).is_empty());
}

#[test]
fn classifiers_are_addressable_and_multi_release_classes_are_deduplicated() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("org/example/demo/1.0/demo-1.0-tests.jar");
    write_jar(
        &path,
        &[
            MULTI_RELEASE_MANIFEST,
            ("org/example/Foo.class", b"base"),
            ("META-INF/versions/17/org/example/Foo.class", b"java17"),
            ("module-info.class", b"module"),
        ],
    );
    let index = build_index(&root, 10, 1024);

    let jars = index.search_jars("org.example:demo:1.0:tests", None);
    assert_eq!(jars.len(), 1);
    assert_eq!(jars[0].classifier.as_deref(), Some("tests"));
    assert_eq!(jars[0].class_count, 1);
}

#[test]
fn searches_direct_and_transitive_type_hierarchy_deterministically() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    let implementation = hierarchy_class(
        "org/example/Implementation",
        "java/lang/Object",
        &["org/example/Service"],
    );
    let child = hierarchy_class("org/example/Child", "org/example/Implementation", &[]);
    write_jar(
        &jar,
        &[
            ("org/example/Implementation.class", &implementation),
            ("org/example/Child.class", &child),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);

    let direct = index
        .search_type_hierarchy("org.example.Service", false, None, None)
        .unwrap();
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].relation, TypeRelation::Implements);
    assert_eq!(
        direct[0].path,
        vec!["org.example.Service", "org.example.Implementation"]
    );
    let transitive = index
        .search_type_hierarchy("org.example.Service", true, None, None)
        .unwrap();
    assert_eq!(transitive.len(), 2);
    assert_eq!(transitive[1].type_name, "org.example.Child");
    assert_eq!(transitive[1].depth, 2);
    assert!(
        index
            .search_type_hierarchy("org.example.Missing", true, None, None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn searches_java_and_kotlin_sources_with_regex_context_and_limits() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Demo.class", b"unparseable is still indexed")],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            (
                "org/example/Demo.java",
                b"package org.example;\nclass Demo {\n  String needle = \"java\";\n}\n",
            ),
            (
                "org/example/Other.kt",
                b"package org.example\nclass Other { val needle = \"kotlin\" }\n",
            ),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);

    let found = index
        .search_source("needle\\s*=", true, false, Some("demo-1.0.jar"), 1, None)
        .unwrap();
    assert_eq!(found.results.len(), 2);
    assert_eq!(found.results[0].line, 3);
    assert!(found.results[0].context.contains("class Demo"));
    assert!(
        index
            .search_source("[", true, false, None, 0, None)
            .is_err()
    );
    assert!(
        index
            .search_source(" ", false, false, None, 0, None)
            .is_err()
    );
}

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

fn source_states(found: &SourceSearch) -> Vec<(&str, &str, bool)> {
    found
        .results
        .iter()
        .map(|found| {
            (
                found.source_jar.artifact_id.as_str(),
                found.entry.as_str(),
                found.incomplete,
            )
        })
        .collect()
}

/// A source of exactly 40 bytes that holds `word`.
fn forty_bytes(word: &str) -> Vec<u8> {
    format!("{:<40}", format!("// {word}")).into_bytes()
}

#[test]
fn source_search_gives_every_sources_jar_a_share_of_the_budget() {
    let root = TempDir::new().unwrap();
    let hit = forty_bytes("needle");
    let miss = forty_bytes("hay");
    // The first JAR alone holds 800 bytes, more than the aggregate budget of 400.
    let names = (0..20)
        .map(|index| format!("org/example/F{index:02}.java"))
        .collect::<Vec<_>>();
    let large = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let source = if index == 0 || index == 19 {
                &hit
            } else {
                &miss
            };
            (name.as_str(), source.as_slice())
        })
        .collect::<Vec<_>>();
    write_source_artifacts(
        &root,
        &[
            ("first", &large),
            ("second", &[("org/example/Second.java", &hit)]),
            ("third", &[("org/example/Third.kt", &hit)]),
        ],
    );
    let index = build_index(&root, 10, 40);

    let found = index
        .search_source("needle", false, false, None, 0, None)
        .unwrap();

    assert_eq!(
        source_states(&found),
        [
            ("first", "org/example/F00.java", true),
            ("second", "org/example/Second.java", false),
            ("third", "org/example/Third.kt", false),
        ]
    );
    assert!(found.incomplete);
    // What the small JARs leave of their shares goes back to the large one.
    assert_eq!(found.scanned_bytes, 400);
}

#[test]
fn source_search_reads_a_jar_above_its_share_when_the_others_leave_budget() {
    let root = TempDir::new().unwrap();
    let hit = forty_bytes("needle");
    let miss = forty_bytes("hay");
    write_source_artifacts(
        &root,
        &[
            (
                "first",
                &[
                    ("org/example/A.java", &hit),
                    ("org/example/B.java", &miss),
                    ("org/example/C.java", &miss),
                    ("org/example/D.java", &hit),
                ],
            ),
            ("second", &[("org/example/E.java", &hit)]),
        ],
    );
    // All 200 bytes fit into the budget of 200, but the first JAR exceeds half of it.
    let index = build_index(&root, 5, 40);

    let found = index
        .search_source("needle", false, false, None, 0, None)
        .unwrap();

    assert_eq!(
        source_states(&found),
        [
            ("first", "org/example/A.java", false),
            ("first", "org/example/D.java", false),
            ("second", "org/example/E.java", false),
        ]
    );
    assert!(!found.incomplete);
    assert_eq!(found.scanned_bytes, 200);
}

#[test]
fn source_search_marks_the_jar_at_which_the_result_limit_stops() {
    let root = TempDir::new().unwrap();
    let hit = forty_bytes("needle");
    write_source_artifacts(
        &root,
        &[
            ("first", &[("org/example/A.java", &hit)]),
            ("second", &[("org/example/B.java", &hit)]),
            ("third", &[("org/example/C.java", &hit)]),
        ],
    );
    let index = build_index(&root, 10, 1024);

    let found = index
        .search_source("needle", false, false, None, 0, Some(2))
        .unwrap();

    assert_eq!(
        source_states(&found),
        [
            ("first", "org/example/A.java", false),
            ("second", "org/example/B.java", true),
        ]
    );
    assert!(found.incomplete);
}

#[test]
fn source_search_ignores_letter_case_unless_asked_to_match_it() {
    let root = TempDir::new().unwrap();
    write_source_artifacts(
        &root,
        &[(
            "demo",
            &[(
                "org/example/Demo.java",
                b"Logger upper;\nlogger lower;\nLOGGER constant;\n",
            )],
        )],
    );
    let index = build_index(&root, 10, 1024);
    let lines = |query: &str, regex, case_sensitive| {
        index
            .search_source(query, regex, case_sensitive, None, 0, None)
            .unwrap()
            .results
            .iter()
            .map(|found| found.line)
            .collect::<Vec<_>>()
    };

    for regex in [false, true] {
        assert_eq!(lines("logger", regex, false), [1, 2, 3]);
        assert_eq!(lines("LoGGeR", regex, false), [1, 2, 3]);
        assert_eq!(lines("logger", regex, true), [2]);
        assert_eq!(lines("Logger", regex, true), [1]);
    }
    // An inline flag of the expression still applies.
    assert_eq!(lines("(?-i)Logger", true, false), [1]);
}

#[test]
fn source_search_reports_truncated_sources_regardless_of_matches() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Demo.class", b"unparseable is still indexed")],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Short.java", b"class Short { int needle; }"),
            (
                "org/example/Long.java",
                "// padding é\nclass Long { int tail; }".as_bytes(),
            ),
        ],
    );
    // Short.java is 27 bytes and fits; Long.java is cut inside the word "tail".
    let index = build_index(&root, 10, 32);

    let after_limit = index
        .search_source("tail", false, false, None, 0, None)
        .unwrap();
    assert!(after_limit.results.is_empty());
    assert!(after_limit.incomplete);
    assert_eq!(after_limit.scanned_bytes, 27 + 32);

    let mixed = index
        .search_source("needle", false, false, None, 0, None)
        .unwrap();
    assert_eq!(mixed.results.len(), 1);
    assert!(!mixed.results[0].truncated);
    assert!(mixed.incomplete);

    let complete_root = TempDir::new().unwrap();
    write_jar(
        &complete_root
            .path()
            .join("org/example/demo/1.0/demo-1.0.jar"),
        &[("org/example/Demo.class", b"unparseable is still indexed")],
    );
    write_jar(
        &complete_root
            .path()
            .join("org/example/demo/1.0/demo-1.0-sources.jar"),
        &[("org/example/Short.java", b"class Short {}")],
    );
    let complete = build_index(&complete_root, 10, 32)
        .search_source("missing", false, false, None, 0, None)
        .unwrap();
    assert!(complete.results.is_empty());
    assert!(!complete.incomplete);
    assert_eq!(complete.scanned_bytes, 14);
}

#[test]
fn source_search_trims_a_utf8_sequence_cut_by_truncation() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Demo.class", b"unparseable is still indexed")],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[("org/example/Demo.java", "abcd\u{e9}\u{e9}".as_bytes())],
    );
    let index = build_index(&root, 10, 5);

    let found = index
        .search_source("abcd", false, false, None, 0, None)
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.results[0].truncated);
    assert_eq!(found.results[0].context, "abcd");
    assert_eq!(found.scanned_bytes, 4);
    assert!(found.incomplete);
}

#[test]
fn source_search_trims_a_cut_utf8_sequence_after_an_invalid_interior_byte() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Demo.class", b"unparseable is still indexed")],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[("org/example/Demo.java", b"\xffabcd\xc3\xa9")],
    );
    let index = build_index(&root, 10, 6);

    let found = index
        .search_source("abcd", false, false, None, 0, None)
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.results[0].truncated);
    assert_eq!(found.results[0].context, "\u{fffd}abcd");
    assert_eq!(found.scanned_bytes, 5);
    assert!(found.incomplete);
}

#[test]
fn source_search_surfaces_read_errors_after_indexing() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let sources = base.join("demo-1.0-sources.jar");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Demo.class", b"unparseable is still indexed")],
    );
    write_jar(&sources, &[("org/example/Demo.java", b"class Demo {}")]);
    let index = build_index(&root, 10, 1024);
    std::fs::write(&sources, b"corrupt after startup").unwrap();

    assert!(
        index
            .search_source("Demo", false, false, None, 0, None)
            .is_err()
    );
}

#[test]
fn returns_class_and_method_declaration_source_slices() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let class = inspection_class("org/example/Inspectable");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Inspectable.class", &class)],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[(
            "org/example/Inspectable.java",
            b"package org.example;\npublic abstract class Inspectable {\n  public abstract String greet(String value);\n}\n",
        )],
    );
    let index = build_index(&root, 10, 64 * 1024);

    let class_result = index
        .get_declaration_source("org.example.Inspectable", None, None, None, None)
        .unwrap();
    assert_eq!(class_result.results[0].start_line, 2);
    assert!(class_result.results[0].source.contains("greet"));
    let method = index
        .get_declaration_source(
            "org.example.Inspectable",
            Some("greet"),
            Some("(Ljava/lang/String;)Ljava/lang/String;"),
            None,
            None,
        )
        .unwrap();
    assert_eq!(method.results[0].kind, DeclarationKind::Method);
    assert_eq!(
        method.results[0].source.trim(),
        "public abstract String greet(String value);"
    );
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
const ACC_PUBLIC_BRIDGE_SYNTHETIC: u16 = 0x1041;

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

fn locate_declaration(
    language: SourceLanguage,
    source: &str,
    class_name: &str,
    kind: DeclarationKind,
    name: &str,
    descriptor: Option<&str>,
) -> SliceOutcome {
    SourceOutline::parse(source, language).locate(
        class_name,
        &DeclarationCandidate {
            kind,
            name: name.to_owned(),
            descriptor: descriptor.map(str::to_owned),
        },
        false,
    )
}

/// Asserts a located slice by its one-based first and last line.
fn assert_slice(outcome: SliceOutcome, start_line: usize, end_line: usize, source: &str) {
    let SliceOutcome::Found(slice) = outcome else {
        panic!("expected a slice of lines {start_line}..={end_line}, got {outcome:?}");
    };
    assert_eq!((slice.start_line, slice.end_line), (start_line, end_line));
    let expected = source
        .lines()
        .skip(start_line - 1)
        .take(end_line - start_line + 1)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(slice.source, expected);
}

fn assert_unresolved(outcome: SliceOutcome, reason: UnresolvedDeclarationReason, lines: &[usize]) {
    assert_eq!(
        outcome,
        SliceOutcome::Unresolved {
            reason,
            candidate_lines: lines.to_vec(),
        }
    );
}

const TRICKY_JAVA: &str = r#"package org.example;

/** Javadoc with { and } and ; and class Tricky { */
public class Tricky<E> {
    // a stray } brace and class Tricky { in a line comment
    private static final String BRACES = "}{;\"}", OTHER = "{";
    private static final char QUOTE = '}';
    private static final String BLOCK = """
        text block with } and ; and \""" quotes
        """;

    /* block comment } ; */
    @Deprecated
    @SuppressWarnings({"unchecked", "rawtypes"})
    public <T extends Comparable<T>> java.util.List<T> sort(
            final java.util.Collection<? extends T> values, // trailing }
            int[] limits,
            String... labels)
            throws java.io.IOException {
        String s = "{";
        return null;
    }

    int after() { return 1; }

    void add(E element, java.util.Map.Entry<String, E> entry) {}

    static class Inner {
        int after(long value) { return '}'; }
        Runnable task = () -> { System.out.println("};"); };
    }
}
"#;

#[test]
fn java_slices_ignore_braces_and_semicolons_in_comments_and_literals() {
    let locate = |class_name, kind, name, descriptor| {
        locate_declaration(
            SourceLanguage::Java,
            TRICKY_JAVA,
            class_name,
            kind,
            name,
            descriptor,
        )
    };
    let tricky = "org.example.Tricky";
    assert_slice(
        locate(tricky, DeclarationKind::Class, tricky, None),
        4,
        32,
        TRICKY_JAVA,
    );
    for (name, start, end) in [
        ("BRACES", 6, 6),
        ("OTHER", 6, 6),
        ("QUOTE", 7, 7),
        ("BLOCK", 8, 10),
    ] {
        let descriptor = Some("Ljava/lang/String;");
        assert_slice(
            locate(tricky, DeclarationKind::Field, name, descriptor),
            start,
            end,
            TRICKY_JAVA,
        );
    }
    let sort = locate(
        tricky,
        DeclarationKind::Method,
        "sort",
        Some("(Ljava/util/Collection;[I[Ljava/lang/String;)Ljava/util/List;"),
    );
    assert_slice(sort, 13, 22, TRICKY_JAVA);
    let after = locate(tricky, DeclarationKind::Method, "after", Some("()I"));
    assert_slice(after, 24, 24, TRICKY_JAVA);
    let add = locate(
        tricky,
        DeclarationKind::Method,
        "add",
        Some("(Ljava/lang/Object;Ljava/util/Map$Entry;)V"),
    );
    assert_slice(add, 26, 26, TRICKY_JAVA);
}

#[test]
fn java_inner_class_members_are_scoped_to_their_type() {
    let locate = |class_name, kind, name, descriptor| {
        locate_declaration(
            SourceLanguage::Java,
            TRICKY_JAVA,
            class_name,
            kind,
            name,
            descriptor,
        )
    };
    let inner = "org.example.Tricky$Inner";
    assert_slice(
        locate(inner, DeclarationKind::Class, inner, None),
        28,
        31,
        TRICKY_JAVA,
    );
    let after = locate(inner, DeclarationKind::Method, "after", Some("(J)I"));
    assert_slice(after, 29, 29, TRICKY_JAVA);
    let task = locate(
        inner,
        DeclarationKind::Field,
        "task",
        Some("Ljava/lang/Runnable;"),
    );
    assert_slice(task, 30, 30, TRICKY_JAVA);
    assert_unresolved(
        locate(inner, DeclarationKind::Method, "sort", Some("()V")),
        UnresolvedDeclarationReason::NotFound,
        &[],
    );
    for local in [
        "org.example.Tricky$1",
        "org.example.Tricky$1Local",
        "org.example.Missing",
    ] {
        assert_unresolved(
            locate(local, DeclarationKind::Class, local, None),
            UnresolvedDeclarationReason::NotFound,
            &[],
        );
    }
}

const OVERLOADS_JAVA: &str = r#"package org.example;

public class Overloads {
    public Overloads(String name) {}
    public Overloads(int size, long... rest) {}

    void put(String value) {}
    void put(int value) {}
    void put(Object[][] value) {}
    <T extends Number> void put(T number, T[] numbers) {}

    void take(first.Type value) {}
    void take(second.Type value) {}

    class Inner {
        Inner(int code) {}
    }

    enum Mode {
        @Deprecated FIRST(1),
        SECOND(2) {
            @Override public String toString() { return "}"; }
        };

        Mode(int code) {}
    }
}
"#;

#[test]
fn java_overloads_are_selected_by_descriptor_regardless_of_source_order() {
    let locate = |class_name, name, descriptor| {
        locate_declaration(
            SourceLanguage::Java,
            OVERLOADS_JAVA,
            class_name,
            DeclarationKind::Method,
            name,
            Some(descriptor),
        )
    };
    let overloads = "org.example.Overloads";
    for (descriptor, line) in [
        ("(Ljava/lang/Number;[Ljava/lang/Number;)V", 10),
        ("([[Ljava/lang/Object;)V", 9),
        ("(I)V", 8),
        ("(Ljava/lang/String;)V", 7),
    ] {
        assert_slice(
            locate(overloads, "put", descriptor),
            line,
            line,
            OVERLOADS_JAVA,
        );
    }
    assert_slice(
        locate(overloads, "Overloads", "(I[J)V"),
        5,
        5,
        OVERLOADS_JAVA,
    );
    assert_slice(
        locate(overloads, "Overloads", "(Ljava/lang/String;)V"),
        4,
        4,
        OVERLOADS_JAVA,
    );
    let inner = locate(
        "org.example.Overloads$Inner",
        "Inner",
        "(Lorg/example/Overloads;I)V",
    );
    assert_slice(inner, 16, 16, OVERLOADS_JAVA);
    let mode = locate(
        "org.example.Overloads$Mode",
        "Mode",
        "(Ljava/lang/String;II)V",
    );
    assert_slice(mode, 25, 25, OVERLOADS_JAVA);

    assert_unresolved(
        locate(overloads, "take", "(Lfirst/Type;)V"),
        UnresolvedDeclarationReason::Ambiguous,
        &[12, 13],
    );
    assert_unresolved(
        locate(overloads, "put", "(J)V"),
        UnresolvedDeclarationReason::Unproven,
        &[7, 8, 9, 10],
    );
    assert_unresolved(
        locate(overloads, "missing", "()V"),
        UnresolvedDeclarationReason::NotFound,
        &[],
    );
}

#[test]
fn java_enum_constants_are_fields_with_their_arguments_and_bodies() {
    let locate = |name| {
        locate_declaration(
            SourceLanguage::Java,
            OVERLOADS_JAVA,
            "org.example.Overloads$Mode",
            DeclarationKind::Field,
            name,
            Some("Lorg/example/Overloads$Mode;"),
        )
    };
    assert_slice(locate("FIRST"), 20, 20, OVERLOADS_JAVA);
    assert_slice(locate("SECOND"), 21, 23, OVERLOADS_JAVA);
}

const TRICKY_KOTLIN: &str = r#"package org.example

/* outer /* nested } class KTricky { */ still a comment { */
class KTricky<E : Number>(val id: Int, name: String) {
    private val template = "value ${ mapOf("}" to "{").size } }"
    val raw = """
        raw } ${ "\"" } ;
    """

    // fun render(x: Int) {
    @JvmOverloads
    fun render(
        prefix: String?,
        vararg counts: Int,
    ): String {
        return "$prefix}"
    }

    fun render(prefix: String, block: (Int) -> Unit) = prefix
        .trim()

    suspend fun load(id: Long, element: E): String? = null

    fun String.shout(times: Int = 1, values: Array<out Int?>): String = this

    var counter: Int = 0
        private set

    inner class Nested {
        fun render(value: Double) {}
    }

    companion object {
        const val LIMIT = 3
    }
}
"#;

#[test]
fn kotlin_slices_handle_nested_comments_templates_and_expression_bodies() {
    let locate = |class_name, kind, name, descriptor| {
        locate_declaration(
            SourceLanguage::Kotlin,
            TRICKY_KOTLIN,
            class_name,
            kind,
            name,
            descriptor,
        )
    };
    let tricky = "org.example.KTricky";
    assert_slice(
        locate(tricky, DeclarationKind::Class, tricky, None),
        4,
        36,
        TRICKY_KOTLIN,
    );
    for (name, start, end) in [
        ("id", 4, 4),
        ("template", 5, 5),
        ("raw", 6, 8),
        ("counter", 26, 27),
        ("LIMIT", 34, 34),
    ] {
        assert_slice(
            locate(tricky, DeclarationKind::Field, name, Some("I")),
            start,
            end,
            TRICKY_KOTLIN,
        );
    }
    let method = |name, descriptor| locate(tricky, DeclarationKind::Method, name, Some(descriptor));
    assert_slice(
        method("render", "(Ljava/lang/String;[I)Ljava/lang/String;"),
        11,
        17,
        TRICKY_KOTLIN,
    );
    assert_slice(
        method(
            "render",
            "(Ljava/lang/String;Lkotlin/jvm/functions/Function1;)Ljava/lang/String;",
        ),
        19,
        20,
        TRICKY_KOTLIN,
    );
    assert_slice(
        method(
            "load",
            "(JLjava/lang/Number;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;",
        ),
        22,
        22,
        TRICKY_KOTLIN,
    );
    assert_slice(
        method(
            "shout",
            "(Ljava/lang/String;I[Ljava/lang/Integer;)Ljava/lang/String;",
        ),
        24,
        24,
        TRICKY_KOTLIN,
    );
    assert_slice(
        method("KTricky", "(ILjava/lang/String;)V"),
        4,
        4,
        TRICKY_KOTLIN,
    );
    assert_unresolved(
        method("render", "(I)V"),
        UnresolvedDeclarationReason::Unproven,
        &[11, 19],
    );

    let nested = "org.example.KTricky$Nested";
    assert_slice(
        locate(nested, DeclarationKind::Class, nested, None),
        29,
        31,
        TRICKY_KOTLIN,
    );
    assert_slice(
        locate(nested, DeclarationKind::Method, "render", Some("(D)V")),
        30,
        30,
        TRICKY_KOTLIN,
    );
    let companion = "org.example.KTricky$Companion";
    assert_slice(
        locate(companion, DeclarationKind::Class, companion, None),
        33,
        35,
        TRICKY_KOTLIN,
    );
}

const TYPE_FORMS_JAVA: &str = r#"package org.example;

public interface Forms {
    record Point(int x, @Deprecated long y) implements Forms {
        static Point origin() { return new Point(0, 0); }
    }

    @interface Marker {
        String value() default "};";
    }

    default <T> T pick(java.util.List<? extends T> values) { return values.get(0); }
}
"#;

const TYPE_FORMS_KOTLIN: &str = r##"package org.example

data class Pair(val left: String, val right: String)

object Registry {
    fun lookup(key: String) = key
}

enum class Color(val rgb: Int) {
    RED(0xff0000), GREEN(0x00ff00);

    fun hex(): String = "#" +
        rgb.toString(16)
}
"##;

#[test]
fn kotlin_expression_bodies_continue_over_operators_and_conditions() {
    let source = r#"abstract class Exprs {
    fun twice(x: Int) = x *
        2
    fun choose(x: Int) = if (x > 0)
        x
    else
        -x
    fun greater(a: Int, b: Int) = a >
        b
    fun less(a: Int, b: Int) = a <
        b
    val items: List<Int>
        get() = listOf(1)
    abstract fun <T> wrap(value: T): List<T>
    val after = 1
}
"#;
    let locate = |kind, name, descriptor| {
        locate_declaration(
            SourceLanguage::Kotlin,
            source,
            "Exprs",
            kind,
            name,
            descriptor,
        )
    };
    for (name, descriptor, start, end) in [
        ("twice", "(I)I", 2, 3),
        ("choose", "(I)I", 4, 7),
        ("greater", "(II)Z", 8, 9),
        ("less", "(II)Z", 10, 11),
        ("wrap", "(Ljava/lang/Object;)Ljava/util/List;", 14, 14),
    ] {
        assert_slice(
            locate(DeclarationKind::Method, name, Some(descriptor)),
            start,
            end,
            source,
        );
    }
    // A line-ending `>` that closes type arguments ends the declaration.
    assert_slice(
        locate(DeclarationKind::Field, "items", None),
        12,
        13,
        source,
    );
    assert_slice(
        locate(DeclarationKind::Field, "after", None),
        15,
        15,
        source,
    );
}

#[test]
fn java_and_kotlin_type_forms_are_outlined() {
    let java = |class_name, kind, name, descriptor| {
        locate_declaration(
            SourceLanguage::Java,
            TYPE_FORMS_JAVA,
            class_name,
            kind,
            name,
            descriptor,
        )
    };
    let point = "org.example.Forms$Point";
    assert_slice(
        java(point, DeclarationKind::Field, "y", None),
        4,
        4,
        TYPE_FORMS_JAVA,
    );
    assert_slice(
        java(
            point,
            DeclarationKind::Method,
            "origin",
            Some("()Lorg/example/Forms$Point;"),
        ),
        5,
        5,
        TYPE_FORMS_JAVA,
    );
    let marker = "org.example.Forms$Marker";
    assert_slice(
        java(marker, DeclarationKind::Class, marker, None),
        8,
        10,
        TYPE_FORMS_JAVA,
    );
    assert_slice(
        java(
            marker,
            DeclarationKind::Method,
            "value",
            Some("()Ljava/lang/String;"),
        ),
        9,
        9,
        TYPE_FORMS_JAVA,
    );
    assert_slice(
        java(
            "org.example.Forms",
            DeclarationKind::Method,
            "pick",
            Some("(Ljava/util/List;)Ljava/lang/Object;"),
        ),
        12,
        12,
        TYPE_FORMS_JAVA,
    );

    let kotlin = |class_name, kind, name, descriptor| {
        locate_declaration(
            SourceLanguage::Kotlin,
            TYPE_FORMS_KOTLIN,
            class_name,
            kind,
            name,
            descriptor,
        )
    };
    let pair = "org.example.Pair";
    assert_slice(
        kotlin(pair, DeclarationKind::Class, pair, None),
        3,
        3,
        TYPE_FORMS_KOTLIN,
    );
    assert_slice(
        kotlin(pair, DeclarationKind::Field, "right", None),
        3,
        3,
        TYPE_FORMS_KOTLIN,
    );
    let registry = "org.example.Registry";
    assert_slice(
        kotlin(registry, DeclarationKind::Class, registry, None),
        5,
        7,
        TYPE_FORMS_KOTLIN,
    );
    assert_slice(
        kotlin(
            registry,
            DeclarationKind::Method,
            "lookup",
            Some("(Ljava/lang/String;)Ljava/lang/String;"),
        ),
        6,
        6,
        TYPE_FORMS_KOTLIN,
    );
    let color = "org.example.Color";
    assert_slice(
        kotlin(color, DeclarationKind::Field, "GREEN", None),
        10,
        10,
        TYPE_FORMS_KOTLIN,
    );
    assert_slice(
        kotlin(color, DeclarationKind::Field, "rgb", None),
        9,
        9,
        TYPE_FORMS_KOTLIN,
    );
    assert_slice(
        kotlin(
            color,
            DeclarationKind::Method,
            "Color",
            Some("(Ljava/lang/String;II)V"),
        ),
        9,
        9,
        TYPE_FORMS_KOTLIN,
    );
    assert_slice(
        kotlin(
            color,
            DeclarationKind::Method,
            "hex",
            Some("()Ljava/lang/String;"),
        ),
        12,
        13,
        TYPE_FORMS_KOTLIN,
    );
}

#[test]
fn hostile_nesting_depth_is_bounded() {
    let depth = 100_000;
    let types = format!(
        "class Deep {{\n    fun f(x: {}Int{}, y: {}Int{}) {{}}\n}}\n",
        "(".repeat(depth),
        ")".repeat(depth),
        "Array<".repeat(depth),
        ">".repeat(depth)
    );
    assert_unresolved(
        locate_declaration(
            SourceLanguage::Kotlin,
            &types,
            "Deep",
            DeclarationKind::Method,
            "f",
            Some("(I[I)V"),
        ),
        UnresolvedDeclarationReason::Unproven,
        &[2],
    );
    let templates = format!(
        "class Deep {{\n    val text = \"{}\"\n}}\n",
        "${\"".repeat(depth)
    );
    let outcome = locate_declaration(
        SourceLanguage::Kotlin,
        &templates,
        "Deep",
        DeclarationKind::Class,
        "Deep",
        None,
    );
    assert!(matches!(outcome, SliceOutcome::Found(slice) if slice.start_line == 1));
}

#[test]
fn truncated_and_multibyte_sources_keep_utf8_slices_and_line_numbers() {
    let source = "class Tükör {\n    String árvíz = \"}é\";\n    void tükör(String é) {\n        int x = 1;\n";
    let locate = |kind, name, descriptor| {
        locate_declaration(
            SourceLanguage::Java,
            source,
            "org.example.Tükör",
            kind,
            name,
            descriptor,
        )
    };
    assert_slice(locate(DeclarationKind::Field, "árvíz", None), 2, 2, source);
    // The truncated method and class extend to the end of the bounded source.
    assert_slice(
        locate(
            DeclarationKind::Method,
            "tükör",
            Some("(Ljava/lang/String;)V"),
        ),
        3,
        4,
        source,
    );
    assert_slice(locate(DeclarationKind::Class, "Tükör", None), 1, 4, source);
    let kotlin = "class K {\n    val text = \"\"\"\n        unterminated }";
    assert_slice(
        locate_declaration(
            SourceLanguage::Kotlin,
            kotlin,
            "K",
            DeclarationKind::Field,
            "text",
            None,
        ),
        2,
        3,
        kotlin,
    );
}

#[test]
fn declaration_lookup_reports_overloads_by_descriptor_and_explicit_uncertainty() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    // The classfile order is the reverse of the source order.
    let overloads = member_class(
        "org/example/Overloads",
        &[],
        &[
            ("put", "(Ljava/lang/Number;[Ljava/lang/Number;)V"),
            ("put", "(I)V"),
            ("put", "(Ljava/lang/String;)V"),
            ("put", "(J)V"),
        ],
    );
    let kotlin = member_class(
        "org/example/KTricky",
        &[("raw", "Ljava/lang/String;")],
        &[(
            "load",
            "(JLjava/lang/Number;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;",
        )],
    );
    write_jar(
        &base.join("demo-1.0.jar"),
        &[
            ("org/example/Overloads.class", &overloads),
            ("org/example/KTricky.class", &kotlin),
        ],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Overloads.java", OVERLOADS_JAVA.as_bytes()),
            ("org/example/KTricky.kt", TRICKY_KOTLIN.as_bytes()),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);
    let lookup = |class_name, member, descriptor| {
        index
            .get_declaration_source(class_name, Some(member), descriptor, None, None)
            .unwrap()
    };

    let integer = lookup("org.example.Overloads", "put", Some("(I)V"));
    assert_eq!(integer.results.len(), 1);
    assert_eq!(
        (integer.results[0].start_line, integer.results[0].end_line),
        (8, 8)
    );
    assert_eq!(integer.results[0].source.trim(), "void put(int value) {}");
    assert!(integer.unresolved.is_empty());

    let unproven = lookup("org.example.Overloads", "put", Some("(J)V"));
    assert!(unproven.results.is_empty());
    assert_eq!(unproven.unresolved.len(), 1);
    let unresolved = &unproven.unresolved[0];
    assert_eq!(unresolved.reason, UnresolvedDeclarationReason::Unproven);
    assert_eq!(unresolved.candidate_lines, vec![7, 8, 9, 10]);
    assert_eq!(unresolved.descriptor.as_deref(), Some("(J)V"));
    assert_eq!(unresolved.entry, "org/example/Overloads.java");
    assert!(!unresolved.truncated);

    let ambiguous = lookup("org.example.Overloads", "put", None);
    assert!(ambiguous.results.is_empty() && ambiguous.unresolved.is_empty());
    assert_eq!(ambiguous.ambiguous_candidates.len(), 4);

    let suspend = lookup(
        "org.example.KTricky",
        "load",
        Some("(JLjava/lang/Number;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;"),
    );
    assert_eq!(suspend.results[0].start_line, 22);
    assert_eq!(suspend.results[0].entry, "org/example/KTricky.kt");
    let raw = lookup("org.example.KTricky", "raw", None);
    assert_eq!((raw.results[0].start_line, raw.results[0].end_line), (6, 8));
}

#[test]
fn declaration_lookup_preserves_truncation_and_missing_source_states() {
    let root = TempDir::new().unwrap();
    let with_sources = root.path().join("org/example/demo/1.0");
    let without_sources = root.path().join("org/example/bare/1.0");
    let class = member_class("org/example/Overloads", &[], &[("take", "(Lfirst/Type;)V")]);
    write_jar(
        &with_sources.join("demo-1.0.jar"),
        &[("org/example/Overloads.class", &class)],
    );
    write_jar(
        &with_sources.join("demo-1.0-sources.jar"),
        &[("org/example/Overloads.java", OVERLOADS_JAVA.as_bytes())],
    );
    write_jar(
        &without_sources.join("bare-1.0.jar"),
        &[("org/example/Overloads.class", &class)],
    );
    // The limit cuts the source inside the second `take` overload.
    let limit = OVERLOADS_JAVA.find("second.Type").unwrap();
    let index = build_index(&root, 10, limit);

    let member = index
        .get_declaration_source("org.example.Overloads", Some("take"), None, None, None)
        .unwrap();
    assert!(member.results.is_empty());
    assert_eq!(
        member.unresolved.len(),
        1,
        "only the artifact with sources answers"
    );
    let unresolved = &member.unresolved[0];
    assert!(unresolved.truncated);
    assert_eq!(unresolved.reason, UnresolvedDeclarationReason::Ambiguous);
    assert_eq!(unresolved.candidate_lines, vec![12, 13]);
    assert_eq!(
        unresolved.source_jar.coordinate,
        "org.example:demo:1.0:sources"
    );

    let class = index
        .get_declaration_source("org.example.Overloads", None, None, None, None)
        .unwrap();
    assert_eq!(class.results.len(), 1);
    let result = &class.results[0];
    assert!(result.truncated);
    assert_eq!((result.start_line, result.end_line), (3, 13));
    assert!(result.source.ends_with("    void take("));
    assert!(OVERLOADS_JAVA.starts_with(&format!("package org.example;\n\n{}", result.source)));

    let class_lookup = index
        .get_declaration_source(
            "org.example.Overloads",
            None,
            None,
            Some("bare-1.0.jar"),
            None,
        )
        .unwrap();
    assert!(class_lookup.results.is_empty() && class_lookup.unresolved.is_empty());
}

const CUT_JAVA: &str = r#"package org.example;

/** Padding so that the source limit cut below still admits the classfile of `Cut` itself, which is read under the same limit. */
public class Cut {
    void f(String value) {}
    void f(int value) {}
}
"#;

const COVARIANT_JAVA: &str = r#"package org.example;

import java.util.function.Supplier;

public class Covariant implements Supplier<String> {
    public String get() { return "x"; }
}
"#;

#[test]
fn declaration_lookup_reports_cut_overloads_and_bridges_as_unproven() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let cut = member_class(
        "org/example/Cut",
        &[],
        &[("f", "(I)V"), ("f", "(Ljava/lang/String;)V")],
    );
    let covariant = member_class_with_access(
        "org/example/Covariant",
        &[],
        &[
            ("get", "()Ljava/lang/String;", ACC_PUBLIC),
            ("get", "()Ljava/lang/Object;", ACC_PUBLIC_BRIDGE_SYNTHETIC),
        ],
    );
    write_jar(
        &base.join("demo-1.0.jar"),
        &[
            ("org/example/Cut.class", &cut),
            ("org/example/Covariant.class", &covariant),
        ],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Cut.java", CUT_JAVA.as_bytes()),
            ("org/example/Covariant.java", COVARIANT_JAVA.as_bytes()),
        ],
    );
    // The limit cuts the parameter list of the only `f` that is read; `f(int)` is unread.
    let limit = CUT_JAVA.find("String value").unwrap() + "String".len();
    let cut_index = build_index(&root, 10, limit);
    let index = build_index(&root, 10, 64 * 1024);
    let lookup = |index: &MavenIndex, class_name, member, descriptor| {
        index
            .get_declaration_source(class_name, Some(member), Some(descriptor), None, None)
            .unwrap()
    };

    let cut = lookup(&cut_index, "org.example.Cut", "f", "(I)V");
    assert!(
        cut.results.is_empty(),
        "a cut parameter list is not a match"
    );
    assert_eq!(cut.unresolved.len(), 1);
    let unresolved = &cut.unresolved[0];
    assert_eq!(unresolved.reason, UnresolvedDeclarationReason::Unproven);
    assert_eq!(unresolved.candidate_lines, vec![5]);
    assert!(unresolved.truncated);

    let bridge = lookup(
        &index,
        "org.example.Covariant",
        "get",
        "()Ljava/lang/Object;",
    );
    assert!(
        bridge.results.is_empty(),
        "a bridge has no source declaration"
    );
    assert_eq!(bridge.unresolved.len(), 1);
    assert_eq!(
        bridge.unresolved[0].reason,
        UnresolvedDeclarationReason::Unproven
    );
    assert_eq!(bridge.unresolved[0].candidate_lines, vec![6]);
    assert!(!bridge.unresolved[0].truncated);

    let source = lookup(
        &index,
        "org.example.Covariant",
        "get",
        "()Ljava/lang/String;",
    );
    assert!(source.unresolved.is_empty());
    assert_eq!(
        (source.results[0].start_line, source.results[0].end_line),
        (6, 6)
    );
}

#[test]
fn indexes_and_filters_constant_pool_references() {
    assert!(
        std::mem::size_of::<IndexedReference>() <= 16,
        "reference records must remain compact because repositories retain millions of them"
    );
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    let caller = referencing_class("org/example/Caller", "org/example/Target");
    let target = hierarchy_class("org/example/Target", "java/lang/Object", &[]);
    write_jar(
        &jar,
        &[
            ("org/example/Caller.class", &caller),
            ("org/example/Target.class", &target),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);

    let jar = &index.jars[0];
    let caller_facts = jar
        .class_facts
        .iter()
        .filter(|facts| jar.fact_string(facts.source_class) == "org.example.Caller")
        .collect::<Vec<_>>();
    assert_eq!(caller_facts.len(), 1, "source class facts must be grouped");
    let target_owners = caller_facts[0]
        .references
        .iter()
        .filter(|reference| jar.fact_string(reference.target_owner) == "org.example.Target")
        .map(|reference| reference.target_owner)
        .collect::<Vec<_>>();
    assert!(target_owners.len() >= 2);
    assert!(
        target_owners.windows(2).all(|pair| pair[0] == pair[1]),
        "repeated reference strings must use one compact ID per JAR"
    );

    let inbound = index
        .search_class_references(
            "org.example.Target",
            ReferenceDirection::Inbound,
            Some(ClassReferenceKind::Method),
            Some("call"),
            Some("()V"),
            None,
            None,
        )
        .unwrap();
    assert_eq!(inbound.len(), 1);
    assert_eq!(inbound[0].source_class, "org.example.Caller");
    assert_eq!(inbound[0].target_artifacts, vec!["org.example:demo:1.0"]);
    let outbound = index
        .search_class_references(
            "org.example.Caller",
            ReferenceDirection::Outbound,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(outbound.iter().any(|reference| {
        reference.kind == ClassReferenceKind::Class
            && reference.target_owner == "org.example.Target"
    }));
    assert!(
        outbound
            .iter()
            .all(|reference| reference.target_owner != "org.example.Caller")
    );
}

#[test]
fn indexes_service_module_and_spring_provider_facts() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    let module = module_info_class();
    write_jar(
        &jar,
        &[
            ("module-info.class", &module),
            (
                "META-INF/services/example.Service",
                b"# comment\nexample.Provider\ninvalid provider\nexample.Provider\n",
            ),
            (
                "META-INF/spring.factories",
                b"example.Factory=example.First,\\\n example.Second\nbroken\n",
            ),
            (
                "META-INF/spring/example.ImportSelector.imports",
                b"example.Imported\n",
            ),
        ],
    );
    let index = build_index(&root, 20, 64 * 1024);

    let service = index.search_providers(
        Some("example.Service"),
        None,
        Some(ProviderDescriptorKind::ServiceLoader),
        None,
        None,
    );
    assert_eq!(service.len(), 1);
    assert_eq!(service[0].provider.as_deref(), Some("example.Provider"));
    let module_provides = index.search_providers(
        Some("example.Service"),
        Some("example.Provider"),
        Some(ProviderDescriptorKind::ModuleProvides),
        None,
        None,
    );
    assert_eq!(module_provides.len(), 1);
    let uses = index.search_providers(
        Some("example.Used"),
        None,
        Some(ProviderDescriptorKind::ModuleUses),
        None,
        None,
    );
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].provider, None);
    assert_eq!(
        index
            .search_providers(
                Some("example.Factory"),
                None,
                Some(ProviderDescriptorKind::SpringFactories),
                None,
                None,
            )
            .len(),
        2
    );
}

#[test]
fn malformed_and_non_maven_jars_are_skipped() {
    let root = TempDir::new().unwrap();
    let malformed = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    std::fs::create_dir_all(malformed.parent().unwrap()).unwrap();
    std::fs::write(malformed, b"not a zip").unwrap();
    write_jar(&root.path().join("standalone.jar"), &[("Foo.class", b"x")]);

    let index = build_index(&root, 10, 1024);
    assert_eq!(
        index.stats(),
        IndexStats {
            jar_count: 0,
            source_jar_count: 0,
            class_count: 0,
            unique_class_count: 0,
            artifact_count: 0,
            skipped_classes: 0,
            skipped_oversized_classes: 0,
            duplicate_entries: 0,
            unaddressable_entries: 0,
            stale_reactor_outputs: false,
        }
    );
}

const OUTSIDE_MARKER: &str = "outside-marker-secret";

fn outside_pom(directory: &Path) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::write(
        directory.join("demo-1.0.pom"),
        format!("<project><description>{OUTSIDE_MARKER}</description></project>"),
    )
    .unwrap();
}

#[test]
fn exact_coordinates_reject_empty_dot_and_separator_segments() {
    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    outside_pom(&outside.path().join("demo/1.0"));
    let index = build_index(&root, 10, 1024);
    let absolute = outside.path().display().to_string().replace('/', ".");
    for coordinate in [
        format!("{absolute}:demo:1.0"),
        ".com.example:demo:1.0".to_owned(),
        "com.example.:demo:1.0".to_owned(),
        "com..example:demo:1.0".to_owned(),
        ".:demo:1.0".to_owned(),
        "com.example:..:1.0".to_owned(),
        "com.example:demo:..".to_owned(),
        "com/example:demo:1.0".to_owned(),
        "com\\example:demo:1.0".to_owned(),
        "com.example:de/mo:1.0".to_owned(),
        "com.example:demo:1.0/".to_owned(),
        "com.example:demo:1.0\\..\\x".to_owned(),
        "com.example:demo:1.0:../../classifier".to_owned(),
        "com.example:demo:1.0:sources".to_owned(),
    ] {
        assert!(
            validate_exact_coordinate(&coordinate).is_err(),
            "{coordinate}"
        );
        let error = index.pom_descriptor(&coordinate).expect_err(&coordinate);
        assert!(!error.to_string().contains(OUTSIDE_MARKER));
        assert!(index.artifact_health(&coordinate).is_err(), "{coordinate}");
    }
    for coordinate in [
        "org.example:demo:1.0",
        "org.example:demo:1.0-SNAPSHOT",
        "org.example-x:demo_y:1.0.0.RELEASE",
    ] {
        validate_exact_coordinate(coordinate).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn exact_artifact_lookups_do_not_follow_symlinks_outside_the_repository() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    outside_pom(&outside.path().join("demo/1.0"));
    std::fs::write(outside.path().join("demo/1.0/demo-1.0-evil.jar"), b"x").unwrap();
    let index = build_index(&root, 10, 1024);

    // Symlinked group directory.
    std::fs::create_dir_all(root.path().join("org")).unwrap();
    symlink(outside.path(), root.path().join("org/example")).unwrap();
    // Symlinked version directory.
    let linked_version = root.path().join("org/linked/demo");
    std::fs::create_dir_all(&linked_version).unwrap();
    symlink(outside.path().join("demo/1.0"), linked_version.join("1.0")).unwrap();
    // Symlinked POM file and jar inside a real artifact directory.
    let real = root.path().join("org/real/demo/1.0");
    std::fs::create_dir_all(&real).unwrap();
    symlink(
        outside.path().join("demo/1.0/demo-1.0.pom"),
        real.join("demo-1.0.pom"),
    )
    .unwrap();
    symlink(
        outside.path().join("demo/1.0/demo-1.0-evil.jar"),
        real.join("demo-1.0-evil.jar"),
    )
    .unwrap();

    for coordinate in [
        "org.example:demo:1.0",
        "org.linked:demo:1.0",
        "org.real:demo:1.0",
    ] {
        let error = index.pom_descriptor(coordinate).expect_err(coordinate);
        assert!(error.is::<ArtifactOutsideRepository>(), "{coordinate}");
        let message = error.to_string();
        assert!(!message.contains(OUTSIDE_MARKER));
        assert!(!message.contains(outside.path().to_str().unwrap()));
    }
    for coordinate in ["org.example:demo:1.0", "org.linked:demo:1.0"] {
        let error = index.artifact_health(coordinate).expect_err(coordinate);
        assert!(error.is::<ArtifactOutsideRepository>(), "{coordinate}");
    }
    // Symlinked files are never listed as artifact files.
    let health = index.artifact_health("org.real:demo:1.0").unwrap();
    assert!(health.found);
    assert!(health.files.is_empty());

    // A missing artifact below a symlinked parent is still rejected, not reported as absent.
    let error = index
        .pom_descriptor("org.example:missing:1.0")
        .expect_err("missing artifact below outward symlink");
    assert!(error.is::<ArtifactOutsideRepository>());
}

#[cfg(unix)]
#[test]
fn exact_artifact_lookups_reject_dangling_symlinks_outside_the_repository() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let index = build_index(&root, 10, 1024);
    let missing_outside = outside.path().join("missing");

    // Dangling group directory symlink.
    std::fs::create_dir_all(root.path().join("org")).unwrap();
    symlink(&missing_outside, root.path().join("org/dangling")).unwrap();
    // Dangling relative POM symlink inside a real artifact directory.
    let real = root.path().join("org/real/demo/1.0");
    std::fs::create_dir_all(&real).unwrap();
    let depth = real.canonicalize().unwrap().components().count() - 1;
    let relative_outside = std::iter::repeat_n("..", depth)
        .collect::<PathBuf>()
        .join(missing_outside.strip_prefix("/").unwrap())
        .join("demo-1.0.pom");
    symlink(&relative_outside, real.join("demo-1.0.pom")).unwrap();
    // Chained dangling symlinks: in-repository hop to an outward dangling link.
    symlink(
        root.path().join("org/dangling"),
        root.path().join("org/chained"),
    )
    .unwrap();

    for coordinate in ["org.dangling:demo:1.0", "org.chained:demo:1.0"] {
        for error in [
            index.pom_descriptor(coordinate).expect_err(coordinate),
            index.artifact_health(coordinate).expect_err(coordinate),
        ] {
            assert!(error.is::<ArtifactOutsideRepository>(), "{coordinate}");
            assert!(!error.to_string().contains(outside.path().to_str().unwrap()));
        }
    }
    let error = index
        .pom_descriptor("org.real:demo:1.0")
        .expect_err("dangling outward POM symlink");
    assert!(error.is::<ArtifactOutsideRepository>());
    assert!(!error.to_string().contains(outside.path().to_str().unwrap()));

    // A dangling symlink that stays inside the repository is still an absent artifact.
    symlink(
        root.path().join("org/nowhere"),
        root.path().join("org/inside"),
    )
    .unwrap();
    assert!(!index.pom_descriptor("org.inside:demo:1.0").unwrap().found);
    assert!(!index.artifact_health("org.inside:demo:1.0").unwrap().found);
}

#[cfg(unix)]
#[test]
fn exact_artifact_lookups_allow_symlinks_that_stay_inside_the_repository() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let real = root.path().join("org/example/demo/1.0");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("demo-1.0.pom"), "<project/>").unwrap();
    symlink(
        root.path().join("org/example"),
        root.path().join("org/alias"),
    )
    .unwrap();
    let index = build_index(&root, 10, 1024);

    assert!(index.pom_descriptor("org.alias:demo:1.0").unwrap().found);
    assert!(!index.pom_descriptor("org.alias:demo:2.0").unwrap().found);
}

fn shape_variant(super_class: &[u8], member: &[u8]) -> Vec<u8> {
    let mut bytes = inspection_class("org/example/Shape");
    replace_ascii(&mut bytes, b"java/lang/Object", super_class);
    replace_ascii(&mut bytes, b"greet", member);
    bytes
}

#[test]
fn multi_release_manifest_flag_parsing_is_strict_and_case_insensitive() {
    assert!(manifest_declares_multi_release(
        "Manifest-Version: 1.0\nmulti-release:  TRUE\n"
    ));
    assert!(manifest_declares_multi_release(
        "Manifest-Version: 1.0\nMulti-Rel\n ease: true\n"
    ));
    assert!(manifest_declares_multi_release(
        "Manifest-Version: 1.0\rMulti-Release: true\r\r"
    ));
    assert!(manifest_declares_multi_release(
        "Manifest-Version: 1.0\rMulti-Rel\r ease: true\r\r"
    ));
    assert!(!manifest_declares_multi_release(
        "Manifest-Version: 1.0\r\rMulti-Release: true\r"
    ));
    assert!(!manifest_declares_multi_release("Multi-Release: false\n"));
    assert!(!manifest_declares_multi_release("Created-By: x\n"));
    assert!(!manifest_declares_multi_release(
        "Manifest-Version: 1.0\n\nName: a\nMulti-Release: true\n"
    ));
}

#[test]
fn effective_class_entries_follow_manifest_flag_base_fallback_and_minimum_version() {
    let entries = [
        "META-INF/versions/11/a/Both.class",
        "META-INF/versions/17/a/Both.class",
        "META-INF/versions/17/a/Only.class",
        "META-INF/versions/8/a/Old.class",
        "META-INF/versions/x/a/Bad.class",
        "META-INF/versions/+11/a/Signed.class",
        "META-INF/versions/011/a/Padded.class",
        "META-INF/versions/+21/a/Both.class",
        "META-INF/versions/021/a/Both.class",
        "a/Both.class",
        "a/Base.class",
    ]
    .map(str::to_owned);
    let enabled = effective_class_entries(&entries, true);
    assert_eq!(
        enabled.into_iter().collect::<Vec<_>>(),
        vec![
            ("a/Base.class".to_owned(), "a/Base.class".to_owned()),
            (
                "a/Both.class".to_owned(),
                "META-INF/versions/17/a/Both.class".to_owned()
            ),
            (
                "a/Only.class".to_owned(),
                "META-INF/versions/17/a/Only.class".to_owned()
            ),
        ]
    );
    let disabled = effective_class_entries(&entries, false);
    assert_eq!(
        disabled.into_values().collect::<Vec<_>>(),
        vec!["a/Base.class", "a/Both.class"]
    );
}

#[test]
fn all_classfile_tools_use_the_same_multi_release_variant() {
    let root = TempDir::new().unwrap();
    let base = shape_variant(b"java/lang/Object", b"greet");
    let java11 = shape_variant(b"java/lang/Number", b"mid11");
    let java17 = shape_variant(b"java/lang/Number", b"late7");
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[
            MULTI_RELEASE_MANIFEST,
            ("org/example/Shape.class", &base),
            ("META-INF/versions/11/org/example/Shape.class", &java11),
            ("META-INF/versions/17/org/example/Shape.class", &java17),
        ],
    );
    write_jar(
        &root.path().join("org/example/demo/2.0/demo-2.0.jar"),
        &[("org/example/Shape.class", &base)],
    );
    write_jar(
        &root.path().join("org/example/legacy/1.0/legacy-1.0.jar"),
        &[
            ("org/example/Shape.class", &base),
            ("META-INF/versions/17/org/example/Shape.class", &java17),
            (
                "META-INF/versions/17/org/example/VersionOnly.class",
                &inspection_class("org/example/VersionOnly"),
            ),
        ],
    );
    let index = build_index(&root, 50, 64 * 1024);

    let described = index
        .describe_class(
            "org.example.Shape",
            Some("org.example:demo:1.0"),
            None,
            false,
        )
        .unwrap();
    assert_eq!(described.len(), 1);
    assert_eq!(
        described[0].super_class.as_deref(),
        Some("java.lang.Number")
    );
    assert!(
        described[0]
            .methods
            .iter()
            .any(|method| method.name == "late7")
    );

    let hierarchy = |parent: &str| {
        index
            .search_type_hierarchy(parent, false, Some("org.example:demo:1.0"), None)
            .unwrap()
            .len()
    };
    assert_eq!(hierarchy("java.lang.Number"), 1);
    assert_eq!(hierarchy("java.lang.Object"), 0);

    let members = |query: &str| {
        index
            .search_class_members(query, Some("org.example:demo:1.0"), None)
            .unwrap()
            .len()
    };
    assert_eq!(members("late7"), 2);
    assert_eq!(members("mid11"), 0);
    assert_eq!(members("greet"), 0);

    let outbound = index
        .search_class_references(
            "org.example.Shape",
            ReferenceDirection::Outbound,
            Some(ClassReferenceKind::Class),
            None,
            None,
            Some("org.example:demo:1.0"),
            None,
        )
        .unwrap();
    let targets = outbound
        .iter()
        .map(|reference| reference.target_owner.as_str())
        .collect::<Vec<_>>();
    assert!(targets.contains(&"java.lang.Number"));
    assert!(!targets.contains(&"java.lang.Object"));

    let diff = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "1.0",
        "2.0",
    )
    .unwrap();
    assert!(diff.added_classes.is_empty() && diff.removed_classes.is_empty());
    assert_eq!(diff.changed_classes.len(), 1);
    assert_eq!(
        diff.changed_classes[0].previous_super_class.as_deref(),
        Some("java.lang.Number")
    );
    assert_eq!(
        diff.changed_classes[0].current_super_class.as_deref(),
        Some("java.lang.Object")
    );

    let listed = index.list_classes("org.example:demo:1.0", 0, None);
    assert_eq!(listed[0].classes, vec!["org.example.Shape"]);
}

#[test]
fn versioned_entries_without_manifest_flag_are_ignored_deterministically() {
    let root = TempDir::new().unwrap();
    let base = shape_variant(b"java/lang/Object", b"greet");
    let java17 = shape_variant(b"java/lang/Number", b"late7");
    write_jar(
        &root.path().join("org/example/legacy/1.0/legacy-1.0.jar"),
        &[
            ("org/example/Shape.class", &base),
            ("META-INF/versions/17/org/example/Shape.class", &java17),
            (
                "META-INF/versions/17/org/example/VersionOnly.class",
                &inspection_class("org/example/VersionOnly"),
            ),
        ],
    );
    let index = build_index(&root, 50, 64 * 1024);

    let described = index
        .describe_class("org.example.Shape", None, None, false)
        .unwrap();
    assert_eq!(
        described[0].super_class.as_deref(),
        Some("java.lang.Object")
    );
    assert_eq!(
        index
            .search_type_hierarchy("java.lang.Object", false, None, None)
            .unwrap()
            .len(),
        1
    );
    assert!(
        index
            .search_type_hierarchy("java.lang.Number", false, None, None)
            .unwrap()
            .is_empty()
    );
    assert!(
        index
            .describe_class("org.example.VersionOnly", None, None, false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(index.search_jars("legacy", None)[0].class_count, 1);
}

#[test]
fn cr_only_multi_release_manifest_selects_the_highest_versioned_variant() {
    let root = TempDir::new().unwrap();
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\rMulti-Release: true\r\r",
            ),
            (
                "org/example/Shape.class",
                &shape_variant(b"java/lang/Object", b"greet"),
            ),
            (
                "META-INF/versions/17/org/example/Shape.class",
                &shape_variant(b"java/lang/Number", b"late7"),
            ),
            (
                "META-INF/versions/17/org/example/VersionOnly.class",
                &inspection_class("org/example/VersionOnly"),
            ),
        ],
    );
    let index = build_index(&root, 50, 64 * 1024);

    let described = index
        .describe_class("org.example.Shape", None, None, false)
        .unwrap();
    assert_eq!(
        described[0].super_class.as_deref(),
        Some("java.lang.Number")
    );
    assert_eq!(
        index
            .search_type_hierarchy("java.lang.Number", false, None, None)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        index
            .describe_class("org.example.VersionOnly", None, None, false)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn flagged_jar_without_base_entry_uses_highest_versioned_entry() {
    let root = TempDir::new().unwrap();
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[
            MULTI_RELEASE_MANIFEST,
            (
                "META-INF/versions/11/org/example/Shape.class",
                &shape_variant(b"java/lang/Object", b"mid11"),
            ),
            (
                "META-INF/versions/17/org/example/Shape.class",
                &shape_variant(b"java/lang/Number", b"late7"),
            ),
            (
                "META-INF/versions/8/org/example/Old.class",
                &inspection_class("org/example/Old"),
            ),
        ],
    );
    let index = build_index(&root, 50, 64 * 1024);

    let described = index
        .describe_class("org.example.Shape", None, None, false)
        .unwrap();
    assert_eq!(
        described[0].super_class.as_deref(),
        Some("java.lang.Number")
    );
    assert_eq!(
        index
            .search_type_hierarchy("java.lang.Number", false, None, None)
            .unwrap()
            .len(),
        1
    );
    assert!(
        index
            .describe_class("org.example.Old", None, None, false)
            .unwrap()
            .is_empty()
    );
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

#[test]
fn scoped_index_contains_only_classpath_repository_and_reactor_outputs() {
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("pom.xml"),
        "<project><groupId>org.reactor</groupId><artifactId>parent</artifactId><version>3.0</version></project>",
    )
    .unwrap();
    let repository = project.path().join("repo");
    let selected = repository.join("org/libs/selected/1.0/selected-1.0.jar");
    let other_version = repository.join("org/libs/selected/2.0/selected-2.0.jar");
    let unrelated = repository.join("org/libs/unrelated/1.0/unrelated-1.0.jar");
    write_jar(&selected, &[("org/libs/Selected.class", b"x")]);
    write_jar(&other_version, &[("org/libs/Selected.class", b"x")]);
    write_jar(&unrelated, &[("org/libs/Unrelated.class", b"x")]);
    write_jar(
        &repository.join("org/libs/selected/1.0/selected-1.0-sources.jar"),
        &[(
            "org/libs/Selected.java",
            b"package org.libs; class Selected {}",
        )],
    );
    let module = project.path().join("core");
    write_module_pom(&module, "core", "3.0");
    let reactor_jar = module.join("target/core-3.0.jar");
    write_jar(&reactor_jar, &[("org/reactor/Core.class", b"x")]);
    write_jar(
        &module.join("target/core-3.0-sources.jar"),
        &[(
            "org/reactor/Core.java",
            b"package org.reactor; class Core {}",
        )],
    );
    // A custom finalName archive is still the module's output.
    let final_name = module.join("target/app.jar");
    write_jar(&final_name, &[("org/reactor/Renamed.class", b"x")]);
    // A compiled but unpackaged module contributes its class directory.
    let api = project.path().join("api");
    write_module_pom(&api, "api", "3.0");
    let api_classes = api.join("target/classes");
    write_class_directory(
        &api_classes,
        &[
            ("org/reactor/Api.class", b"x"),
            (
                "META-INF/services/org.reactor.Spi",
                b"org.reactor.ApiProvider\n",
            ),
        ],
    );
    let outside = TempDir::new().unwrap();
    let foreign = outside.path().join("foreign/foreign/1.0/foreign-1.0.jar");
    write_jar(&foreign, &[("org/foreign/Foreign.class", b"x")]);
    // A JAR in the project but outside every module build directory is not an output.
    let library = project.path().join("lib/system.jar");
    write_jar(&library, &[("org/system/System.class", b"x")]);

    let classpath = [
        selected,
        reactor_jar,
        final_name,
        api_classes,
        module.join("target/missing.jar"),
        library,
        foreign,
    ]
    .map(|path| path.canonicalize().unwrap_or(path));
    let repository = repository.canonicalize().unwrap();
    let scoped = build_reactor_index(
        Some(&repository),
        project.path(),
        &[".", "core", "api"],
        &classpath,
    );

    assert_eq!(
        unindexed_reasons(&scoped),
        vec![
            ("missing.jar".to_owned(), UnindexedReason::Missing),
            (
                "system.jar".to_owned(),
                UnindexedReason::OutsideRepositoryAndReactor
            ),
            (
                "foreign-1.0.jar".to_owned(),
                UnindexedReason::OutsideRepositoryAndReactor
            ),
        ]
    );
    let index = scoped.index;
    let stats = index.stats();
    assert_eq!((stats.jar_count, stats.source_jar_count), (4, 2));
    for (query, expected) in [
        ("Selected", 1),
        ("Core", 1),
        ("Renamed", 1),
        ("org.reactor.Api", 1),
        ("Unrelated", 0),
        ("Foreign", 0),
        ("org.system", 0),
    ] {
        assert_eq!(index.search_classes(query, None).len(), expected, "{query}");
    }
    assert_eq!(
        index.artifact_versions("selected", Some("org.libs"))["org.libs:selected"],
        vec!["1.0".to_owned()]
    );
    let core = index
        .search_jars("core", None)
        .into_iter()
        .find(|jar| jar.path == "core/target/core-3.0.jar")
        .expect("the reactor JAR is indexed under its module coordinate");
    assert_eq!(core.coordinate, "org.reactor:core:3.0");
    assert!(
        index.search_jars("core", None).iter().any(
            |jar| jar.path == "core/target/app.jar" && jar.coordinate == "org.reactor:core:3.0"
        )
    );
    assert_eq!(
        index
            .class_source("org.reactor.Core", None, None)
            .unwrap()
            .len(),
        1
    );

    let classes = index
        .search_jars("api", None)
        .into_iter()
        .find(|jar| jar.path == "api/target/classes")
        .expect("the class directory is indexed as a reactor output");
    assert_eq!(classes.coordinate, "org.reactor:api:3.0");
    let entry = index
        .jar_entry("api/target/classes", "org/reactor/Api.class")
        .unwrap();
    assert_eq!(entry[0].text.as_deref(), Some("x"));
    for escape in [
        "../pom.xml",
        "../../pom.xml",
        "/etc/passwd",
        "org/../../pom.xml",
    ] {
        assert!(
            index
                .jar_entry("api/target/classes", escape)
                .unwrap()
                .is_empty(),
            "{escape}"
        );
    }
    let providers = index
        .search_jar_content("ApiProvider", Some("api/target/classes"), None)
        .unwrap();
    assert_eq!(providers.results.len(), 1);
}

#[test]
fn reactor_coordinates_resolve_ci_friendly_versions_and_class_directories() {
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("pom.xml"),
        "<project><groupId>org.reactor</groupId><artifactId>parent</artifactId><version>${revision}</version><properties><revision>4.1</revision><suffix>-x</suffix></properties></project>",
    )
    .unwrap();
    let service = project.path().join("svc");
    write_module_pom(&service, "svc", "${revision}");
    let test_classes = service.join("target/test-classes");
    write_class_directory(&test_classes, &[("org/reactor/SvcTest.class", b"x")]);
    let unresolved = project.path().join("broken");
    write_module_pom(&unresolved, "broken", "${undefined}");
    let broken_jar = unresolved.join("target/broken.jar");
    write_jar(&broken_jar, &[("org/reactor/Broken.class", b"x")]);

    let scoped = build_reactor_index(
        None,
        project.path(),
        &[".", "svc", "broken"],
        &[test_classes.clone(), broken_jar.clone()],
    );
    assert_eq!(
        unindexed_reasons(&scoped),
        vec![(
            "broken.jar".to_owned(),
            UnindexedReason::UnresolvedReactorCoordinate
        )]
    );
    assert_eq!(
        scoped.index.search_jars("svc", None)[0].coordinate,
        "org.reactor:svc:4.1:tests"
    );

    // `.mvn/maven.config` user properties override POM properties, as on the command line.
    std::fs::create_dir_all(project.path().join(".mvn")).unwrap();
    std::fs::write(
        project.path().join(".mvn/maven.config"),
        "-B -Drevision=5.0${suffix}\n--define undefined=1\n",
    )
    .unwrap();
    let scoped = build_reactor_index(
        None,
        project.path(),
        &[".", "svc", "broken"],
        &[test_classes, broken_jar],
    );
    assert!(scoped.unindexed.is_empty());
    let mut coordinates = scoped
        .index
        .search_jars("org.reactor", None)
        .into_iter()
        .map(|jar| jar.coordinate)
        .collect::<Vec<_>>();
    coordinates.sort();
    assert_eq!(
        coordinates,
        ["org.reactor:broken:1", "org.reactor:svc:5.0-x:tests"]
    );
}

#[test]
fn scoped_index_without_a_repository_indexes_reactor_outputs_only() {
    let project = TempDir::new().unwrap();
    let module = project.path().join("api");
    write_module_pom(&module, "api", "1.5");
    let jar = module.join("target/api-1.5-tests.jar");
    write_jar(&jar, &[("org/reactor/ApiTest.class", b"x")]);

    let scoped = build_reactor_index(None, project.path(), &[".", "api"], &[jar]);

    assert!(scoped.unindexed.is_empty());
    assert_eq!(scoped.index.stats().jar_count, 1);
    assert_eq!(
        scoped.index.search_jars("api", None)[0].coordinate,
        "org.reactor:api:1.5:tests"
    );
}

#[test]
fn reactor_outputs_outside_the_root_and_of_pom_file_modules_are_indexed() {
    let workspace = TempDir::new().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    let root = workspace.join("app");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("pom.xml"),
        "<project><groupId>org.reactor</groupId><artifactId>app</artifactId><version>1</version></project>",
    )
    .unwrap();
    let shared = workspace.join("shared");
    write_module_pom(&shared, "shared", "2.0");
    let shared_classes = shared.join("target/classes");
    write_class_directory(&shared_classes, &[("org/reactor/Shared.class", b"x")]);
    // A module that names its POM file, which `pom.xml` of the same directory does not replace.
    let sub = root.join("sub");
    write_module_pom(&sub, "variant", "3.0");
    std::fs::rename(sub.join("pom.xml"), sub.join("pom-x.xml")).unwrap();
    let variant_jar = sub.join("target/variant-3.0.jar");
    write_jar(&variant_jar, &[("org/reactor/Variant.class", b"x")]);

    let modules = [root.clone(), shared.clone(), sub.join("pom-x.xml")];
    let scoped = MavenIndex::build_scoped(
        None,
        &ReactorLayout {
            root: &root,
            modules: &modules,
        },
        &[shared_classes.clone(), variant_jar],
        50,
        1024,
    )
    .unwrap();

    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    let jar = &scoped.index.search_jars("shared", None)[0];
    assert_eq!(jar.coordinate, "org.reactor:shared:2.0");
    assert_eq!(jar.path, "../shared/target/classes");
    assert_eq!(
        scoped.index.search_jars("variant", None)[0].coordinate,
        "org.reactor:variant:3.0"
    );
}

#[test]
fn estimated_index_bytes_grow_with_indexed_content() {
    let empty = TempDir::new().unwrap();
    let (_root, small) = fixture();
    let (many_root, _) = fixture();
    for number in 0..20 {
        write_jar(
            &many_root
                .path()
                .join(format!("org/example/lib{number}/1.0/lib{number}-1.0.jar")),
            &[("org/example/Extra.class", b"bytecode")],
        );
    }
    let many = build_index(&many_root, 50, 1024);

    let empty = build_index(&empty, 50, 1024).estimated_bytes();
    assert!(empty > 0);
    assert!(small.estimated_bytes() > empty);
    assert!(many.estimated_bytes() > small.estimated_bytes());
}

#[test]
fn cancelled_scoped_builds_stop_without_producing_an_index() {
    let repository = TempDir::new().unwrap();
    let jar = repository.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("org/example/Demo.class", b"not a class")]);
    let reactor_root = TempDir::new().unwrap();
    let reactor_root = reactor_root.path().canonicalize().unwrap();
    let build = || {
        MavenIndex::build_scoped(
            Some(repository.path()),
            &ReactorLayout {
                root: &reactor_root,
                modules: &[],
            },
            std::slice::from_ref(&jar),
            50,
            1024,
        )
    };

    let token = tokio_util::sync::CancellationToken::new();
    assert_eq!(
        crate::blocking::scope(&token, build)
            .unwrap()
            .index
            .stats()
            .jar_count,
        1,
        "an uncancelled job indexes the jar"
    );
    token.cancel();
    let error = crate::blocking::scope(&token, build).unwrap_err();
    assert!(error.is::<crate::blocking::Cancelled>(), "{error:#}");
}

#[test]
fn cancelled_searches_stop_at_their_entry_checkpoint() {
    let root = TempDir::new().unwrap();
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[
            ("config.properties", b"needle=1"),
            (
                "org/example/Demo.class",
                &inspection_class("org/example/Demo"),
            ),
        ],
    );
    write_jar(
        &root
            .path()
            .join("org/example/demo/1.0/demo-1.0-sources.jar"),
        &[("org/example/Demo.java", b"class Demo { /* needle */ }")],
    );
    let index = build_index(&root, 10, 1024);
    assert_eq!(
        index
            .search_jar_content("needle", None, None)
            .unwrap()
            .results
            .len(),
        1
    );
    assert_eq!(
        index
            .search_source("needle", false, false, None, 0, None)
            .unwrap()
            .results
            .len(),
        1
    );
    let members = || index.search_class_members("e", None, None);
    let hierarchy = || index.search_type_hierarchy("java.lang.Object", true, None, None);
    let references = || {
        index.search_class_references(
            "java.lang.Object",
            ReferenceDirection::Inbound,
            None,
            None,
            None,
            None,
            None,
        )
    };
    assert!(!members().unwrap().is_empty());
    assert!(!hierarchy().unwrap().is_empty());
    assert!(!references().unwrap().is_empty());

    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    crate::blocking::scope(&token, || {
        for error in [
            index.search_jar_content("needle", None, None).unwrap_err(),
            index
                .search_source("needle", false, false, None, 0, None)
                .unwrap_err(),
            members().unwrap_err(),
        ] {
            assert!(error.is::<crate::blocking::Cancelled>(), "{error:#}");
        }
        assert_eq!(hierarchy().unwrap_err(), crate::blocking::Cancelled);
        assert_eq!(references().unwrap_err(), crate::blocking::Cancelled);
    });
}

#[test]
fn cancelled_source_search_stops_while_collecting_its_candidates() {
    const CANCELLED_AT: usize = 10;
    let root = TempDir::new().unwrap();
    let names = (0..SCAN_CHECKPOINT_INTERVAL + 50)
        .map(|index| format!("org/example/F{index:04}.java"))
        .collect::<Vec<_>>();
    let sources = names
        .iter()
        .map(|name| (name.as_str(), b"// needle".as_slice()))
        .collect::<Vec<_>>();
    write_source_artifacts(&root, &[("first", &sources), ("second", &sources)]);
    let index = build_index(&root, 10, 1024);
    // Opening either sources JAR would now fail with another error than the cancellation.
    for artifact in ["first", "second"] {
        let path = format!("org/example/{artifact}/1.0/{artifact}-1.0-sources.jar");
        std::fs::write(root.path().join(path), b"corrupt after startup").unwrap();
    }

    let (visited, found) = cancel_at_unit(CANCELLED_AT, || {
        index.search_source("needle", false, false, None, 0, None)
    });

    let error = found.unwrap_err();
    assert!(error.is::<crate::blocking::Cancelled>(), "{error:#}");
    assert_eq!(visited, SCAN_CHECKPOINT_INTERVAL);
}

#[test]
fn type_hierarchy_reports_one_child_per_name_and_coordinate_without_letter_case() {
    let root = TempDir::new().unwrap();
    write_hierarchy_jar(
        &root,
        "cased",
        &[
            ("org/example/Child", "org/example/Base", &[]),
            ("org/example/child", "org/example/BASE", &[]),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);
    let found = index
        .search_type_hierarchy("org.example.Base", true, None, None)
        .unwrap();
    assert_eq!(
        found
            .iter()
            .map(|found| found.type_name.as_str())
            .collect::<Vec<_>>(),
        ["org.example.Child"]
    );
}

/// Two JARs that each hold more subclasses of `java.lang.Object` than one checkpoint interval.
fn many_classes_index() -> (TempDir, MavenIndex) {
    let root = TempDir::new().unwrap();
    for artifact in ["first", "second"] {
        let names = (0..SCAN_CHECKPOINT_INTERVAL + 50)
            .map(|class| format!("org/example/{artifact}/Generated{class:04}"))
            .collect::<Vec<_>>();
        let classes = names
            .iter()
            .map(|name| (name.as_str(), "java/lang/Object", &[][..]))
            .collect::<Vec<_>>();
        write_hierarchy_jar(&root, artifact, &classes);
    }
    let index = build_index(&root, 100, 64 * 1024);
    (root, index)
}

/// Runs `search` in a job that is cancelled when it visits its `unit`th unit and returns how
/// many units it visited in all, together with its result.
fn cancel_at_unit<T>(unit: usize, search: impl FnOnce() -> T) -> (usize, T) {
    let token = tokio_util::sync::CancellationToken::new();
    let before = scanned_units();
    CANCEL_AT_UNIT.with(|cancel| *cancel.borrow_mut() = Some((before + unit, token.clone())));
    let result = crate::blocking::scope(&token, search);
    CANCEL_AT_UNIT.with(|cancel| cancel.borrow_mut().take());
    (scanned_units() - before, result)
}

#[test]
fn running_searches_stop_within_one_checkpoint_interval_after_cancellation() {
    const CANCELLED_AT: usize = 10;
    let (_root, index) = many_classes_index();

    // Every class file that the member search reads is one interval.
    let (visited, members) = cancel_at_unit(CANCELLED_AT, || {
        index.search_class_members("missing", None, None)
    });
    assert!(members.unwrap_err().is::<crate::blocking::Cancelled>());
    assert_eq!(visited, CANCELLED_AT);

    let (visited, hierarchy) = cancel_at_unit(CANCELLED_AT, || {
        index.search_type_hierarchy(
            "java.lang.Object",
            true,
            Some("org.example:absent:1.0"),
            None,
        )
    });
    assert_eq!(hierarchy.unwrap_err(), crate::blocking::Cancelled);
    assert_eq!(visited, SCAN_CHECKPOINT_INTERVAL);

    let (visited, references) = cancel_at_unit(CANCELLED_AT, || {
        index.search_class_references(
            "java.lang.Object",
            ReferenceDirection::Inbound,
            None,
            None,
            None,
            None,
            None,
        )
    });
    assert_eq!(references.unwrap_err(), crate::blocking::Cancelled);
    assert_eq!(visited, SCAN_CHECKPOINT_INTERVAL);
}

#[test]
fn full_scan_searches_materialize_only_the_returned_results() {
    let (_root, index) = many_classes_index();
    let built = || SUMMARIES_BUILT.with(std::cell::Cell::get);

    let before = built();
    let references = index
        .search_class_references(
            "java.lang.Object",
            ReferenceDirection::Inbound,
            None,
            None,
            None,
            None,
            Some(3),
        )
        .unwrap();
    assert_eq!(built() - before, 3);
    assert_eq!(
        references
            .iter()
            .map(|found| found.source_class.as_str())
            .collect::<Vec<_>>(),
        [
            "org.example.first.Generated0000",
            "org.example.first.Generated0001",
            "org.example.first.Generated0002",
        ]
    );

    let before = built();
    let hierarchy = index
        .search_type_hierarchy("java.lang.Object", true, None, Some(3))
        .unwrap();
    assert_eq!((hierarchy.len(), built() - before), (3, 3));

    let root = TempDir::new().unwrap();
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &[(
            "org/example/Demo.class",
            &inspection_class("org/example/Demo"),
        )],
    );
    let index = build_index(&root, 100, 64 * 1024);
    assert!(index.search_class_members("e", None, None).unwrap().len() > 2);
    let before = built();
    let members = index.search_class_members("e", None, Some(2)).unwrap();
    assert_eq!((members.len(), built() - before), (2, 2));
    assert!(
        members
            .iter()
            .all(|found| found.jar.coordinate == "org.example:demo:1.0")
    );
}

/// Two JARs with `classes` inspection classes each. The coordinate of the second one sorts
/// first, so the member search finds the first results last.
fn many_members_index(classes: usize) -> (TempDir, MavenIndex) {
    let root = TempDir::new().unwrap();
    let generated = many_class_entries(classes);
    for artifact in ["demo", "demo-extra"] {
        write_jar(
            &root
                .path()
                .join(format!("org/example/{artifact}/1.0/{artifact}-1.0.jar")),
            &borrowed_entries(&generated),
        );
    }
    let index = build_index(&root, 10_000, 64 * 1024);
    (root, index)
}

#[test]
fn member_search_retains_no_more_candidates_than_the_limit() {
    const CLASSES: usize = 40;
    let (_root, index) = many_members_index(CLASSES);
    let all = index.search_class_members("e", None, None).unwrap();
    assert!(all.len() > 4 * CLASSES && all.len() < 10_000);
    assert_eq!(all, reference_member_matches(&index, "e"));
    assert_eq!(all[0].jar.artifact_id, "demo-extra");

    for limit in [1, 2, 7, 50] {
        MEMBER_CANDIDATES_PEAK.with(|peak| peak.set(0));
        let limited = index.search_class_members("e", None, Some(limit)).unwrap();
        assert_eq!(limited, all[..limit]);
        assert_eq!(MEMBER_CANDIDATES_PEAK.with(std::cell::Cell::get), limit);
    }
}

#[test]
fn member_search_cancelled_at_its_last_class_returns_no_result() {
    const CLASSES: usize = 40;
    let (_root, index) = many_members_index(CLASSES);
    let built = SUMMARIES_BUILT.with(std::cell::Cell::get);

    let (visited, members) = cancel_at_unit(2 * CLASSES, || {
        index.search_class_members("e", None, Some(3))
    });

    assert_eq!(visited, 2 * CLASSES);
    assert!(members.unwrap_err().is::<crate::blocking::Cancelled>());
    assert_eq!(MEMBER_CANDIDATES_PEAK.with(std::cell::Cell::get), 3);
    assert_eq!(SUMMARIES_BUILT.with(std::cell::Cell::get), built);
}

fn archive_opens() -> usize {
    ARCHIVE_OPENS.with(std::cell::Cell::get)
}

/// Appends every member match of `description`, in the order the member search scans them.
fn push_member_matches(
    description: &ClassDescription,
    query: &str,
    matches: &mut Vec<ClassMemberMatch>,
) {
    collect_member_matches(description, query, &mut |kind, name, signature| {
        matches.push(ClassMemberMatch {
            class_name: description.class_name.clone(),
            kind,
            name: name.to_owned(),
            signature: signature.to_owned(),
            jar: description.jar.clone(),
        });
    });
}

/// Member matches computed class by class, each class through its own archive open.
fn reference_member_matches(index: &MavenIndex, query: &str) -> Vec<ClassMemberMatch> {
    let mut matches = Vec::new();
    for jar in &index.jars {
        for class_name in &jar.classes {
            let description = read_class_description(
                jar,
                index.summary(jar),
                class_name,
                index.max_source_bytes,
                false,
            )
            .unwrap();
            push_member_matches(&description, query, &mut matches);
        }
    }
    matches.sort_by(|left, right| {
        (
            &left.jar.coordinate,
            &left.class_name,
            &left.kind,
            &left.name,
            &left.signature,
        )
            .cmp(&(
                &right.jar.coordinate,
                &right.class_name,
                &right.kind,
                &right.name,
                &right.signature,
            ))
    });
    matches
}

fn many_class_entries(count: usize) -> Vec<(String, Vec<u8>)> {
    (0..count)
        .map(|number| {
            let class_name = format!("org/example/Generated{number:03}");
            (format!("{class_name}.class"), inspection_class(&class_name))
        })
        .collect()
}

fn borrowed_entries(entries: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
    entries
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect()
}

#[test]
fn member_search_and_api_comparison_open_each_jar_once_with_unchanged_results() {
    const CLASSES: usize = 40;
    let root = TempDir::new().unwrap();
    let generated = many_class_entries(CLASSES);
    let mut entries = borrowed_entries(&generated);
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &entries,
    );
    let shape = shape_variant(b"java/lang/Number", b"late7");
    entries.push(MULTI_RELEASE_MANIFEST);
    entries.push(("org/example/Shape.class", &shape));
    entries.push(("META-INF/versions/17/org/example/Shape.class", &shape));
    write_jar(
        &root.path().join("org/example/demo/2.0/demo-2.0.jar"),
        &entries,
    );
    write_jar(
        &root.path().join("org/example/empty/1.0/empty-1.0.jar"),
        &[("config.txt", b"no classes")],
    );
    write_jar(
        &root
            .path()
            .join("org/example/demo/1.0/demo-1.0-sources.jar"),
        &[("org/example/Generated000.java", b"class Generated000 {}")],
    );
    let index = build_index(&root, 10_000, 64 * 1024);

    let before = archive_opens();
    let found = index
        .search_class_members("greet", None, Some(10_000))
        .unwrap();
    // One open per binary JAR that has classes, not one per class.
    assert_eq!(archive_opens() - before, 2);
    assert!(found.len() >= 2 * CLASSES);
    assert_eq!(found, reference_member_matches(&index, "greet"));
    assert!(found.windows(2).all(|pair| {
        (&pair[0].jar.coordinate, &pair[0].class_name)
            <= (&pair[1].jar.coordinate, &pair[1].class_name)
    }));

    let before = archive_opens();
    index
        .search_class_members("value", Some("org.example:demo:1.0"), Some(5))
        .unwrap();
    assert_eq!(archive_opens() - before, 1);
    assert_eq!(
        index
            .search_class_members("late7", None, None)
            .unwrap()
            .len(),
        2
    );

    let before = archive_opens();
    let diff = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "1.0",
        "2.0",
    )
    .unwrap();
    assert_eq!(archive_opens() - before, 2);
    assert_eq!(diff.added_classes, vec!["org.example.Shape"]);
    assert!(diff.removed_classes.is_empty());

    // Describing a class still opens only the archives that hold it.
    let before = archive_opens();
    index
        .describe_class("org.example.Generated007", None, None, false)
        .unwrap();
    assert_eq!(archive_opens() - before, 2);
}

#[test]
fn member_search_skips_bad_entries_and_keeps_reading_the_same_archive() {
    let root = TempDir::new().unwrap();
    let good = inspection_class("org/example/Good");
    let later = inspection_class("org/example/Later");
    let garbage = vec![0u8; 16];
    let oversized = vec![0u8; 4096];
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    let mut writer = ZipWriter::new(File::create(&jar).unwrap());
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in [
        ("org/example/Broken.class", garbage.as_slice()),
        ("org/example/Good.class", good.as_slice()),
        ("org/example/Huge.class", oversized.as_slice()),
        ("org/example/Later.class", later.as_slice()),
    ] {
        writer.start_file(name, stored).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
    // Flip one payload byte of `Good`: its CRC no longer matches, so reading it fails.
    let mut raw = std::fs::read(&jar).unwrap();
    let offset = raw
        .windows(good.len())
        .position(|window| window == good.as_slice())
        .unwrap();
    raw[offset + good.len() - 1] ^= 0xff;
    std::fs::write(&jar, raw).unwrap();
    let index = build_index(&root, 10_000, good.len() + 64);

    let before = archive_opens();
    let found = index.search_class_members("greet", None, None).unwrap();
    assert_eq!(archive_opens() - before, 1);
    let classes = found
        .iter()
        .map(|item| item.class_name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(classes, BTreeSet::from(["org.example.Later"]));
    assert_eq!(
        found,
        reference_member_matches_skipping_errors(&index, "greet")
    );

    let error = MavenIndex::compare_artifact_api_at(
        root.path(),
        good.len() + 64,
        "org.example",
        "demo",
        "1.0",
        "1.0",
    )
    .expect_err("an unreadable class must stay an error");
    assert!(
        error.to_string().contains("cannot parse classfile")
            || error.to_string().contains("MAX_SOURCE_BYTES")
            || error.to_string().contains("checksum"),
        "{error}"
    );
}

/// Like [`reference_member_matches`], but skips classes that cannot be read.
fn reference_member_matches_skipping_errors(
    index: &MavenIndex,
    query: &str,
) -> Vec<ClassMemberMatch> {
    let mut matches = Vec::new();
    for jar in &index.jars {
        for class_name in &jar.classes {
            if let Ok(description) = read_class_description(
                jar,
                index.summary(jar),
                class_name,
                index.max_source_bytes,
                false,
            ) {
                push_member_matches(&description, query, &mut matches);
            }
        }
    }
    matches.sort_by(|left, right| {
        (&left.class_name, &left.kind, &left.name).cmp(&(
            &right.class_name,
            &right.kind,
            &right.name,
        ))
    });
    matches
}

#[test]
fn unopenable_archive_is_skipped_by_member_search_and_fails_the_api_comparison() {
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Good");
    for version in ["1.0", "2.0"] {
        write_jar(
            &root
                .path()
                .join(format!("org/example/demo/{version}/demo-{version}.jar")),
            &[("org/example/Good.class", &class)],
        );
    }
    let index = build_index(&root, 100, 64 * 1024);
    std::fs::write(
        root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        b"not a zip anymore",
    )
    .unwrap();

    let found = index.search_class_members("greet", None, None).unwrap();
    assert_eq!(found.len(), 2);
    assert!(
        found
            .iter()
            .all(|item| item.jar.coordinate == "org.example:demo:2.0")
    );
    let error = MavenIndex::compare_artifact_api_at(
        root.path(),
        64 * 1024,
        "org.example",
        "demo",
        "1.0",
        "2.0",
    )
    .expect_err("an unopenable archive must stay an error");
    assert!(error.to_string().contains("invalid ZIP/JAR"), "{error:#}");
}

fn scanned_units() -> usize {
    SCANNED_UNITS.with(std::cell::Cell::get)
}

/// The descendant search as it was before the reverse index: every queue step rescans all
/// class facts of all JARs. It is the oracle for the output of the indexed search.
fn reference_type_hierarchy(
    index: &MavenIndex,
    type_name: &str,
    transitive: bool,
    jar_selector: Option<&str>,
    limit: Option<usize>,
) -> Vec<TypeHierarchyMatch> {
    let root = normalize_class_query(type_name);
    if root.is_empty() {
        return Vec::new();
    }
    let mut queue = VecDeque::from([(root.clone(), vec![root.clone()], 0usize)]);
    let mut visited_edges = BTreeSet::new();
    let mut matches = Vec::new();
    while let Some((parent, path, depth)) = queue.pop_front() {
        let mut edges = Vec::new();
        for (jar_index, jar) in index.jars.iter().enumerate() {
            for class in &jar.class_facts {
                for fact in class
                    .parents
                    .iter()
                    .filter(|fact| jar.fact_string(fact.parent).eq_ignore_ascii_case(&parent))
                {
                    edges.push((jar_index, class, fact));
                }
            }
        }
        edges.sort_by(
            |(left_jar, left_class, left), (right_jar, right_class, right)| {
                (
                    index.jars[*left_jar].fact_string(left_class.source_class),
                    &index.jars[*left_jar].relative_path,
                    left.relation,
                )
                    .cmp(&(
                        index.jars[*right_jar].fact_string(right_class.source_class),
                        &index.jars[*right_jar].relative_path,
                        right.relation,
                    ))
            },
        );
        for (jar_index, class, fact) in edges {
            let jar = &index.jars[jar_index];
            let child = jar.fact_string(class.source_class);
            let fact_parent = jar.fact_string(fact.parent);
            let edge_key = (
                child.to_lowercase(),
                fact_parent.to_lowercase(),
                jar.coordinate(),
            );
            if !visited_edges.insert(edge_key) || path.iter().any(|node| node == child) {
                continue;
            }
            let mut child_path = path.clone();
            child_path.push(child.to_owned());
            if jar_selector.is_none_or(|selector| matches_selector(jar, selector)) {
                matches.push(TypeHierarchyMatch {
                    type_name: child.to_owned(),
                    jar: index.summary(jar),
                    relation: fact.relation,
                    depth: depth + 1,
                    path: child_path.clone(),
                });
                if matches.len() == index.limit(limit) {
                    return matches;
                }
            }
            if transitive {
                queue.push_back((child.to_owned(), child_path, depth + 1));
            }
        }
        if !transitive {
            break;
        }
    }
    matches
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

/// Asserts that the indexed search equals the scanning oracle for direct and transitive modes
/// and a range of limits, and returns the transitive result.
fn assert_hierarchy_matches_reference(
    index: &MavenIndex,
    type_name: &str,
    jar_selector: Option<&str>,
) -> Vec<TypeHierarchyMatch> {
    for transitive in [false, true] {
        for limit in [None, Some(1), Some(2), Some(7)] {
            assert_eq!(
                index
                    .search_type_hierarchy(type_name, transitive, jar_selector, limit)
                    .unwrap(),
                reference_type_hierarchy(index, type_name, transitive, jar_selector, limit),
                "{type_name} transitive={transitive} limit={limit:?}"
            );
        }
    }
    index
        .search_type_hierarchy(type_name, true, jar_selector, None)
        .unwrap()
}

#[test]
fn indexed_hierarchy_search_matches_the_scan_on_a_wide_graph() {
    let root = TempDir::new().unwrap();
    let names = (0..60)
        .map(|child| format!("org/example/Wide{child:02}"))
        .collect::<Vec<_>>();
    // Interleave two JARs so that the order depends on the child name, then the JAR path.
    let (left, right): (Vec<_>, Vec<_>) = names.iter().enumerate().partition(|(i, _)| i % 3 == 0);
    for (artifact, part) in [("zeta", left), ("alpha", right)] {
        let classes = part
            .iter()
            .map(|(_, name)| (name.as_str(), "org/example/WideRoot", &[][..]))
            .collect::<Vec<_>>();
        write_hierarchy_jar(&root, artifact, &classes);
    }
    let index = build_index(&root, 100, 64 * 1024);

    let all = assert_hierarchy_matches_reference(&index, "org.example.WideRoot", None);
    assert_eq!(all.len(), 60);
    assert!(all.iter().all(|found| found.depth == 1));
    assert_eq!(all[0].type_name, "org.example.Wide00");
    assert_eq!(all[59].type_name, "org.example.Wide59");
    // The query case is echoed as the first path element only.
    let upper = assert_hierarchy_matches_reference(&index, "ORG/EXAMPLE/WIDEROOT", None);
    let type_names = |matches: &[TypeHierarchyMatch]| {
        matches
            .iter()
            .map(|found| found.type_name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(type_names(&upper), type_names(&all));
    let selected = assert_hierarchy_matches_reference(
        &index,
        "org.example.WideRoot",
        Some("org.example:zeta:1.0"),
    );
    assert_eq!(selected.len(), 20);
}

#[test]
fn indexed_hierarchy_search_matches_the_scan_on_a_deep_graph() {
    let root = TempDir::new().unwrap();
    let names = (0..80)
        .map(|level| format!("org/example/Deep{level:02}"))
        .collect::<Vec<_>>();
    let classes = names
        .iter()
        .enumerate()
        .map(|(level, name)| {
            let parent = if level == 0 {
                "org/example/DeepRoot"
            } else {
                names[level - 1].as_str()
            };
            (name.as_str(), parent, &[][..])
        })
        .collect::<Vec<_>>();
    write_hierarchy_jar(&root, "deep", &classes);
    let index = build_index(&root, 100, 64 * 1024);

    let all = assert_hierarchy_matches_reference(&index, "org.example.DeepRoot", None);
    assert_eq!(all.len(), 80);
    let last = &all[79];
    assert_eq!(last.depth, 80);
    assert_eq!(last.path.len(), 81);
    assert_eq!(last.path[0], "org.example.DeepRoot");
    assert_eq!(last.path[80], "org.example.Deep79");
    let direct = index
        .search_type_hierarchy("org.example.DeepRoot", false, None, None)
        .unwrap();
    assert_eq!(direct.len(), 1);
    // The result limit still applies to a transitive walk.
    let limited = index
        .search_type_hierarchy("org.example.DeepRoot", true, None, Some(5))
        .unwrap();
    assert_eq!(limited, all[..5]);
}

#[test]
fn indexed_hierarchy_search_matches_the_scan_on_a_diamond_graph() {
    let root = TempDir::new().unwrap();
    write_hierarchy_jar(
        &root,
        "diamond",
        &[
            ("org/example/Left", "java/lang/Object", &["org/example/Top"]),
            (
                "org/example/Right",
                "java/lang/Object",
                &["org/example/Top"],
            ),
            (
                "org/example/Bottom",
                "org/example/Left",
                &["org/example/Right"],
            ),
            ("org/example/Leaf", "org/example/Bottom", &[]),
        ],
    );
    let index = build_index(&root, 100, 64 * 1024);

    let all = assert_hierarchy_matches_reference(&index, "org.example.Top", None);
    let found = all
        .iter()
        .map(|found| (found.type_name.as_str(), found.depth, found.path.join(">")))
        .collect::<Vec<_>>();
    // Bottom is reached through both of its parents (two distinct edges); the edge below it
    // is followed once, so Leaf is not duplicated.
    assert_eq!(
        found,
        vec![
            (
                "org.example.Left",
                1,
                "org.example.Top>org.example.Left".to_owned()
            ),
            (
                "org.example.Right",
                1,
                "org.example.Top>org.example.Right".to_owned()
            ),
            (
                "org.example.Bottom",
                2,
                "org.example.Top>org.example.Left>org.example.Bottom".to_owned()
            ),
            (
                "org.example.Bottom",
                2,
                "org.example.Top>org.example.Right>org.example.Bottom".to_owned()
            ),
            (
                "org.example.Leaf",
                3,
                "org.example.Top>org.example.Left>org.example.Bottom>org.example.Leaf".to_owned()
            ),
        ]
    );
}

#[test]
fn indexed_hierarchy_search_terminates_on_cyclic_graphs() {
    let root = TempDir::new().unwrap();
    write_hierarchy_jar(
        &root,
        "cycle",
        &[
            ("org/example/CycleA", "org/example/CycleC", &[]),
            ("org/example/CycleB", "org/example/CycleA", &[]),
            (
                "org/example/CycleC",
                "org/example/CycleB",
                &["org/example/CycleC"],
            ),
            ("org/example/Tail", "org/example/CycleB", &[]),
        ],
    );
    let index = build_index(&root, 100, 64 * 1024);

    let from_cycle = assert_hierarchy_matches_reference(&index, "org.example.CycleA", None);
    let names = from_cycle
        .iter()
        .map(|found| found.type_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "org.example.CycleB",
            "org.example.CycleC",
            "org.example.Tail"
        ]
    );
    // Every path is free of repeated types, including the self-implementing class.
    for found in &from_cycle {
        let unique = found.path.iter().collect::<BTreeSet<_>>();
        assert_eq!(unique.len(), found.path.len(), "{:?}", found.path);
    }
    assert_hierarchy_matches_reference(&index, "org.example.Tail", None);
}

#[test]
fn hierarchy_search_visits_only_reachable_edges_instead_of_rescanning_facts() {
    const CHAIN: usize = 50;
    const UNRELATED: usize = 400;
    let root = TempDir::new().unwrap();
    let chain = (0..CHAIN)
        .map(|level| format!("org/example/Chain{level:02}"))
        .collect::<Vec<_>>();
    let unrelated = (0..UNRELATED)
        .map(|class| format!("org/example/Other{class:03}"))
        .collect::<Vec<_>>();
    let classes = chain
        .iter()
        .enumerate()
        .map(|(level, name)| {
            let parent = if level == 0 {
                "org/example/ChainRoot"
            } else {
                chain[level - 1].as_str()
            };
            (name.as_str(), parent, &[][..])
        })
        .chain(
            unrelated
                .iter()
                .map(|name| (name.as_str(), "org/example/OtherRoot", &[][..])),
        )
        .collect::<Vec<_>>();
    write_hierarchy_jar(&root, "scan", &classes);
    let index = build_index(&root, 1000, 64 * 1024);
    let total_facts = index
        .jars
        .iter()
        .flat_map(|jar| &jar.class_facts)
        .map(|class| class.parents.len())
        .sum::<usize>();
    assert_eq!(total_facts, CHAIN + UNRELATED);

    let before = scanned_units();
    let found = index
        .search_type_hierarchy("org.example.ChainRoot", true, None, None)
        .unwrap();
    let examined = scanned_units() - before;

    assert_eq!(found.len(), CHAIN);
    // One examination per reachable edge. The scanning search read `total_facts` facts for each
    // of the CHAIN + 1 queue steps, which is more than 20000 here.
    assert_eq!(examined, CHAIN);
    assert!(examined * 100 < total_facts * (CHAIN + 1));

    let before = scanned_units();
    assert!(
        index
            .search_type_hierarchy("org.example.Missing", true, None, None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(scanned_units(), before);
}

#[test]
fn index_size_estimate_includes_the_reverse_hierarchy_index() {
    let root = TempDir::new().unwrap();
    write_hierarchy_jar(
        &root,
        "sized",
        &[
            ("org/example/SizedA", "org/example/SizedBase", &[]),
            (
                "org/example/SizedB",
                "org/example/SizedBase",
                &["org/example/SizedIface"],
            ),
        ],
    );
    let mut index = build_index(&root, 10, 64 * 1024);
    let edge_count = index
        .children_by_parent
        .values()
        .map(Vec::len)
        .sum::<usize>();
    // Two superclass edges and one interface edge.
    assert_eq!(edge_count, 3);
    let with_index = index.estimated_bytes();

    index.children_by_parent.clear();
    let without_index = index.estimated_bytes();

    let minimum = edge_count * std::mem::size_of::<HierarchyEdge>();
    assert!(
        with_index >= without_index + minimum as u64,
        "{with_index} vs {without_index} + {minimum}"
    );
}

/// Compares the scanning search with the indexed one on a wide and deep graph. Run with
/// `cargo test --lib --locked --release measure_indexed -- --ignored --nocapture`; it is
/// ignored in normal runs because the scanning oracle takes seconds on this fixture.
#[test]
#[ignore = "measurement; run explicitly with --ignored"]
fn measure_indexed_versus_scanning_hierarchy_search() {
    const ROOTS: usize = 40;
    const DEPTH: usize = 40;
    const WIDTH: usize = 25;
    const REPETITIONS: u32 = 5;
    let root = TempDir::new().unwrap();
    let mut names = Vec::new();
    for tree in 0..ROOTS {
        for level in 0..DEPTH {
            for leaf in 0..WIDTH {
                names.push((
                    tree,
                    level,
                    format!("org/example/T{tree:02}L{level:02}N{leaf:02}"),
                ));
            }
        }
    }
    let classes = names
        .iter()
        .map(|(tree, level, name)| {
            let parent = if *level == 0 {
                format!("org/example/T{tree:02}Root")
            } else {
                format!("org/example/T{tree:02}L{:02}N00", level - 1)
            };
            (name.clone(), parent)
        })
        .collect::<Vec<_>>();
    let classes = classes
        .iter()
        .map(|(name, parent)| (name.as_str(), parent.as_str(), &[][..]))
        .collect::<Vec<_>>();
    write_hierarchy_jar(&root, "measure", &classes);
    let mut index = build_index(&root, 100_000, 64 * 1024);
    let with_index_bytes = index.estimated_bytes();
    let held = std::mem::take(&mut index.children_by_parent);
    let without_index_bytes = index.estimated_bytes();
    index.children_by_parent = held;

    let time = |search: &dyn Fn() -> Vec<TypeHierarchyMatch>| {
        let started = std::time::Instant::now();
        let mut found = Vec::new();
        for _ in 0..REPETITIONS {
            found = search();
        }
        (started.elapsed() / REPETITIONS, found)
    };
    let (scan_time, scanned) = time(&|| {
        reference_type_hierarchy(&index, "org.example.T00Root", true, None, Some(100_000))
    });
    let (indexed_time, indexed) = time(&|| {
        index
            .search_type_hierarchy("org.example.T00Root", true, None, Some(100_000))
            .unwrap()
    });

    assert_eq!(indexed, scanned);
    assert_eq!(indexed.len(), DEPTH * WIDTH);
    eprintln!(
        "MEASUREMENT hierarchy_search facts={} tree_matches={} repetitions={REPETITIONS} \
         scan_ms={} indexed_ms={} estimated_bytes_before={without_index_bytes} \
         estimated_bytes_after={with_index_bytes}",
        names.len(),
        indexed.len(),
        scan_time.as_millis(),
        indexed_time.as_millis(),
    );
}

fn file_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

fn single_source(index: &MavenIndex, class_name: &str) -> (String, String) {
    let sources = index.class_source(class_name, None, None).unwrap();
    assert_eq!(sources.len(), 1, "{class_name}");
    (
        sources[0].source_jar.coordinate.clone(),
        sources[0].source.clone(),
    )
}

#[test]
fn source_jar_candidates_follow_the_maven_classifier_conventions() {
    let base = Path::new("/repo/org/example/demo/1.0");
    for (file_name, classifier, expected) in [
        ("demo-1.0.jar", None, vec!["demo-1.0-sources.jar"]),
        (
            "demo-1.0-jakarta.jar",
            Some("jakarta"),
            vec!["demo-1.0-jakarta-sources.jar", "demo-1.0-sources.jar"],
        ),
        (
            "demo-1.0-native.jar",
            Some("native"),
            vec!["demo-1.0-native-sources.jar", "demo-1.0-sources.jar"],
        ),
        (
            "demo-1.0-tests.jar",
            Some("tests"),
            vec!["demo-1.0-test-sources.jar"],
        ),
        // A custom `finalName` keeps its own name as the base.
        ("app.jar", None, vec!["app-sources.jar"]),
        ("app-tests.jar", Some("tests"), vec!["app-test-sources.jar"]),
        ("demo-1.0-sources.jar", Some("sources"), vec![]),
        ("demo-1.0-test-sources.jar", Some("test-sources"), vec![]),
        (
            "demo-1.0-jakarta-sources.jar",
            Some("jakarta-sources"),
            vec![],
        ),
        ("test-classes", Some("tests"), vec![]),
    ] {
        assert_eq!(
            file_names(&source_jar_candidates(&base.join(file_name), classifier)),
            expected,
            "{file_name}"
        );
    }
}

#[test]
fn sources_classifiers_document_their_binary_classifier() {
    for (classifier, expected) in [
        (None, None),
        (Some("tests"), None),
        (Some("jakarta"), None),
        (Some("sources"), Some(None)),
        (Some("test-sources"), Some(Some("tests"))),
        (Some("jakarta-sources"), Some(Some("jakarta"))),
        (Some("-sources"), None),
    ] {
        assert_eq!(
            documented_classifier(classifier),
            expected,
            "{classifier:?}"
        );
    }
}

#[test]
fn scoped_classifier_artifacts_read_the_sources_jar_maven_publishes() {
    let repository = TempDir::new().unwrap();
    let repository_root = repository.path().canonicalize().unwrap();
    let base = repository_root.join("org/example/demo/1.0");
    let jakarta = base.join("demo-1.0-jakarta.jar");
    let tests = base.join("demo-1.0-tests.jar");
    write_jar(&jakarta, &[("org/example/Jakarta.class", b"x")]);
    write_jar(&tests, &[("org/example/FooTest.class", b"x")]);
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Jakarta.java", b"// plain"),
            ("org/example/FooTest.java", b"// not a test source"),
        ],
    );
    write_jar(
        &base.join("demo-1.0-test-sources.jar"),
        &[("org/example/FooTest.java", b"// test source")],
    );
    write_jar(
        &base.join("demo-1.0-tests-sources.jar"),
        &[("org/example/FooTest.java", b"// wrong convention")],
    );
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("pom.xml"), "<project/>").unwrap();

    let scoped = build_reactor_index(
        Some(&repository_root),
        project.path(),
        &["."],
        &[jakarta, tests],
    );

    assert!(scoped.unindexed.is_empty());
    let index = scoped.index;
    let stats = index.stats();
    assert_eq!((stats.jar_count, stats.source_jar_count), (2, 2));
    assert_eq!(
        single_source(&index, "org.example.Jakarta"),
        (
            "org.example:demo:1.0:sources".to_owned(),
            "// plain".to_owned()
        )
    );
    assert_eq!(
        single_source(&index, "org.example.FooTest"),
        (
            "org.example:demo:1.0:test-sources".to_owned(),
            "// test source".to_owned()
        )
    );
}

#[test]
fn scoped_classifier_artifacts_prefer_a_classifier_specific_sources_jar() {
    let repository = TempDir::new().unwrap();
    let repository_root = repository.path().canonicalize().unwrap();
    let base = repository_root.join("org/example/demo/1.0");
    let native = base.join("demo-1.0-native.jar");
    write_jar(&native, &[("org/example/Native.class", b"x")]);
    write_jar(
        &base.join("demo-1.0-native-sources.jar"),
        &[("org/example/Native.java", b"// native")],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[("org/example/Native.java", b"// plain")],
    );
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("pom.xml"), "<project/>").unwrap();

    let scoped = build_reactor_index(
        Some(&repository_root),
        project.path(),
        &["."],
        std::slice::from_ref(&native),
    );

    let index = scoped.index;
    assert_eq!(index.stats().source_jar_count, 1);
    assert_eq!(
        single_source(&index, "org.example.Native"),
        (
            "org.example:demo:1.0:native-sources".to_owned(),
            "// native".to_owned()
        )
    );
    let reactor_root = project.path().canonicalize().unwrap();
    let stamped = source_jar_stamp_paths(
        Some(&repository_root),
        &ReactorLayout {
            root: &reactor_root,
            modules: std::slice::from_ref(&reactor_root),
        },
        &native,
    );
    assert_eq!(
        file_names(&stamped),
        vec!["demo-1.0-native-sources.jar", "demo-1.0-sources.jar"]
    );
    assert!(
        source_jar_stamp_paths(
            Some(&repository_root),
            &ReactorLayout {
                root: &reactor_root,
                modules: &[],
            },
            &base.join("demo-1.0-missing.jar"),
        )
        .is_empty()
    );
}

#[test]
fn repository_index_pairs_each_classifier_with_its_sources_jar() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Main.class", b"x")],
    );
    write_jar(
        &base.join("demo-1.0-jakarta.jar"),
        &[("org/example/Jakarta.class", b"x")],
    );
    write_jar(
        &base.join("demo-1.0-native.jar"),
        &[("org/example/Native.class", b"x")],
    );
    write_jar(
        &base.join("demo-1.0-tests.jar"),
        &[("org/example/FooTest.class", b"x")],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Main.java", b"// main"),
            ("org/example/Jakarta.java", b"// plain jakarta"),
            ("org/example/Native.java", b"// plain native"),
        ],
    );
    write_jar(
        &base.join("demo-1.0-jakarta-sources.jar"),
        &[("org/example/Jakarta.java", b"// jakarta")],
    );
    write_jar(
        &base.join("demo-1.0-test-sources.jar"),
        &[("org/example/FooTest.java", b"// test")],
    );

    let index = build_index(&root, 10, 1024);

    let stats = index.stats();
    assert_eq!((stats.jar_count, stats.source_jar_count), (4, 3));
    assert_eq!(stats.class_count, 4);
    for (class_name, coordinate, source) in [
        (
            "org.example.Main",
            "org.example:demo:1.0:sources",
            "// main",
        ),
        (
            "org.example.Jakarta",
            "org.example:demo:1.0:jakarta-sources",
            "// jakarta",
        ),
        (
            "org.example.Native",
            "org.example:demo:1.0:sources",
            "// plain native",
        ),
        (
            "org.example.FooTest",
            "org.example:demo:1.0:test-sources",
            "// test",
        ),
    ] {
        assert_eq!(
            single_source(&index, class_name),
            (coordinate.to_owned(), source.to_owned())
        );
    }
}

#[test]
fn reactor_test_jars_read_the_module_test_sources_jar() {
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("pom.xml"),
        "<project><groupId>org.reactor</groupId><artifactId>parent</artifactId><version>3.0</version></project>",
    )
    .unwrap();
    let module = project.path().join("core");
    write_module_pom(&module, "core", "3.0");
    let tests = module.join("target/core-3.0-tests.jar");
    write_jar(&tests, &[("org/reactor/CoreTest.class", b"x")]);
    write_jar(
        &module.join("target/core-3.0-test-sources.jar"),
        &[("org/reactor/CoreTest.java", b"// reactor test")],
    );

    let scoped = build_reactor_index(
        None,
        project.path(),
        &[".", "core"],
        &[tests.canonicalize().unwrap()],
    );

    assert!(scoped.unindexed.is_empty());
    assert_eq!(
        single_source(&scoped.index, "org.reactor.CoreTest"),
        (
            "org.reactor:core:3.0:test-sources".to_owned(),
            "// reactor test".to_owned()
        )
    );
}

fn searched_source_jars(index: &MavenIndex, selector: &str) -> Vec<String> {
    let mut coordinates: Vec<String> = index
        .search_source("needle", false, false, Some(selector), 0, None)
        .unwrap()
        .results
        .into_iter()
        .map(|found| found.source_jar.coordinate)
        .collect();
    coordinates.sort();
    coordinates.dedup();
    coordinates
}

#[test]
fn source_search_filtered_to_a_binary_searches_only_its_sources_jar() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    for (file_name, class_entry) in [
        ("demo-1.0.jar", "org/example/Main.class"),
        ("demo-1.0-tests.jar", "org/example/FooTest.class"),
        ("demo-1.0-jakarta.jar", "org/example/Jakarta.class"),
    ] {
        write_jar(&base.join(file_name), &[(class_entry, b"x")]);
    }
    for (file_name, source_entry) in [
        ("demo-1.0-sources.jar", "org/example/Main.java"),
        ("demo-1.0-test-sources.jar", "org/example/FooTest.java"),
        ("demo-1.0-jakarta-sources.jar", "org/example/Jakarta.java"),
    ] {
        write_jar(&base.join(file_name), &[(source_entry, b"// needle")]);
    }

    let index = build_index(&root, 10, 1024);

    for (selector, expected) in [
        ("demo-1.0.jar", "org.example:demo:1.0:sources"),
        ("org.example:demo:1.0", "org.example:demo:1.0:sources"),
        ("demo-1.0-tests.jar", "org.example:demo:1.0:test-sources"),
        (
            "org.example:demo:1.0:tests",
            "org.example:demo:1.0:test-sources",
        ),
        (
            "demo-1.0-jakarta.jar",
            "org.example:demo:1.0:jakarta-sources",
        ),
        (
            "demo-1.0-test-sources.jar",
            "org.example:demo:1.0:test-sources",
        ),
        (
            "org.example:demo:1.0:jakarta-sources",
            "org.example:demo:1.0:jakarta-sources",
        ),
    ] {
        assert_eq!(
            searched_source_jars(&index, selector),
            vec![expected.to_owned()],
            "{selector}"
        );
    }
}

#[test]
fn a_tests_binary_without_test_sources_has_no_sources_jar() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Main.class", b"x")],
    );
    write_jar(
        &base.join("demo-1.0-tests.jar"),
        &[("org/example/FooTest.class", b"x")],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Main.java", b"// needle main"),
            ("org/example/FooTest.java", b"// needle unrelated"),
        ],
    );

    let index = build_index(&root, 10, 1024);

    assert!(
        index
            .class_source("org.example.FooTest", None, None)
            .unwrap()
            .is_empty()
    );
    assert!(searched_source_jars(&index, "demo-1.0-tests.jar").is_empty());
    assert_eq!(
        searched_source_jars(&index, "demo-1.0.jar"),
        vec!["org.example:demo:1.0:sources".to_owned()]
    );
}

fn repository_layout_jars(root: &Path) -> Vec<PathBuf> {
    let jars = [
        root.join("org/example/demo/1.0/demo-1.0.jar"),
        root.join("com/acme/lib/2.0/lib-2.0.jar"),
    ];
    for jar in &jars {
        write_jar(jar, &[("org/example/Main.class", b"x")]);
    }
    jars.to_vec()
}

fn project_with_pom() -> TempDir {
    let project = TempDir::new().unwrap();
    write_module_pom(project.path(), "parent", "3.0");
    project
}

fn index_derived_repository(project: &TempDir, classpath: &[PathBuf]) -> (PathBuf, ScopedIndex) {
    let project_root = project.path().canonicalize().unwrap();
    let root = repository_root::derive_repository_root(classpath, &project_root, None)
        .unwrap()
        .expect("a repository root");
    let scoped = build_reactor_index(Some(&root), project.path(), &["."], classpath);
    (root, scoped)
}

fn indexed_artifacts(scoped: &ScopedIndex) -> BTreeSet<(String, String, String)> {
    scoped
        .index
        .artifacts
        .iter()
        .flat_map(|((group, artifact), versions)| {
            versions
                .iter()
                .map(move |version| (group.clone(), artifact.clone(), version.clone()))
        })
        .collect()
}

fn expected_layout_artifacts() -> BTreeSet<(String, String, String)> {
    [("org.example", "demo", "1.0"), ("com.acme", "lib", "2.0")]
        .map(|(group, artifact, version)| {
            (group.to_owned(), artifact.to_owned(), version.to_owned())
        })
        .into()
}

#[test]
fn symlinked_repository_root_indexes_with_the_coordinates_of_the_real_layout() {
    use std::os::unix::fs::symlink;

    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let real = storage.path().join("store");
    repository_layout_jars(&real);
    // `~/.m2/repository -> store`, and a link whose own name says nothing.
    for link in ["home/.m2/repository", "home/.m2/link"] {
        let link = storage.path().join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&real, &link).unwrap();
        let classpath = repository_layout_jars(&link);

        let (root, scoped) = index_derived_repository(&project, &classpath);

        assert_eq!(root, real.canonicalize().unwrap());
        assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
        assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
    }
}

#[test]
fn symlinked_parent_of_the_repository_root_indexes_without_unindexed_entries() {
    use std::os::unix::fs::symlink;

    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    repository_layout_jars(&storage.path().join("real/m2/repository"));
    symlink(storage.path().join("real"), storage.path().join("link")).unwrap();
    let classpath = repository_layout_jars(&storage.path().join("link/m2/repository"));

    let (_, scoped) = index_derived_repository(&project, &classpath);

    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

#[test]
fn repository_root_not_named_repository_is_indexed() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let classpath = repository_layout_jars(&storage.path().join("m2repo"));

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, storage.path().join("m2repo").canonicalize().unwrap());
    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

#[test]
fn repository_directory_above_the_root_does_not_change_group_ids() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let real = storage.path().join("data/repository/m2/repository");
    let classpath = repository_layout_jars(&real);

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, real.canonicalize().unwrap());
    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

fn repository_group_segment_jar(root: &Path) -> PathBuf {
    let jar = root.join("org/foo/repository/bar/art/1.0/art-1.0.jar");
    write_jar(&jar, &[("org/foo/repository/bar/A.class", b"x")]);
    jar
}

#[test]
fn a_group_segment_named_repository_does_not_move_the_root() {
    let storage = TempDir::new().unwrap();
    for name in ["m2/repository", "m2/m2repo"] {
        let project = project_with_pom();
        let real = storage.path().join(name);
        let mut classpath = repository_layout_jars(&real);
        classpath.push(repository_group_segment_jar(&real));

        let (root, scoped) = index_derived_repository(&project, &classpath);

        assert_eq!(root, real.canonicalize().unwrap(), "{name}");
        assert!(
            scoped.unindexed.is_empty(),
            "{name}: {:?}",
            scoped.unindexed
        );
        let mut expected = expected_layout_artifacts();
        expected.insert((
            "org.foo.repository.bar".to_owned(),
            "art".to_owned(),
            "1.0".to_owned(),
        ));
        assert_eq!(indexed_artifacts(&scoped), expected, "{name}");
    }
}

#[test]
fn entries_reported_through_a_link_and_through_the_real_path_share_one_root() {
    use std::os::unix::fs::symlink;

    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let real = storage.path().join("store/m2repo");
    let mut classpath = repository_layout_jars(&real);
    symlink(storage.path().join("store"), storage.path().join("links")).unwrap();
    let aliased = storage
        .path()
        .join("links/m2repo/org/example/demo/1.0/demo-1.0.jar");
    classpath[0] = aliased;

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, real.canonicalize().unwrap());
    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

#[test]
fn repository_named_directory_above_the_project_is_not_the_root() {
    let storage = TempDir::new().unwrap();
    let project = storage.path().join("repository/project");
    write_module_pom(&project, "parent", "3.0");
    let reactor_output = project.join("target/classes");
    write_class_directory(&reactor_output, &[("org/example/A.class", b"x")]);
    let project = project.canonicalize().unwrap();

    let root =
        repository_root::derive_repository_root(&[project.join("target/classes")], &project, None)
            .unwrap();

    assert_eq!(root, None);
}

#[test]
fn configured_repository_wins_when_an_entry_lies_below_it() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let configured = storage.path().join("configured");
    let classpath = repository_layout_jars(&configured);
    let project_root = project.path().canonicalize().unwrap();

    let root =
        repository_root::derive_repository_root(&classpath, &project_root, Some(&configured))
            .unwrap();

    assert_eq!(root, Some(configured.canonicalize().unwrap()));
}

#[test]
fn files_outside_the_repository_layout_do_not_move_the_derived_root() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let mut classpath = repository_layout_jars(&storage.path().join("m2repo"));
    let system = storage.path().join("opt/lib/system.jar");
    write_jar(&system, &[("x", b"")]);
    classpath.push(system);

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, storage.path().join("m2repo").canonicalize().unwrap());
    assert_eq!(
        unindexed_reasons(&scoped),
        vec![(
            "system.jar".to_owned(),
            UnindexedReason::OutsideRepositoryAndReactor
        )]
    );
}

#[test]
fn classpath_mixing_two_local_repositories_names_the_second_root() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let first = storage.path().join("one/repository");
    let second = storage.path().join("two/repository");
    let classpath = [
        repository_layout_jars(&first).remove(0),
        repository_layout_jars(&second).remove(0),
    ];
    let project_root = project.path().canonicalize().unwrap();

    let error = repository_root::derive_repository_root(&classpath, &project_root, None)
        .expect_err("two repositories cannot share one root");

    assert_eq!(error.first, first.canonicalize().unwrap());
    assert_eq!(error.second, second.canonicalize().unwrap());
    assert!(
        error
            .to_string()
            .contains(&second.canonicalize().unwrap().display().to_string())
    );
}

#[test]
fn canonicalize_lenient_resolves_links_above_a_missing_file() {
    use std::os::unix::fs::symlink;

    let storage = TempDir::new().unwrap();
    std::fs::create_dir(storage.path().join("real")).unwrap();
    symlink(storage.path().join("real"), storage.path().join("link")).unwrap();

    assert_eq!(
        repository_root::canonicalize_lenient(&storage.path().join("link/missing/file.jar")),
        storage
            .path()
            .canonicalize()
            .unwrap()
            .join("real/missing/file.jar")
    );
    assert_eq!(
        repository_root::canonicalize_lenient(Path::new("relative/missing")),
        PathBuf::from("relative/missing")
    );
}

#[test]
fn unreadable_class_files_are_counted_as_skipped_and_the_rest_stay_indexed() {
    let root = TempDir::new().unwrap();
    let good = hierarchy_class("org/example/Good", "org/example/Base", &[]);
    let truncated = hierarchy_class("org/example/Cut", "org/example/Base", &[]);
    let flipped = hierarchy_class("org/example/Flipped", "org/example/Base", &[]);
    let oversized = vec![0u8; 4096];
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    let mut writer = ZipWriter::new(File::create(&jar).unwrap());
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in [
        ("org/example/Cut.class", &truncated[..truncated.len() / 2]),
        ("org/example/Flipped.class", flipped.as_slice()),
        ("org/example/Garbage.class", &[0u8; 16][..]),
        ("org/example/Good.class", good.as_slice()),
        ("org/example/Huge.class", oversized.as_slice()),
    ] {
        writer.start_file(name, stored).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
    // Flip one payload byte of `Flipped`: its CRC no longer matches, so reading it fails.
    let mut raw = std::fs::read(&jar).unwrap();
    let offset = raw
        .windows(flipped.len())
        .position(|window| window == flipped.as_slice())
        .unwrap();
    raw[offset + flipped.len() - 1] ^= 0xff;
    std::fs::write(&jar, raw).unwrap();
    // A sources JAR has no classfile facts, so nothing in it counts.
    write_jar(
        &jar.with_file_name("demo-1.0-sources.jar"),
        &[("org/example/Garbage.class", b"x")],
    );

    let index = build_index(&root, 10, 2048);

    assert_eq!(index.stats().skipped_classes, 4);
    assert_eq!(index.stats().skipped_oversized_classes, 1);
    assert_eq!(index.stats().class_count, 5);
    let children = index
        .search_type_hierarchy("org.example.Base", false, None, None)
        .unwrap()
        .into_iter()
        .map(|found| found.type_name)
        .collect::<Vec<_>>();
    assert_eq!(children, ["org.example.Good"]);
}

#[test]
fn every_checked_in_corpus_class_file_parses_into_facts() {
    let jars = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/classfiles/jars");
    for (file, classes) in [
        ("corpus-java8.jar", 17),
        ("corpus-java17.jar", 21),
        ("corpus-java21.jar", 22),
        ("corpus-java25.jar", 22),
        ("corpus-kotlin.jar", 5),
        ("corpus-api-v1.jar", 10),
        ("corpus-api-v2.jar", 11),
    ] {
        let root = TempDir::new().unwrap();
        let jar = root.path().join("org/corpus/corpus/1.0/corpus-1.0.jar");
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::copy(jars.join(file), &jar).unwrap();

        let index = build_index(&root, 100, 65_536);

        assert_eq!(index.stats().skipped_classes, 0, "{file}");
        let record = &index.jars[0];
        assert_eq!(record.classes.len(), classes, "{file}");
        let with_facts = record
            .class_facts
            .iter()
            .map(|facts| record.fact_string(facts.source_class))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            with_facts,
            record.classes.iter().map(String::as_str).collect(),
            "{file}"
        );
    }
}

/// A repository with the two versions of the `javac` corpus API as `org.corpus:corpus-api`.
fn api_corpus_repository() -> TempDir {
    let jars = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/classfiles/jars");
    let root = TempDir::new().unwrap();
    for version in ["1", "2"] {
        let directory = root.path().join("org/corpus/corpus-api").join(version);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::copy(
            jars.join(format!("corpus-api-v{version}.jar")),
            directory.join(format!("corpus-api-{version}.jar")),
        )
        .unwrap();
    }
    root
}

fn describe_api_class(index: &MavenIndex, class_name: &str, public_only: bool) -> ClassDescription {
    index
        .describe_class(class_name, None, Some("1"), public_only)
        .unwrap()
        .remove(0)
}

#[test]
fn describes_records_sealed_types_and_declared_nested_modifiers() {
    let root = api_corpus_repository();
    let index = build_index(&root, 100, 65_536);

    let pair = describe_api_class(&index, "org.corpus.api.Pair", true);
    assert_eq!(pair.kind, ClassKind::Record);
    assert_eq!(
        pair.record_components
            .iter()
            .map(|component| (
                component.name.as_str(),
                component.generic_signature.as_deref()
            ))
            .collect::<Vec<_>>(),
        [("key", Some("TK;")), ("value", Some("TV;"))]
    );

    let shape = describe_api_class(&index, "org.corpus.api.Shape", true);
    assert_eq!(shape.kind, ClassKind::Interface);
    assert_eq!(
        shape.permitted_subclasses,
        ["org.corpus.api.Circle", "org.corpus.api.Square"]
    );
    assert!(shape.record_components.is_empty());
    assert_eq!(shape.nest_host, None);

    let options = describe_api_class(&index, "org.corpus.api.Service$Options", true);
    assert_eq!(options.kind, ClassKind::Class);
    assert_eq!(options.visibility, "protected");
    assert_eq!(options.modifiers, ["static"]);
    assert_eq!(options.nest_host.as_deref(), Some("org.corpus.api.Service"));
    assert!(options.inner_classes.is_empty());

    let member_classes = |public_only| {
        describe_api_class(&index, "org.corpus.api.Service", public_only)
            .inner_classes
            .into_iter()
            .map(|inner| (inner.class_name, inner.visibility))
            .collect::<Vec<_>>()
    };
    let inner = |name: &str, visibility: &str| {
        (
            format!("org.corpus.api.Service${name}"),
            visibility.to_owned(),
        )
    };
    assert_eq!(member_classes(true), [inner("Builder", "public")]);
    assert_eq!(
        member_classes(false),
        [
            inner("Builder", "public"),
            inner("Internal", "package_private"),
            inner("Options", "protected"),
            inner("Secret", "private"),
        ]
    );
    let service = describe_api_class(&index, "org.corpus.api.Service", true);
    let load = service.methods.iter().find(|method| method.name == "load");
    assert_eq!(load.unwrap().throws, ["java.io.IOException"]);
}

#[test]
fn class_kinds_of_the_corpus_distinguish_enums_their_bodies_and_annotations() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/corpus/corpus/1.0/corpus-1.0.jar");
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/classfiles/jars/corpus-java17.jar"),
        &jar,
    )
    .unwrap();
    let index = build_index(&root, 100, 65_536);

    for (class_name, kind) in [
        ("org.corpus.Operation", ClassKind::Enum),
        ("org.corpus.Operation$1", ClassKind::Class),
        ("org.corpus.RuntimeTag", ClassKind::Annotation),
        ("org.corpus.Greeter", ClassKind::Interface),
        ("org.corpus.Point", ClassKind::Record),
    ] {
        let described = index.describe_class(class_name, None, None, true).unwrap();
        assert_eq!(described[0].kind, kind, "{class_name}");
    }
}

#[test]
fn compares_modifiers_permits_and_throws_between_corpus_versions() {
    let root = api_corpus_repository();
    let compare = |previous, current| {
        MavenIndex::compare_artifact_api_at(
            root.path(),
            65_536,
            "org.corpus",
            "corpus-api",
            previous,
            current,
        )
        .unwrap()
    };

    let diff = compare("1", "2");

    assert_eq!(diff.added_classes, ["org.corpus.api.Triangle"]);
    assert!(diff.removed_classes.is_empty());
    let changes = diff
        .changed_classes
        .iter()
        .flat_map(|class| {
            assert!(class.added_members.is_empty(), "{class:?}");
            assert!(class.removed_members.is_empty(), "{class:?}");
            class.changes.iter().map(|change| {
                format!(
                    "{} {:?} {}: {} -> {}",
                    class.class_name,
                    change.change_kind,
                    change.member.as_deref().unwrap_or("-"),
                    change.previous.join(","),
                    change.current.join(",")
                )
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        changes,
        [
            "org.corpus.api.Base ClassModifiersChanged -: public -> public,abstract",
            "org.corpus.api.Service ThrowsChanged method:load()V: \
             java.io.IOException -> java.io.IOException,java.lang.InterruptedException",
            "org.corpus.api.Service MemberModifiersChanged \
             method:name()Ljava/lang/String;: public -> public,final",
            "org.corpus.api.Service$Options ClassModifiersChanged -: \
             protected,static -> public,static",
            "org.corpus.api.Service$Options MemberModifiersChanged \
             method:Service$Options()V: protected -> public",
            "org.corpus.api.Shape PermittedSubclassesChanged -: \
             org.corpus.api.Circle,org.corpus.api.Square -> \
             org.corpus.api.Circle,org.corpus.api.Square,org.corpus.api.Triangle",
        ]
    );
    assert!(compare("2", "2").changed_classes.is_empty());
}

/// `org.example.Foo` with a constructor `Foo()` and a method `void Foo()`, each with the given
/// access flags when present; the constructor may declare `throws java.lang.Exception`.
fn constructor_and_method_class(constructor: Option<(u16, bool)>, method: Option<u16>) -> Vec<u8> {
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe];
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 61);
    push_u16(&mut bytes, 11);
    push_utf8(&mut bytes, "org/example/Foo"); // #1
    push_class(&mut bytes, 1); // #2
    push_utf8(&mut bytes, "java/lang/Object"); // #3
    push_class(&mut bytes, 3); // #4
    push_utf8(&mut bytes, "<init>"); // #5
    push_utf8(&mut bytes, "Foo"); // #6
    push_utf8(&mut bytes, "()V"); // #7
    push_utf8(&mut bytes, "Exceptions"); // #8
    push_utf8(&mut bytes, "java/lang/Exception"); // #9
    push_class(&mut bytes, 9); // #10
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2);
    push_u16(&mut bytes, 4);
    push_u16(&mut bytes, 0); // interfaces
    push_u16(&mut bytes, 0); // fields
    let methods = u16::from(constructor.is_some()) + u16::from(method.is_some());
    push_u16(&mut bytes, methods);
    if let Some((access, throws)) = constructor {
        push_u16(&mut bytes, access);
        push_u16(&mut bytes, 5);
        push_u16(&mut bytes, 7);
        push_u16(&mut bytes, u16::from(throws));
        if throws {
            push_u16(&mut bytes, 8);
            push_u32(&mut bytes, 4);
            push_u16(&mut bytes, 1);
            push_u16(&mut bytes, 10);
        }
    }
    if let Some(access) = method {
        push_u16(&mut bytes, access);
        push_u16(&mut bytes, 6);
        push_u16(&mut bytes, 7);
        push_u16(&mut bytes, 0);
    }
    push_u16(&mut bytes, 0); // class attributes
    bytes
}

#[test]
fn compares_a_constructor_apart_from_the_method_that_is_spelled_like_it() {
    const ACC_PROTECTED: u16 = 0x0004;
    let root = TempDir::new().unwrap();
    for (version, constructor, method) in [
        ("1", Some((ACC_PUBLIC, false)), Some(ACC_PUBLIC)),
        ("2", Some((ACC_PROTECTED, true)), Some(ACC_PUBLIC)),
        ("3", Some((ACC_PUBLIC, false)), None),
        ("4", None, Some(ACC_PUBLIC)),
    ] {
        write_jar(
            &root
                .path()
                .join(format!("org/example/demo/{version}/demo-{version}.jar")),
            &[(
                "org/example/Foo.class",
                &constructor_and_method_class(constructor, method),
            )],
        );
    }
    let compare = |previous, current| {
        MavenIndex::compare_artifact_api_at(
            root.path(),
            65_536,
            "org.example",
            "demo",
            previous,
            current,
        )
        .unwrap()
        .changed_classes
        .remove(0)
    };
    let spelling = "method:Foo()V";

    let changed = compare("1", "2");

    assert!(changed.added_members.is_empty(), "{changed:?}");
    assert!(changed.removed_members.is_empty(), "{changed:?}");
    assert_eq!(
        changed.changes,
        [
            ApiChange {
                change_kind: ApiChangeKind::MemberModifiersChanged,
                member: Some(spelling.to_owned()),
                previous: vec!["public".to_owned()],
                current: vec!["protected".to_owned()],
            },
            ApiChange {
                change_kind: ApiChangeKind::ThrowsChanged,
                member: Some(spelling.to_owned()),
                previous: Vec::new(),
                current: vec!["java.lang.Exception".to_owned()],
            },
        ]
    );
    for only_one in ["3", "4"] {
        let removed = compare("1", only_one);
        assert_eq!(removed.removed_members, [spelling], "{only_one}");
        assert!(removed.added_members.is_empty(), "{removed:?}");
        assert!(removed.changes.is_empty(), "{removed:?}");
        let added = compare(only_one, "1");
        assert_eq!(added.added_members, [spelling], "{only_one}");
        assert!(added.removed_members.is_empty(), "{added:?}");
    }
}

#[test]
fn oversized_classes_are_counted_by_the_index_and_the_artifact_diagnosis() {
    let root = api_corpus_repository();
    std::fs::write(
        root.path()
            .join("org/corpus/corpus-api/1/corpus-api-1-sources.jar"),
        b"not a zip",
    )
    .unwrap();
    // The records Circle, Pair and Square are the only classes above 1024 bytes.
    let index = build_index(&root, 100, 1024);

    assert_eq!(index.stats().skipped_oversized_classes, 3 + 4);
    let health = index.artifact_health("org.corpus:corpus-api:1").unwrap();
    assert_eq!(
        health
            .files
            .iter()
            .map(|file| (file.file_name.as_str(), file.skipped_oversized_classes))
            .collect::<Vec<_>>(),
        [
            ("corpus-api-1-sources.jar", None),
            ("corpus-api-1.jar", Some(3)),
        ]
    );
    std::fs::write(
        root.path().join("org/corpus/corpus-api/1/corpus-api-1.jar"),
        b"not a zip",
    )
    .unwrap();
    let corrupt = index.artifact_health("org.corpus:corpus-api:1").unwrap();
    assert!(
        corrupt
            .files
            .iter()
            .all(|file| file.skipped_oversized_classes.is_none())
    );
}

/// One raw deflate stream that expands to `mebibytes` MiB of zero bytes.
fn zero_stream(mebibytes: usize) -> Vec<u8> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&vec![0; 1 << 20]).unwrap();
    encoder.flush().unwrap();
    // A flushed block ends on a byte boundary, so it can be repeated; `03 00` ends the stream.
    let mut stream = encoder.get_ref().repeat(mebibytes);
    stream.extend([0x03, 0x00]);
    stream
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

const FORGED_SIZE_ERROR: &str =
    "archive `demo-1.0.jar` exceeds its declared uncompressed entry size";

#[test]
fn a_forged_declared_size_stops_the_build_without_inflating_the_entry() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_crafted_jar(
        &jar,
        &["org/example/Big.class".to_owned()],
        &zero_stream(500),
        0,
        100,
    );

    let error = MavenIndex::build(root.path(), 10, 1 << 20).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(error.to_string(), FORGED_SIZE_ERROR);

    let mut archive = ClassArchive::open(&jar).unwrap();
    let mut bytes = Vec::new();
    let error = archive
        .indexed_entry("org/example/Big.class")
        .unwrap()
        .read_bounded(1 << 30, &mut bytes)
        .unwrap_err();
    assert_eq!(error.to_string(), FORGED_SIZE_ERROR);
    assert!(bytes.len() <= 100 && bytes.capacity() < 1 << 20);
}

#[test]
fn a_forged_declared_size_fails_entry_reads_with_the_archive_name() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_crafted_jar(&jar, &["big.txt".to_owned()], &zero_stream(200), 0, 100);
    let index = build_index(&root, 10, 1 << 20);

    let entry = index.jar_entry("demo-1.0.jar", "big.txt").unwrap_err();
    assert_eq!(entry.to_string(), FORGED_SIZE_ERROR);
    let content = index.search_jar_content("needle", None, None).unwrap_err();
    assert_eq!(content.to_string(), FORGED_SIZE_ERROR);
}

#[test]
fn diagnosing_a_forged_manifest_fails_with_the_archive_name() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_crafted_jar(
        &jar,
        &["META-INF/MANIFEST.MF".to_owned()],
        &zero_stream(1),
        0,
        100,
    );

    let error =
        MavenIndex::artifact_health_at(root.path(), "org.example:demo:1.0", 1 << 20).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(error.to_string(), FORGED_SIZE_ERROR);
}

#[test]
fn classifier_jars_sharing_a_sources_jar_share_its_budget_in_one_call() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let class = source_file_class("org/example/Success", "Result.kt");
    for file_name in [
        "demo-1.0.jar",
        "demo-1.0-jakarta.jar",
        "demo-1.0-native.jar",
    ] {
        write_jar(
            &base.join(file_name),
            &[("org/example/Success.class", &class)],
        );
    }
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[("org/example/Result.kt", RESULT_KT.as_bytes())],
    );
    let index = build_index(&root, 10, 64 * 1024);
    let total = 3 * RESULT_KT.len() as u64;
    let exceeded = format!(
        "archive `demo-1.0-sources.jar` exceeds `MAX_JAR_INFLATED_BYTES` ({total} > {})",
        total - 1
    );
    let sources = |limit| {
        index.class_source_within(
            "org.example.Success",
            None,
            None,
            &mut SourceBudgets::new(limit),
        )
    };
    let declarations = |limit| {
        index.declaration_source_within(
            "org.example.Success",
            None,
            None,
            None,
            None,
            &mut SourceBudgets::new(limit),
        )
    };

    assert_eq!(sources(total).unwrap().len(), 3);
    assert_eq!(sources(total - 1).unwrap_err().to_string(), exceeded);
    assert_eq!(declarations(total).unwrap().results.len(), 3);
    assert_eq!(declarations(total - 1).unwrap_err().to_string(), exceeded);
}

#[test]
fn entries_sharing_one_stream_are_limited_per_archive_and_per_build() {
    const ENTRIES: usize = 100;
    const SIZE: usize = 64 * 1024;
    let total = (ENTRIES * SIZE) as u64;
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_shared_stream_jar(&jar, ENTRIES, SIZE);
    let load = |budget: &mut ArchiveBudget| {
        let cancel = CancellationToken::new();
        load_jar_record(
            &jar,
            demo_identity(),
            SIZE,
            budget,
            &cancel,
            &UnlimitedMemory,
        )
    };
    let budget = |jar_inflated, inflated| {
        ArchiveLimits {
            jar_inflated,
            inflated,
            ..ArchiveLimits::configured()
        }
        .budget()
    };

    let mut exact = budget(total, total);
    let record = load(&mut exact).unwrap().unwrap();
    // The entries are zero bytes, not class files, but each one was inflated.
    assert_eq!(record.skipped_classes, ENTRIES);
    assert_eq!(remaining(&exact).2, 0);

    let error = load(&mut budget(total - 1, total)).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(
        error.to_string(),
        format!(
            "archive `demo-1.0.jar` exceeds `MAX_JAR_INFLATED_BYTES` ({total} > {})",
            total - 1
        )
    );

    // The second archive of a build finds one byte less than it needs.
    let mut build = budget(total, 2 * total - 1);
    load(&mut build).unwrap();
    assert_eq!(
        load(&mut build).unwrap_err().to_string(),
        format!(
            "archive `demo-1.0.jar` exceeds `MAX_INDEX_INFLATED_BYTES` ({} > {}, counted over all archives)",
            2 * total,
            2 * total - 1
        )
    );

    let api = public_class_api(
        root.path(),
        &jar,
        demo_identity().key,
        &mut budget(SIZE as u64 - 1, total),
        SIZE,
    );
    assert!(api.unwrap_err().is::<ArchiveLimit>());
}

#[test]
fn entry_reads_of_one_open_archive_share_its_budget() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("demo-1.0.jar");
    write_jar(&jar, &[("a", b"1234"), ("b", b"5678")]);
    let mut archive = ClassArchive::open(&jar).unwrap();
    archive.inflated = InflateBudget::within_jar(&jar, 7);
    let mut read = |name| {
        let mut bytes = Vec::new();
        archive
            .indexed_entry(name)
            .unwrap()
            .read_bounded(16, &mut bytes)
            .map(|()| bytes)
    };

    assert_eq!(read("a").unwrap(), b"1234");
    assert!(read("b").unwrap_err().is::<ArchiveLimit>());
}

/// The byte range of the central directory of a ZIP without an archive comment.
fn central_directory(path: &Path) -> (u64, u64) {
    let bytes = std::fs::read(path).unwrap();
    let end = &bytes[bytes.len() - 22..];
    let field = |at: usize| u64::from(u32::from_le_bytes(end[at..at + 4].try_into().unwrap()));
    (field(16), field(16) + field(12))
}

#[test]
fn an_index_build_reads_each_central_directory_from_its_file_once() {
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Demo");
    let directory_name = "p".repeat(40);
    // The large directory starts before the 64 KiB tail that the preflight reads first, the
    // small one lies within it.
    for (artifact, classes) in [("large", 2_000), ("small", 3)] {
        let names = (0..classes)
            .map(|number| format!("org/example/{directory_name}/Demo{number:04}.class"))
            .collect::<Vec<_>>();
        let entries = names
            .iter()
            .map(|name| (name.as_str(), class.as_slice()))
            .collect::<Vec<_>>();
        write_jar(
            &root
                .path()
                .join(format!("org/example/{artifact}/1.0/{artifact}-1.0.jar")),
            &entries,
        );
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let _observation = probe::observe(root.path(), move |path, event| {
        observed.lock().unwrap().push((path.to_owned(), event));
    });

    let (index, _) = build_with_workers(root.path(), 4, None).unwrap();

    assert_eq!(index.stats().class_count, 2_003);
    let seen = seen.lock().unwrap();
    for jar in &index.jars {
        let events = seen.iter().filter(|(path, _)| *path == jar.path);
        let (start, end) = central_directory(&jar.path);
        let mut opens = 0;
        let mut reads = vec![0; usize::try_from(end - start).unwrap()];
        for (_, event) in events {
            match *event {
                probe::Event::Opened => opens += 1,
                probe::Event::FileRead {
                    start: from,
                    end: to,
                } => {
                    for offset in from.max(start)..to.min(end) {
                        reads[usize::try_from(offset - start).unwrap()] += 1;
                    }
                }
                probe::Event::ClassFile => {}
            }
        }
        assert_eq!(opens, 1, "{}", jar.relative_path);
        assert!(
            reads.iter().all(|&count| count == 1),
            "{}: every directory byte must be read exactly once",
            jar.relative_path
        );
    }
    let (start, end) = central_directory(&index.jars[0].path);
    assert!(
        end - start > archive_scan::TAIL_BYTES,
        "the large directory exceeds the tail"
    );
}

#[test]
fn cancellation_stops_every_worker_of_a_parallel_build_within_one_class() {
    const WORKERS: usize = 4;
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Demo");
    let names = (0..20)
        .map(|number| format!("org/example/Demo{number}.class"))
        .collect::<Vec<_>>();
    let entries = names
        .iter()
        .map(|name| (name.as_str(), class.as_slice()))
        .collect::<Vec<_>>();
    for jar in 0..2 * WORKERS {
        write_jar(
            &root
                .path()
                .join(format!("org/example/a{jar}/1.0/a{jar}-1.0.jar")),
            &entries,
        );
    }
    let token = CancellationToken::new();
    let visited = Arc::new(AtomicUsize::new(0));
    let (job, classes) = (token.clone(), Arc::clone(&visited));
    let (arrived, cancelled) = (Barrier::new(WORKERS), Barrier::new(WORKERS));
    let _observation = probe::observe(root.path(), move |_, event| {
        if event == probe::Event::ClassFile && classes.fetch_add(1, Ordering::SeqCst) < WORKERS {
            // Every worker is inside its first class when the request is cancelled.
            if arrived.wait().is_leader() {
                job.cancel();
            }
            cancelled.wait();
        }
    });

    let error = crate::blocking::scope(&token, || build_with_workers(root.path(), WORKERS, None))
        .unwrap_err();

    assert!(error.is::<Cancelled>(), "{error:#}");
    // No worker went on to a second class, and the build returned, so all of them ended.
    assert_eq!(visited.load(Ordering::SeqCst), WORKERS);
}

#[test]
fn cancellation_ends_a_jar_without_class_facts_during_its_metadata_phase() {
    let root = TempDir::new().unwrap();
    let jar = root
        .path()
        .join("org/example/demo/1.0/demo-1.0-sources.jar");
    write_jar(&jar, &[("org/example/Demo.java", b"class Demo {}")]);
    let identity = repository_identity(root.path(), &jar).unwrap();
    let token = CancellationToken::new();
    let job = token.clone();
    let _observation = probe::observe(root.path(), move |_, event| {
        if event == probe::Event::Opened {
            job.cancel();
        }
    });

    let error = load_jar_record(
        &jar,
        identity,
        1024,
        &mut ArchiveBudget::configured(),
        &token,
        &UnlimitedMemory,
    )
    .unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");

    // Both preflights observe it, so no ZIP reader sees the artifact of a cancelled job.
    let error = preflight_archive(&jar, &mut ArchiveBudget::configured(), &token).unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");
    let error =
        preflight_directory(root.path(), &mut ArchiveBudget::configured(), &token).unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");
}

#[test]
fn the_buffers_of_further_index_workers_grow_with_the_worker_count() {
    const ENTRY: usize = 1_000;
    let artifacts = [10_000_u64, 200_000_000, 46];
    let buffers = |workers| index_workers::extra_worker_bytes(artifacts, workers, ENTRY);

    assert_eq!(buffers(1), Vec::<u64>::new());
    // The largest artifact stands for the single worker of a serial build; each further
    // worker adds the buffers of the next largest one.
    assert_eq!(buffers(2), [10_000 + 217 * 512 + 1_000]);
    assert_eq!(buffers(3), [10_000 + 217 * 512 + 1_000, 46 + 512 + 1_000]);
    assert_eq!(buffers(64), buffers(3));
    // Neither the loaded directory nor the entry count of one JAR grows without bound.
    let huge = index_workers::extra_worker_bytes([u64::MAX; 2], 2, ENTRY);
    let entries = crate::config::max_jar_entries() as u64;
    assert_eq!(
        huge,
        [MAX_CENTRAL_DIRECTORY_BYTES + archive_scan::TAIL_BYTES + entries * 512 + 1_000]
    );
}

#[test]
fn index_workers_keep_item_order_and_report_the_first_failing_item() {
    let items = (0..64).collect::<Vec<usize>>();
    let token = CancellationToken::new();

    let doubled = index_workers::map_in_order(&items, 4, &token, |item| Ok(item * 2)).unwrap();
    assert_eq!(
        doubled,
        items.iter().map(|item| item * 2).collect::<Vec<_>>()
    );

    let error = index_workers::map_in_order(&items, 4, &token, |&item| {
        if item == 7 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            bail!("item 7");
        }
        if item == 40 {
            bail!("item 40");
        }
        Ok(item)
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "item 7");

    token.cancel();
    let error = index_workers::map_in_order(&items, 4, &token, |&item| Ok(item)).unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");
}

#[test]
fn the_index_workers_of_one_build_charge_the_same_limits() {
    let build = ArchiveLimits {
        entries: 3,
        ..ArchiveLimits::configured()
    }
    .budget();
    let (mut first, mut second) = (build.for_jar(), build.for_jar());
    let path = Path::new("/repository/demo-1.0.jar");
    first.reserve(path, &[b'x'; 10]).unwrap();
    second.reserve(path, &[b'x'; 10]).unwrap();
    first.reserve(path, &[b'x'; 10]).unwrap();
    assert_eq!(
        second.reserve(path, &[b'x'; 10]).unwrap_err().to_string(),
        "archive `demo-1.0.jar` exceeds `MAX_INDEX_ENTRIES` (4 > 3, counted over all archives)"
    );
    assert_eq!((first.charged.entries, second.charged.entries), (2, 1));

    const ENTRIES: usize = 100;
    const SIZE: usize = 64 * 1024;
    let total = (ENTRIES * SIZE) as u64;
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_shared_stream_jar(&jar, ENTRIES, SIZE);
    // Four archives inflate one byte more than the build may.
    let build = ArchiveLimits {
        inflated: 4 * total - 1,
        ..ArchiveLimits::configured()
    }
    .budget();
    let cancel = CancellationToken::new();
    let error = index_workers::map_in_order(&[(); 4], 4, &cancel, |()| {
        load_jar_record(
            &jar,
            demo_identity(),
            SIZE,
            &mut build.for_jar(),
            &cancel,
            &UnlimitedMemory,
        )
    })
    .unwrap_err();
    let error = error.to_string();
    assert!(
        error.starts_with("archive `demo-1.0.jar` exceeds `MAX_INDEX_INFLATED_BYTES` ("),
        "{error}"
    );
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

#[test]
fn a_build_whose_entry_names_exceed_the_budget_fails_before_collecting_them() {
    let root = TempDir::new().unwrap();
    let names = (0..200)
        .map(|number| format!("org/example/{}/{number}.txt", "n".repeat(1_000)))
        .collect::<Vec<_>>();
    let entries = names
        .iter()
        .map(|name| (name.as_str(), &b""[..]))
        .collect::<Vec<_>>();
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &entries,
    );
    let opened = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&opened);
    let _observation = probe::observe(root.path(), move |_, event| {
        if event == probe::Event::Opened {
            observed.fetch_add(1, Ordering::Relaxed);
        }
    });
    let build = |memory: &LimitedMemory| {
        let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
        let identity = repository_identity(root.path(), &jar).unwrap();
        MavenIndex::build_from_jars(
            root.path(),
            vec![(jar, identity)],
            20,
            1024,
            BuildResources {
                persisted: None,
                workers: 1,
                memory,
            },
        )
    };

    let small = LimitedMemory::new(500_000);
    let error = build(&small).unwrap_err();
    let exceeded = error.downcast_ref::<MemoryBudgetExceeded>().unwrap();
    assert!(exceeded.needed > exceeded.limit, "{error:#}");
    assert!(
        error.to_string().contains("MAX_PROJECT_INDEX_BYTES"),
        "{error:#}"
    );
    assert_eq!(opened.load(Ordering::Relaxed), 0, "no name was collected");
    assert_eq!(small.held(), 0);

    let large = LimitedMemory::new(u64::MAX);
    let index = build(&large).unwrap().0;
    assert_eq!(opened.load(Ordering::Relaxed), 1);
    // The upper bound was given back down to the measured size.
    assert!(
        large.held() < 2 * index.estimated_bytes(),
        "{}",
        large.held()
    );
    assert!(
        large.held() > index.estimated_bytes() / 2,
        "{}",
        large.held()
    );
}

#[test]
fn claims_grow_with_uncovered_class_facts_and_are_given_back_unless_settled() {
    const MIB: u64 = 1 << 20;
    let memory = LimitedMemory::new(4 * MIB);

    let mut claim = memory::Claim::new(&memory, 1_000).unwrap();
    claim.cover_facts(MIB).unwrap();
    assert_eq!(
        memory.held(),
        1_000,
        "a little is left to the measured size"
    );
    claim.cover_facts(2 * MIB).unwrap();
    assert_eq!(memory.held(), 1_000 + 2 * MIB);
    claim.cover_facts(8 * MIB).unwrap_err();
    drop(claim);
    assert_eq!(memory.held(), 0);

    memory::Claim::new(&memory, 1_000)
        .unwrap()
        .settle(3_000)
        .unwrap();
    assert_eq!(memory.held(), 3_000);
    memory::Claim::new(&memory, 1_000)
        .unwrap()
        .settle(8 * MIB)
        .unwrap_err();
    assert_eq!(memory.held(), 3_000);
}

#[test]
fn providers_are_claimed_at_their_size_while_they_are_collected() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    // Every provider of a descriptor keeps its own copy of the service and entry names.
    let descriptor = format!("META-INF/services/{}", "s".repeat(4_000));
    let providers = (0..2_000)
        .map(|number| format!("p{number}\n"))
        .collect::<String>();
    write_jar(&jar, &[(&descriptor, providers.as_bytes())]);
    let identity = repository_identity(root.path(), &jar).unwrap();
    let memory = LimitedMemory::new(2_000_000);

    let error = MavenIndex::build_from_jars(
        root.path(),
        vec![(jar, identity)],
        20,
        64 * 1024,
        BuildResources {
            persisted: None,
            workers: 1,
            memory: &memory,
        },
    )
    .unwrap_err();

    let exceeded = error.downcast_ref::<MemoryBudgetExceeded>().unwrap();
    // The providers take about 16 MB; the build stops at the first claim beyond the limit.
    assert!(exceeded.needed < 4_000_000, "{exceeded}");
    assert_eq!(memory.held(), 0);
}

#[test]
fn the_fact_string_pool_charges_its_containers() {
    let mut pool = FactStringPool::default();
    for number in 0..100_000 {
        pool.intern(&format!("n{number}"));
    }

    let strings = pool
        .values
        .iter()
        .map(|value| memory::fact_string_bytes(value))
        .sum::<usize>();
    let value_list = pool.values.capacity() * size_of::<Arc<str>>();
    let lookup_slots = pool.ids.len() * (size_of::<(Arc<str>, FactStringId)>() + 1);

    assert!(pool.held_bytes() >= strings + value_list + lookup_slots);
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

const SHAPE_JAR: &str = "org/example/shape/1.0/shape-1.0.jar";

/// The index of one classpath JAR, as a project build reads it.
fn classpath_index(repository: &Path, jar: &str) -> ScopedIndex {
    let reactor = ReactorLayout {
        root: repository,
        modules: &[],
    };
    MavenIndex::build_scoped(
        Some(repository),
        &reactor,
        &[repository.join(jar)],
        50,
        64 * 1024,
    )
    .unwrap()
}

fn shape_class(name: &str) -> Vec<u8> {
    hierarchy_class(name, "java/lang/Object", &[])
}

fn class_names(index: &MavenIndex) -> Vec<String> {
    index
        .list_classes("shape-1.0.jar", 0, None)
        .into_iter()
        .flat_map(|list| list.classes)
        .collect()
}

fn entry_names(index: &MavenIndex, query: &str) -> Vec<String> {
    index
        .search_entries(query, None, None)
        .into_iter()
        .map(|found| found.entry)
        .collect()
}

fn entry_text(index: &MavenIndex, entry: &str) -> Option<String> {
    index
        .jar_entry("shape-1.0.jar", entry)
        .unwrap()
        .pop()
        .and_then(|content| content.text)
}

#[test]
fn a_signed_jar_is_indexed_like_any_other_jar() {
    let root = TempDir::new().unwrap();
    write_jar(
        &root.path().join(SHAPE_JAR),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\n\r\nName: org/example/Signed.class\r\n\
                  SHA-256-Digest: AAAA\r\n\r\n",
            ),
            ("META-INF/SIGNER.SF", b"Signature-Version: 1.0\r\n\r\n"),
            ("META-INF/SIGNER.RSA", &[0x30, 0x82, 0xff, 0x00]),
            (
                "org/example/Signed.class",
                &shape_class("org/example/Signed"),
            ),
        ],
    );

    let built = classpath_index(root.path(), SHAPE_JAR);

    assert!(built.unindexed.is_empty());
    assert_eq!(class_names(&built.index), ["org.example.Signed"]);
    assert_eq!(
        entry_names(&built.index, "signer"),
        ["META-INF/SIGNER.RSA", "META-INF/SIGNER.SF"]
    );
    assert_eq!(
        entry_text(&built.index, "META-INF/SIGNER.SF").unwrap(),
        "Signature-Version: 1.0\r\n\r\n"
    );
    assert_eq!(
        built
            .index
            .describe_class("org.example.Signed", None, None, false)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(built.index.stats().duplicate_entries, 0);
    assert_eq!(built.index.stats().skipped_classes, 0);
}

#[test]
fn the_last_of_duplicate_entries_wins_and_the_others_are_counted() {
    let root = TempDir::new().unwrap();
    let class = |parent: &str| hierarchy_class("org/example/Shaded", parent, &[]);
    let (first, last) = (class("org/example/First"), class("org/example/Last"));
    write_raw_jar(
        &root.path().join(SHAPE_JAR),
        &[
            (b"org/example/", b""),
            (b"org/example/", b""),
            (b"org/example/Shaded.class", &first),
            (b"notice.txt", b"first"),
            (b"org/example/Shaded.class", &last),
            (b"notice.txt", b"second"),
            (b"notice.txt", b"last"),
        ],
    );

    let index = classpath_index(root.path(), SHAPE_JAR).index;

    // Repeated directory records replace no file.
    assert_eq!(index.stats().duplicate_entries, 3);
    assert_eq!(class_names(&index), ["org.example.Shaded"]);
    assert_eq!(entry_names(&index, "notice"), ["notice.txt"]);
    assert_eq!(entry_text(&index, "notice.txt").unwrap(), "last");
    let described = index
        .describe_class("org.example.Shaded", None, None, false)
        .unwrap();
    assert_eq!(
        described[0].super_class.as_deref(),
        Some("org.example.Last")
    );
    let children = |parent: &str| {
        index
            .search_type_hierarchy(parent, false, None, None)
            .unwrap()
            .len()
    };
    assert_eq!(
        (children("org.example.First"), children("org.example.Last")),
        (0, 1)
    );
}

#[test]
fn a_fat_jar_indexes_its_own_classes_but_not_those_of_nested_jars() {
    let root = TempDir::new().unwrap();
    let nested = raw_jar(&[(b"org/lib/Nested.class", &shape_class("org/lib/Nested"))]);
    write_jar(
        &root.path().join(SHAPE_JAR),
        &[
            (
                "org/boot/loader/Launcher.class",
                &shape_class("org/boot/loader/Launcher"),
            ),
            (
                "BOOT-INF/classes/org/example/App.class",
                &shape_class("org/example/App"),
            ),
            ("BOOT-INF/lib/lib-1.0.jar", &nested),
        ],
    );

    let index = classpath_index(root.path(), SHAPE_JAR).index;

    assert_eq!(
        class_names(&index),
        [
            "BOOT-INF.classes.org.example.App",
            "org.boot.loader.Launcher"
        ]
    );
    assert!(index.search_classes("Nested", None).is_empty());
    assert!(
        index
            .describe_class("org.lib.Nested", None, None, false)
            .unwrap()
            .is_empty()
    );
    let described = index
        .describe_class("BOOT-INF.classes.org.example.App", None, None, false)
        .unwrap();
    assert_eq!(described[0].class_name, "org.example.App");
    assert_eq!(entry_names(&index, ".jar"), ["BOOT-INF/lib/lib-1.0.jar"]);
    let read = index
        .jar_entry("shape-1.0.jar", "BOOT-INF/lib/lib-1.0.jar")
        .unwrap();
    assert_eq!(read[0].original_size, nested.len() as u64);
}

#[test]
fn a_class_path_manifest_adds_no_jar_to_the_index() {
    let root = TempDir::new().unwrap();
    write_jar(
        &root.path().join(SHAPE_JAR),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: extra.jar\r\n\r\n",
            ),
            ("org/example/Main.class", &shape_class("org/example/Main")),
        ],
    );
    write_jar(
        &root.path().join("org/example/shape/1.0/extra.jar"),
        &[("org/example/Extra.class", &shape_class("org/example/Extra"))],
    );

    let built = classpath_index(root.path(), SHAPE_JAR);

    assert_eq!(built.index.stats().jar_count, 1);
    assert_eq!(class_names(&built.index), ["org.example.Main"]);
    assert!(built.index.search_classes("Extra", None).is_empty());
    assert!(built.unindexed.is_empty());
}

#[test]
fn backslash_and_non_utf8_entry_names_are_listed_and_readable() {
    let root = TempDir::new().unwrap();
    // CP437 decodes 0xE9 to a capital theta and 0xFF to a no-break space.
    write_raw_jar(
        &root.path().join(SHAPE_JAR),
        &[
            (b"org\\example\\Win.class", &shape_class("org/example/Win")),
            (
                b"org/example/Caf\xe9.class",
                &shape_class("org/example/Cafe"),
            ),
            (b"docs\\caf\xe9.txt", b"latin"),
            (b"docs/pad\xff", b"padded"),
            (b"docs/both.txt", b"slash"),
            (b"docs\\both.txt", b"backslash"),
            (b"", b"nameless"),
        ],
    );
    write_raw_jar(
        &root
            .path()
            .join("org/example/shape/1.0/shape-1.0-sources.jar"),
        &[(
            b"org\\example\\Win.java",
            b"package org.example; class Win {}",
        )],
    );

    let index = classpath_index(root.path(), SHAPE_JAR).index;

    assert_eq!(
        entry_names(&index, "docs/"),
        ["docs/both.txt", "docs/caf\u{398}.txt", "docs/pad\u{a0}"]
    );
    for (entry, text) in [
        ("docs/both.txt", "slash"),
        ("docs/caf\u{398}.txt", "latin"),
        ("docs\\caf\u{398}.txt", "latin"),
        (" docs/both.txt ", "slash"),
        ("docs/pad\u{a0}", "padded"),
    ] {
        assert_eq!(entry_text(&index, entry).as_deref(), Some(text), "{entry}");
    }
    assert_eq!(
        class_names(&index),
        ["org.example.Caf\u{398}", "org.example.Win"]
    );
    for class_name in class_names(&index) {
        let described = index
            .describe_class(&class_name, None, None, false)
            .unwrap();
        assert_eq!(described.len(), 1, "{class_name}");
    }
    let sources = index.class_source("org.example.Win", None, None).unwrap();
    assert_eq!(sources[0].entry, "org/example/Win.java");
    let found = index
        .search_source("class Win", false, false, None, 0, None)
        .unwrap();
    assert_eq!(found.results[0].entry, "org/example/Win.java");
    let stats = index.stats();
    assert_eq!(
        (
            stats.duplicate_entries,
            stats.unaddressable_entries,
            stats.skipped_classes
        ),
        (1, 1, 0)
    );
}

#[test]
fn names_that_a_trimmed_request_cannot_address_are_left_out_and_counted() {
    let root = TempDir::new().unwrap();
    // CP437 decodes 0xFF to a no-break space, which trimming a request removes.
    write_raw_jar(
        &root.path().join(SHAPE_JAR),
        &[
            (b"\xff", b"blank"),
            (
                b"org/example/Foo\xff.class",
                &shape_class("org/example/Foo"),
            ),
            (b"\xffRoot.class", &shape_class("Root")),
            (
                b"META-INF/versions/11/\xffVersioned.class",
                &shape_class("Versioned"),
            ),
            (b"org/example/Ok.class", &shape_class("org/example/Ok")),
        ],
    );

    let index = classpath_index(root.path(), SHAPE_JAR).index;

    assert_eq!(entry_names(&index, "."), ["org/example/Ok.class"]);
    assert_eq!(entry_names(&index, "org/"), ["org/example/Ok.class"]);
    assert_eq!(class_names(&index), ["org.example.Ok"]);
    for entry in [
        "\u{a0}",
        "org/example/Foo\u{a0}.class",
        "\u{a0}Root.class",
        "META-INF/versions/11/\u{a0}Versioned.class",
    ] {
        let read = index.jar_entry("shape-1.0.jar", entry).unwrap();
        assert!(read.is_empty(), "{entry:?}");
    }
    for class_name in ["org.example.Foo\u{a0}", "org.example.Foo", "\u{a0}Root"] {
        let described = index.describe_class(class_name, None, None, false).unwrap();
        assert!(described.is_empty(), "{class_name:?}");
    }
    let stats = index.stats();
    assert_eq!((stats.unaddressable_entries, stats.skipped_classes), (4, 0));
}

#[test]
fn class_directory_files_that_no_entry_name_can_address_are_counted() {
    let root = TempDir::new().unwrap();
    write_module_pom(&root.path().join("module"), "module", "1.0");
    let classes = root.path().join("module/target/classes");
    write_class_directory(
        &classes,
        &[("org/example/Ok.class", &shape_class("org/example/Ok"))],
    );
    std::fs::write(classes.join("org\\example\\Literal.class"), b"x").unwrap();
    std::fs::write(classes.join("org/example/Spaced\u{a0}.class"), b"x").unwrap();
    std::fs::write(
        classes.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt")),
        b"x",
    )
    .unwrap();
    let project = root.path().canonicalize().unwrap();
    let modules = [project.join("module")];
    let reactor = ReactorLayout {
        root: &project,
        modules: &modules,
    };

    let built =
        MavenIndex::build_scoped(None, &reactor, std::slice::from_ref(&classes), 50, 1024).unwrap();

    assert!(built.unindexed.is_empty());
    assert_eq!(built.index.stats().unaddressable_entries, 3);
    assert_eq!(entry_names(&built.index, "."), ["org/example/Ok.class"]);
}

#[test]
fn a_timestamped_snapshot_jar_is_indexed_under_the_snapshot_coordinate() {
    let root = TempDir::new().unwrap();
    let base = "org/example/foo/1.0-SNAPSHOT";
    let binary = format!("{base}/foo-1.0-20240101.123456-1.jar");
    write_jar(
        &root.path().join(&binary),
        &[("org/example/Foo.class", &shape_class("org/example/Foo"))],
    );
    write_jar(
        &root
            .path()
            .join(format!("{base}/foo-1.0-20240101.123456-1-sources.jar")),
        &[("org/example/Foo.java", b"package org.example; class Foo {}")],
    );

    let built = classpath_index(root.path(), &binary);

    assert!(built.unindexed.is_empty());
    let found = built.index.search_classes("Foo", None);
    assert_eq!(found[0].jar.coordinate, "org.example:foo:1.0-SNAPSHOT");
    assert_eq!(
        built
            .index
            .class_source("org.example.Foo", None, Some("1.0-SNAPSHOT"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn only_timestamped_names_of_a_snapshot_version_map_to_it() {
    let root = Path::new("/repository");
    let classifier = |version: &str, file_name: &str| {
        let path = root.join(format!("org/example/foo-bar/{version}/{file_name}"));
        parse_coordinate(root, &path).map(|(key, classifier)| {
            assert_eq!(key.version, version);
            classifier
        })
    };

    assert_eq!(
        classifier("1.0-SNAPSHOT", "foo-bar-1.0-20240101.123456-1.jar"),
        Some(None)
    );
    assert_eq!(
        classifier(
            "1.0-SNAPSHOT",
            "foo-bar-1.0-20240101.123456-42-test-sources.jar"
        ),
        Some(Some("test-sources".to_owned()))
    );
    for file_name in [
        "foo-bar-1.0-20240101.123456.jar",
        "foo-bar-1.0-20240101.123456-.jar",
        "foo-bar-1.0-20240101.123456-1x.jar",
        "foo-bar-1.0-2024011.123456-1.jar",
        "foo-bar-1.0-20240101.12345a-1.jar",
        "foo-bar-2.0-20240101.123456-1.jar",
        "other-1.0-20240101.123456-1.jar",
    ] {
        assert_eq!(classifier("1.0-SNAPSHOT", file_name), None, "{file_name}");
    }
    assert_eq!(
        classifier("1.0", "foo-bar-1.0-20240101.123456-1.jar"),
        Some(Some("20240101.123456-1".to_owned()))
    );
}

#[test]
fn a_jar_with_data_after_its_end_record_is_indexed() {
    let root = TempDir::new().unwrap();
    let path = root.path().join(SHAPE_JAR);
    write_jar(
        &path,
        &[
            ("org/example/Tail.class", &shape_class("org/example/Tail")),
            ("notice.txt", b"text"),
        ],
    );
    let jar = std::fs::read(&path).unwrap();
    let reader_accepts = || ZipArchive::new(std::fs::File::open(&path).unwrap()).is_ok();
    // The most that the ZIP reader accepts behind a record without a comment.
    let longest = 65_550;
    for trailing in [1, 4096, 65_535, 65_536, longest] {
        let mut bytes = jar.clone();
        bytes.resize(jar.len() + trailing, 0);
        std::fs::write(&path, bytes).unwrap();
        assert!(reader_accepts(), "{trailing}");

        let built = classpath_index(root.path(), SHAPE_JAR);

        assert_eq!(
            class_names(&built.index),
            ["org.example.Tail"],
            "{trailing}"
        );
        assert_eq!(entry_text(&built.index, "notice.txt").unwrap(), "text");
        let limited = ArchiveLimits {
            jar_entries: 1,
            ..ArchiveLimits::configured()
        };
        assert!(
            preflight_archive(&path, &mut limited.budget(), &CancellationToken::new())
                .unwrap_err()
                .is::<ArchiveLimit>()
        );
    }
    let mut bytes = jar.clone();
    bytes.resize(jar.len() + longest + 1, 0);
    std::fs::write(&path, bytes).unwrap();
    assert!(!reader_accepts());
    assert_eq!(
        classpath_index(root.path(), SHAPE_JAR)
            .index
            .stats()
            .jar_count,
        0
    );
    assert!(
        preflight_archive(
            &path,
            &mut ArchiveBudget::configured(),
            &CancellationToken::new()
        )
        .is_err()
    );
}

#[test]
fn a_reader_that_would_use_another_directory_than_the_preflight_is_refused() {
    let root = TempDir::new().unwrap();
    let path = root.path().join(SHAPE_JAR);
    let mut bytes = raw_jar(&[(b"a", b""), (b"b", b"")]);
    // An empty directory that the preflight accepts, in a record that the ZIP reader rejects
    // for its disk numbers in favor of the earlier one.
    let mut decoy = end_record(0, 0, 0);
    decoy[8] = 1;
    bytes.extend(decoy);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();

    let file = preflight_archive(
        &path,
        &mut ArchiveBudget::configured(),
        &CancellationToken::new(),
    )
    .unwrap();
    let error = ClassArchive::open_zip(&path, file).err().unwrap();

    assert!(
        format!("{error:#}").contains("preflight did not check"),
        "{error:#}"
    );
    assert_eq!(
        classpath_index(root.path(), SHAPE_JAR)
            .index
            .stats()
            .jar_count,
        0
    );
}

/// A class with a name-and-type constant whose descriptor is no UTF-8, on which `cafebabe`
/// panics instead of returning an error: while it parses when `EnclosingMethod` names the
/// constant, else only while the constant pool is iterated. Found by fuzzing.
fn class_that_stops_the_parser(enclosing_method: bool, references: &[String]) -> Vec<u8> {
    // The referenced classes come first in the pool, so that they are converted before the
    // constant that stops the iteration.
    let name_and_type = 4 + 2 * u16::try_from(references.len()).unwrap();
    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52];
    push_u16(&mut bytes, name_and_type + 3);
    push_class(&mut bytes, 2);
    push_utf8(&mut bytes, "org/example/Damaged");
    push_utf8(&mut bytes, "EnclosingMethod");
    for (index, reference) in (0..).zip(references) {
        push_class(&mut bytes, 5 + 2 * index);
        push_utf8(&mut bytes, reference);
    }
    // The name and type of the method.
    bytes.push(12);
    push_u16(&mut bytes, name_and_type + 2);
    push_u16(&mut bytes, name_and_type + 1);
    // A UTF-8 constant of one byte that no UTF-8 text holds.
    bytes.extend_from_slice(&[1, 0, 1, 0xff]);
    push_utf8(&mut bytes, "task");
    // Access flags, this class, no superclass, interfaces, fields or methods.
    for value in [0x21, 1, 0, 0, 0, 0] {
        push_u16(&mut bytes, value);
    }
    push_u16(&mut bytes, u16::from(enclosing_method));
    if enclosing_method {
        push_u16(&mut bytes, 3);
        push_u32(&mut bytes, 4);
        push_u16(&mut bytes, 1);
        push_u16(&mut bytes, name_and_type);
    }
    bytes
}

#[test]
fn a_class_file_that_stops_the_parser_is_skipped_like_any_damaged_one() {
    let root = TempDir::new().unwrap();
    let good = hierarchy_class("org/example/Good", "org/example/Base", &[]);
    let parsed_late = class_that_stops_the_parser(false, &[]);
    let damaged = class_that_stops_the_parser(true, &[]);
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    write_jar(
        &jar,
        &[
            ("org/example/Damaged.class", &damaged),
            ("org/example/Good.class", &good),
            ("org/example/Late.class", &parsed_late),
        ],
    );

    let index = build_index(&root, 10, 65_536);

    assert_eq!(index.stats().skipped_classes, 2);
    let error = index
        .describe_class("org.example.Damaged", None, None, false)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot parse classfile for org.example.Damaged"),
        "{error:#}"
    );
}

#[test]
fn a_class_skipped_while_its_constant_pool_is_read_leaves_no_strings() {
    let root = TempDir::new().unwrap();
    let good = hierarchy_class("org/example/Good", "org/example/Base", &[]);
    let classes = (0..3)
        .map(|class| {
            let references = (0..500)
                .map(|number| format!("org/example/Referenced{class}x{number}"))
                .collect::<Vec<_>>();
            class_that_stops_the_parser(false, &references)
        })
        .collect::<Vec<_>>();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    write_jar(
        &jar,
        &[
            ("org/example/Good.class", &good),
            ("org/example/Late0.class", &classes[0]),
            ("org/example/Late1.class", &classes[1]),
            ("org/example/Late2.class", &classes[2]),
        ],
    );

    let index = build_index(&root, 10, 65_536);

    assert_eq!(index.stats().skipped_classes, 3);
    let pooled = index.jars[0]
        .fact_strings
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<&str>>();
    assert_eq!(pooled, ["org.example.Good", "org.example.Base"]);
}
