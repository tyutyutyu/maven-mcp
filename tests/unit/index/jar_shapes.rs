//! Real-world JAR shapes: signed, shaded, fat, non-UTF-8 and timestamped SNAPSHOT JARs,
//! and class files that stop the parser.

use super::*;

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
