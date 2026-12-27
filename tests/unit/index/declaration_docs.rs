use super::*;

const DOCUMENTED_JAVA: &str = r#"/* License header. */
package org.example;

import java.util.*;

/**
 * A documented class.
 */
@Deprecated
public class Documented {
    /** The size. */
    int size, count;

    int bare; /* not documentation */

    /** Replaced by the next one. */
    /** Takes a number. */
    // An ordinary comment keeps the documentation.
    @Deprecated
    public void take(int value) {
        String text = "/** not documentation */";
    }

    /// Takes a text,
    /// written in Markdown.
    public void take(String value) {}

    @Deprecated
    /** After the first annotation. */
    public void late() {}

    /**/
    void empty() {}

    /** Kinds. */
    enum Kind {
        /** The first. */
        FIRST,
        SECOND
    }
}
"#;

const DOCUMENTED_KOTLIN: &str = r#"package org.example

/**
 * A greeter. /* Nested comment. */
 */
class Greeter(val name: String) {
    /// Not KDoc.
    fun bare() = 1

    /** Greets. */
    fun greet(): String = """/** not documentation ${ "/** neither */" } */"""
}

/** A pair. */
class Pair2
/** Builds a pair. */
internal constructor(
    /** The left side. */
    val left: Int,
)
"#;

fn documented_fixture() -> (TempDir, MavenIndex) {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let documented = member_class(
        "org/example/Documented",
        &[("size", "I"), ("count", "I"), ("bare", "I")],
        &[
            ("take", "(I)V"),
            ("take", "(Ljava/lang/String;)V"),
            ("late", "()V"),
            ("empty", "()V"),
            ("undeclared", "()V"),
        ],
    );
    let kind = member_class(
        "org/example/Documented$Kind",
        &[("FIRST", "I"), ("SECOND", "I")],
        &[],
    );
    let greeter = member_class(
        "org/example/Greeter",
        &[("name", "Ljava/lang/String;")],
        &[
            ("<init>", "(Ljava/lang/String;)V"),
            ("bare", "()I"),
            ("greet", "()Ljava/lang/String;"),
        ],
    );
    let pair = member_class("org/example/Pair2", &[("left", "I")], &[("<init>", "(I)V")]);
    write_jar(
        &base.join("demo-1.0.jar"),
        &[
            ("org/example/Documented.class", &documented),
            ("org/example/Documented$Kind.class", &kind),
            ("org/example/Greeter.class", &greeter),
            ("org/example/Pair2.class", &pair),
        ],
    );
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[
            ("org/example/Documented.java", DOCUMENTED_JAVA.as_bytes()),
            ("org/example/Greeter.kt", DOCUMENTED_KOTLIN.as_bytes()),
            ("org/example/Pair2.kt", DOCUMENTED_KOTLIN.as_bytes()),
        ],
    );
    let index = build_index(&root, 10, 64 * 1024);
    (root, index)
}

/// The comment and its lines of the only result of a lookup.
fn documentation(
    index: &MavenIndex,
    class_name: &str,
    member_name: Option<&str>,
    descriptor: Option<&str>,
) -> Option<(usize, usize, String)> {
    let lookup = index
        .get_declaration_doc(class_name, member_name, descriptor, None, None)
        .unwrap();
    assert_eq!(
        lookup.unresolved,
        Vec::new(),
        "{class_name} {member_name:?}"
    );
    assert_eq!(lookup.results.len(), 1, "{class_name} {member_name:?}");
    let result = &lookup.results[0];
    assert_eq!(result.source, DocumentationOrigin::SourcesJar);
    assert_eq!(result.documented, result.doc.is_some());
    assert!(result.declaration_line.is_some());
    result.doc.as_ref().map(|doc| {
        (
            result.start_line.unwrap(),
            result.end_line.unwrap(),
            doc.clone(),
        )
    })
}

fn comment(start_line: usize, end_line: usize, text: &str) -> Option<(usize, usize, String)> {
    Some((start_line, end_line, text.to_owned()))
}

#[test]
fn declaration_doc_returns_the_comment_before_a_java_declaration() {
    let (_root, index) = documented_fixture();
    let doc =
        |member, descriptor| documentation(&index, "org.example.Documented", member, descriptor);

    assert_eq!(
        doc(None, None),
        comment(6, 8, "/**\n * A documented class.\n */")
    );
    assert_eq!(doc(Some("size"), None), comment(11, 11, "/** The size. */"));
    assert_eq!(
        doc(Some("count"), None),
        comment(11, 11, "/** The size. */")
    );
    assert_eq!(
        doc(Some("take"), Some("(I)V")),
        comment(17, 17, "/** Takes a number. */")
    );
    assert_eq!(
        doc(Some("take"), Some("(Ljava/lang/String;)V")),
        comment(24, 25, "/// Takes a text,\n    /// written in Markdown.")
    );
    for undocumented in ["bare", "late", "empty"] {
        assert_eq!(doc(Some(undocumented), None), None, "{undocumented}");
    }
    let kind = |member| documentation(&index, "org.example.Documented$Kind", member, None);
    assert_eq!(kind(None), comment(35, 35, "/** Kinds. */"));
    assert_eq!(kind(Some("FIRST")), comment(37, 37, "/** The first. */"));
    assert_eq!(kind(Some("SECOND")), None);
}

#[test]
fn declaration_doc_returns_the_comment_before_a_kotlin_declaration() {
    let (_root, index) = documented_fixture();
    let greeter = |member| documentation(&index, "org.example.Greeter", member, None);
    let class_comment = comment(3, 5, "/**\n * A greeter. /* Nested comment. */\n */");

    assert_eq!(greeter(None), class_comment);
    // A primary constructor shares the comment of its class.
    assert_eq!(greeter(Some("Greeter")), class_comment);
    assert_eq!(greeter(Some("greet")), comment(10, 10, "/** Greets. */"));
    assert_eq!(greeter(Some("bare")), None);
    assert_eq!(greeter(Some("name")), None);

    let pair = |member| documentation(&index, "org.example.Pair2", member, None);
    assert_eq!(pair(None), comment(14, 14, "/** A pair. */"));
    assert_eq!(
        pair(Some("Pair2")),
        comment(16, 16, "/** Builds a pair. */")
    );
    assert_eq!(pair(Some("left")), comment(18, 18, "/** The left side. */"));
}

#[test]
fn declaration_doc_reports_what_the_source_lookup_reports_as_unresolved() {
    let (_root, index) = documented_fixture();

    for (member, descriptor) in [(Some("undeclared"), None), (Some("take"), Some("(J)V"))] {
        let source = index
            .get_declaration_source("org.example.Documented", member, descriptor, None, None)
            .unwrap();
        let doc = index
            .get_declaration_doc("org.example.Documented", member, descriptor, None, None)
            .unwrap();
        assert!(doc.results.is_empty());
        assert_eq!(doc.unresolved, source.unresolved);
    }
    let overloads = index
        .get_declaration_doc("org.example.Documented", Some("take"), None, None, None)
        .unwrap();
    assert!(overloads.results.is_empty() && overloads.unresolved.is_empty());
    assert_eq!(overloads.ambiguous_candidates.len(), 2);
}

#[test]
fn a_class_without_a_sources_jar_is_documented_by_its_javadoc_page() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let class = member_class("org/example/Paged", &[("size", "I")], &[]);
    let missing = member_class("org/example/Missing", &[], &[]);
    write_jar(
        &base.join("demo-1.0.jar"),
        &[
            ("org/example/Paged.class", &class),
            ("org/example/Missing.class", &missing),
        ],
    );
    let page = b"<html><body><main><p>Paged documentation.</p></main></body></html>";
    write_jar(
        &base.join("demo-1.0-javadoc.jar"),
        &[("org/example/Paged.html", page)],
    );
    let index = build_index(&root, 10, 64 * 1024);

    let lookup = index
        .get_declaration_doc("org.example.Paged", None, None, None, None)
        .unwrap();
    assert_eq!(lookup.results.len(), 1);
    let result = &lookup.results[0];
    assert_eq!(result.source, DocumentationOrigin::JavadocJar);
    assert_eq!(result.entry, "org/example/Paged.html");
    assert_eq!(result.doc.as_deref(), Some("Paged documentation."));
    assert!(result.documented && !result.truncated);
    assert_eq!(
        (result.declaration_line, result.start_line, result.end_line),
        (None, None, None)
    );
    assert_eq!(result.jar.coordinate, "org.example:demo:1.0:javadoc");
    assert_eq!(result.jar.path, "org/example/demo/1.0/demo-1.0-javadoc.jar");

    for (class_name, member) in [
        ("org.example.Missing", None),
        ("org.example.Paged", Some("size")),
    ] {
        let lookup = index
            .get_declaration_doc(class_name, member, None, None, None)
            .unwrap();
        assert!(
            lookup.results.is_empty() && lookup.unresolved.is_empty(),
            "{class_name} {member:?}"
        );
    }

    let cut = build_index(&root, 10, 26);
    let lookup = cut
        .get_declaration_doc("org.example.Paged", None, None, None, None)
        .unwrap();
    assert!(lookup.results[0].truncated);
    assert_eq!(lookup.results[0].doc.as_deref(), Some("Paged"));
}

#[test]
fn a_javadoc_jar_that_links_out_of_the_artifact_directory_is_not_read() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let class = member_class("org/example/Paged", &[], &[]);
    write_jar(
        &base.join("demo-1.0.jar"),
        &[("org/example/Paged.class", &class)],
    );
    let outside = root.path().join("outside.jar");
    write_jar(&outside, &[("org/example/Paged.html", b"<p>Outside</p>")]);
    std::os::unix::fs::symlink(&outside, base.join("demo-1.0-javadoc.jar")).unwrap();
    let index = build_index(&root, 10, 64 * 1024);

    let lookup = index
        .get_declaration_doc("org.example.Paged", None, None, None, None)
        .unwrap();

    assert!(lookup.results.is_empty() && lookup.unresolved.is_empty());
}

#[test]
fn an_annotated_kotlin_primary_constructor_keeps_its_own_comment() {
    let headers = [
        "@Inject constructor",
        "@Named(\"a\") constructor",
        "@Inject internal constructor",
    ];
    for header in headers {
        for class_comment in [true, false] {
            let root = TempDir::new().unwrap();
            let base = root.path().join("org/example/demo/1.0");
            let class = member_class("org/example/Injected", &[], &[("<init>", "(I)V")]);
            write_jar(
                &base.join("demo-1.0.jar"),
                &[("org/example/Injected.class", &class)],
            );
            let class_line = if class_comment { "/** A class. */" } else { "" };
            let source = format!(
                "package org.example\n\n{class_line}\nclass Injected\n\
                 /** Builds it. */\n{header}(val x: Int)\n"
            );
            write_jar(
                &base.join("demo-1.0-sources.jar"),
                &[("org/example/Injected.kt", source.as_bytes())],
            );
            let index = build_index(&root, 10, 64 * 1024);
            let doc = |member| documentation(&index, "org.example.Injected", member, None);

            assert_eq!(
                doc(Some("Injected")),
                comment(5, 5, "/** Builds it. */"),
                "{header}"
            );
            let of_class = class_comment
                .then(|| comment(3, 3, "/** A class. */"))
                .flatten();
            assert_eq!(doc(None), of_class, "{header}");

            // Without a comment of its own the constructor has that of its class.
            write_jar(
                &base.join("demo-1.0-sources.jar"),
                &[(
                    "org/example/Injected.kt",
                    source.replace("/** Builds it. */", "").as_bytes(),
                )],
            );
            let index = build_index(&root, 10, 64 * 1024);
            assert_eq!(
                documentation(&index, "org.example.Injected", Some("Injected"), None),
                of_class,
                "{header}"
            );
        }
    }
}

#[test]
fn a_javadoc_page_is_reported_under_the_classifier_of_the_jar_that_was_read() {
    for (binary_classifier, javadoc_classifier) in [
        ("tests", "test-javadoc"),
        ("linux", "linux-javadoc"),
        ("linux", "javadoc"),
    ] {
        let root = TempDir::new().unwrap();
        let base = root.path().join("org/example/demo/1.0");
        let class = member_class("org/example/Paged", &[], &[]);
        write_jar(
            &base.join(format!("demo-1.0-{binary_classifier}.jar")),
            &[("org/example/Paged.class", &class)],
        );
        write_jar(
            &base.join(format!("demo-1.0-{javadoc_classifier}.jar")),
            &[("org/example/Paged.html", b"<p>Paged</p>")],
        );
        let index = build_index(&root, 10, 64 * 1024);

        let lookup = index
            .get_declaration_doc("org.example.Paged", None, None, None, None)
            .unwrap();

        assert_eq!(lookup.results.len(), 1, "{javadoc_classifier}");
        let jar = &lookup.results[0].jar;
        assert_eq!(jar.classifier.as_deref(), Some(javadoc_classifier));
        assert_eq!(
            jar.coordinate,
            format!("org.example:demo:1.0:{javadoc_classifier}")
        );
        assert_eq!(
            jar.path,
            format!("org/example/demo/1.0/demo-1.0-{javadoc_classifier}.jar")
        );
    }
}

#[test]
fn the_text_of_a_javadoc_page_stays_within_the_source_limit() {
    let text_within = |page: &[u8], limit: usize| {
        let root = TempDir::new().unwrap();
        let base = root.path().join("org/example/demo/1.0");
        let class = member_class("org/example/Paged", &[], &[]);
        write_jar(
            &base.join("demo-1.0.jar"),
            &[("org/example/Paged.class", &class)],
        );
        write_jar(
            &base.join("demo-1.0-javadoc.jar"),
            &[("org/example/Paged.html", page)],
        );
        let index = build_index(&root, 10, limit);
        let lookup = index
            .get_declaration_doc("org.example.Paged", None, None, None, None)
            .unwrap();
        let result = &lookup.results[0];
        (result.doc.clone(), result.truncated)
    };

    // The cut falls inside the two bytes of the second character.
    assert_eq!(
        text_within("a\u{e9}".as_bytes(), 2),
        (Some("a".to_owned()), true)
    );
    // Four ISO-8859-1 bytes in an 11-byte page decode to 12 bytes.
    assert_eq!(
        text_within(b"<p>\xe9\xe9\xe9\xe9</p>", 11),
        (Some("\u{fffd}\u{fffd}\u{fffd}".to_owned()), true)
    );
    assert_eq!(
        text_within(b"<p>\xe9</p>", 64),
        (Some("\u{fffd}".to_owned()), false)
    );
}
