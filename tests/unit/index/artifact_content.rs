//! Reading indexed artifacts: entries, POM descriptors, class descriptions, diagnosis,
//! members, API comparison and resource search.

use super::*;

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
