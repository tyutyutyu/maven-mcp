//! Source entry resolution and the pairing of classifiers with sources JARs.

use super::*;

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
