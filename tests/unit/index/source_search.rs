//! Search in Java and Kotlin sources.

use super::*;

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
