//! The checked-in `javac` and `kotlinc` classfile corpus.

use super::*;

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
