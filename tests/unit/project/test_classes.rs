//! Test class listing.

use super::*;

const JUPITER_TEST: &str = "org.junit.jupiter.api.Test";

const NESTED: &str = "org.junit.jupiter.api.Nested";

fn listed(runner: &MavenRunner, module: Option<&str>) -> (Vec<String>, TestClassSource) {
    let list = runner.test_classes(module, None, None).unwrap();
    assert!(!list.truncated);
    assert_eq!(list.skipped_entries, 0);
    (list.results, list.source)
}

#[test]
fn compiled_test_classes_list_nested_tests_and_leave_out_helpers() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let classes = root.path().join("core/target/test-classes");
    let method_test: &[&str] = &[JUPITER_TEST];
    // Sources of a compiled module are not listed on their own.
    write_source(root.path(), "core/src/test/java/org/example/StaleTest.java");
    for class in [
        TestClassFile {
            name: "org/example/Outer",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest$Inner",
            annotations: &[NESTED],
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest$Helper",
            ..Default::default()
        },
        // Jupiter does not run a nested class without `@Nested`.
        TestClassFile {
            name: "org/example/OuterTest$Static",
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OuterTest$Enclosed",
            method_annotations: &["org.junit.Test"],
            ..Default::default()
        },
        // A Kotlin test class is listed under its declared name, not under its file name.
        TestClassFile {
            name: "org/example/KotlinDeclaredTests",
            method_annotations: &["org.junit.jupiter.params.ParameterizedTest"],
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestNgTestCase",
            annotations: &["org.testng.annotations.Test"],
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestSuite",
            annotations: &["org.junit.runner.RunWith"],
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestData",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestFailure",
            super_name: "java/lang/RuntimeException",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/AbstractBaseTest",
            access_flags: ABSTRACT,
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/InheritingTest",
            super_name: "org/example/AbstractBaseTest",
            ..Default::default()
        },
        // An unknown superclass of a dependency is no evidence of a test.
        TestClassFile {
            name: "org/example/ExternalBaseTest",
            super_name: "org/library/LibraryTestCase",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/TestDatabaseContainer",
            super_name: "org/testcontainers/containers/GenericContainer",
            ..Default::default()
        },
        // JUnit 3 tests carry no annotation, also behind a reactor base class.
        TestClassFile {
            name: "org/example/LegacyBase",
            super_name: "junit/framework/TestCase",
            access_flags: ABSTRACT,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/LegacyTest",
            super_name: "org/example/LegacyBase",
            ..Default::default()
        },
        // The `@Nested` tests of a base class that does not match the includes are inherited.
        TestClassFile {
            name: "org/example/AbstractContract",
            access_flags: ABSTRACT,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/AbstractContract$WhenEmpty",
            annotations: &[NESTED],
            method_annotations: method_test,
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/OrderTest",
            super_name: "org/example/AbstractContract",
            ..Default::default()
        },
        TestClassFile {
            name: "org/example/ScenarioSpec",
            method_annotations: method_test,
            ..Default::default()
        },
    ] {
        class.write(&classes);
    }
    // A base class in the main classes of another module holds no test.
    TestClassFile {
        name: "org/shared/Base",
        ..Default::default()
    }
    .write(&root.path().join("apps/web/target/classes"));
    TestClassFile {
        name: "org/example/SharedBaseTest",
        super_name: "org/shared/Base",
        ..Default::default()
    }
    .write(&classes);
    fs::write(classes.join("org/example/BrokenTest.class"), b"not a class").unwrap();

    let runner = MavenRunner::discover(&config).unwrap();

    assert_eq!(
        listed(&runner, None),
        (
            [
                "org.example.BrokenTest",
                "org.example.InheritingTest",
                "org.example.KotlinDeclaredTests",
                "org.example.LegacyTest",
                "org.example.OrderTest",
                "org.example.OuterTest",
                "org.example.OuterTest$Enclosed",
                "org.example.OuterTest$Inner",
                "org.example.TestNgTestCase",
                "org.example.TestSuite",
            ]
            .map(str::to_owned)
            .to_vec(),
            TestClassSource::Classes
        )
    );
}

#[test]
fn test_class_list_filters_by_module_query_and_limit() {
    let (root, mut config) = wrapper_project("#!/bin/sh\nexit 0\n");
    config.max_results = 3;
    for name in ["org/example/FirstTest", "org/example/SecondTest"] {
        TestClassFile {
            name,
            method_annotations: &[JUPITER_TEST],
            ..Default::default()
        }
        .write(&root.path().join("core/target/test-classes"));
    }
    write_source(
        root.path(),
        "apps/web/src/test/kotlin/org/example/WebTest.kt",
    );
    write_source(
        root.path(),
        "apps/web/src/test/java/org/example/PageTest.java",
    );
    write_source(root.path(), "src/test/java/org/example/RootTest.java");
    // A test-classes directory without classfiles does not count as compiled.
    write_source(root.path(), "apps/web/target/test-classes/fixture.txt");
    let runner = MavenRunner::discover(&config).unwrap();

    let all = runner.test_classes(None, None, None).unwrap();
    assert_eq!(
        all.results,
        [
            "org.example.FirstTest",
            "org.example.PageTest",
            "org.example.RootTest"
        ]
    );
    assert_eq!(all.source, TestClassSource::Mixed);
    assert!(all.truncated);
    // MAX_RESULTS caps a larger limit.
    let capped = runner.test_classes(None, None, Some(50)).unwrap();
    assert_eq!(capped, all);
    let one = runner.test_classes(None, None, Some(1)).unwrap();
    assert_eq!(one.results, ["org.example.FirstTest"]);
    assert!(one.truncated);

    let queried = runner.test_classes(None, Some("SECOND"), None).unwrap();
    assert_eq!(queried.results, ["org.example.SecondTest"]);
    assert!(!queried.truncated);

    assert_eq!(
        listed(&runner, Some("core")),
        (
            vec![
                "org.example.FirstTest".to_owned(),
                "org.example.SecondTest".to_owned()
            ],
            TestClassSource::Classes
        )
    );
    assert_eq!(
        listed(&runner, Some("apps/web")),
        (
            vec![
                "org.example.PageTest".to_owned(),
                "org.example.WebTest".to_owned()
            ],
            TestClassSource::Files
        )
    );
    // A module lists its own tests, not those of its child modules.
    assert_eq!(
        listed(&runner, Some("apps")),
        (Vec::new(), TestClassSource::Files)
    );
    let unknown = runner.test_classes(Some("missing"), None, None);
    assert!(
        unknown
            .unwrap_err()
            .to_string()
            .contains("unknown reactor module: missing")
    );
}

#[test]
fn unreadable_entries_are_skipped_and_counted() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    write_source(root.path(), "core/src/test/java/org/example/FooTest.java");
    let locked = root.path().join("core/src/test/java/locked");
    write_source(root.path(), "core/src/test/java/locked/LockedTest.java");
    let runner = MavenRunner::discover(&config).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged user reads the directory despite its mode.
    let denied = fs::read_dir(&locked).is_err();

    let list = runner.test_classes(None, None, None);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    let list = list.unwrap();
    assert_eq!(list.source, TestClassSource::Files);
    assert!(list.results.contains(&"org.example.FooTest".to_owned()));
    assert_eq!(list.skipped_entries, usize::from(denied));
}

#[test]
fn unreadable_directories_count_once_and_only_where_classes_may_be_missing() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    TestClassFile {
        name: "org/example/CompiledTest",
        method_annotations: &[JUPITER_TEST],
        ..Default::default()
    }
    .write(&root.path().join("core/target/test-classes"));
    let locked = [
        // Below compiled test classes.
        "core/target/test-classes/locked",
        // Hides whether the module has compiled test classes.
        "apps/web/target",
        // Holds no test class that would be listed.
        "unrelated",
        "core/src/test/java/locked",
    ]
    .map(|directory| root.path().join(directory));
    for directory in &locked {
        fs::create_dir_all(directory).unwrap();
    }
    let runner = MavenRunner::discover(&config).unwrap();
    let set_mode = |mode| {
        for directory in &locked {
            fs::set_permissions(directory, fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    set_mode(0o000);
    // A privileged user reads the directories despite their mode.
    let denied = fs::read_dir(&locked[0]).is_err();

    let list = runner.test_classes(None, None, None);
    set_mode(0o755);

    let list = list.unwrap();
    assert_eq!(list.results, ["org.example.CompiledTest"]);
    assert_eq!(list.skipped_entries, if denied { 2 } else { 0 });
}
