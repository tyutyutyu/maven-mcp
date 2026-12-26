//! Cancellation of builds and searches, results that are materialized only when returned, and
//! how often a search opens an archive.

use super::*;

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
