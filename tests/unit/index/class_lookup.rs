//! Class search and lookup by name, constant pool references and provider facts.

use super::*;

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
