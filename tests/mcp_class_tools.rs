//! The class, source and archive tools over STDIO on indexed JARs: the compiled classfile
//! corpus, multi-release variants, type hierarchies, declarations and archive limits.

mod support;

use std::collections::BTreeSet;

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{arguments, assert_no_secret_or_host_path, call, call_error, structured};
use support::project::{UNPAGED, assert_contains_all, extra_projects, repository_jar};

#[tokio::test]
async fn case_colliding_classes_are_listed_and_an_ambiguous_name_is_a_protocol_error() -> Result<()>
{
    let server = TestServer::start_with_project().await?;
    let upper = support::member_class("a/Ab", &[], &[]);
    let lower = support::member_class("a/aB", &[], &[]);
    server.replace_helper_classes(&[("a/Ab.class", &upper), ("a/aB.class", &lower)])?;
    let client = server.connect().await?;
    let project_path = server.project_path().unwrap().display().to_string();

    let found = call(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "a.ab" }),
    )
    .await?;
    let names = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["class_name"].clone())
        .collect::<Vec<_>>();
    assert_eq!(names, [json!("a.Ab"), json!("a.aB")]);

    let described = call(
        &client,
        "describe_class",
        json!({ "project_path": project_path, "class_name": "a.aB" }),
    )
    .await?;
    assert_eq!(described["results"][0]["class_name"], "a.aB");
    assert_eq!(described["results"].as_array().unwrap().len(), 1);

    for tool in [
        "describe_class",
        "get_class_source",
        "get_declaration_source",
        "get_declaration_doc",
    ] {
        let error = call_error(
            &client,
            tool,
            json!({ "project_path": project_path, "class_name": "a.ab" }),
        )
        .await;
        assert!(error.contains("-32602"), "{tool}: {error}");
        assert!(
            error.contains("ambiguous class_name") && error.contains("a.Ab, a.aB"),
            "{tool}: {error}"
        );
    }

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn resource_limits_are_visible_to_stdio_clients() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project_path = server.project_path().unwrap().display().to_string();
    for (name, value) in [
        ("MAX_JAR_ENTRIES", "1"),
        ("MAX_INDEX_ENTRIES", "1"),
        ("MAX_INDEX_NAME_BYTES", "1"),
        ("MAX_JAR_INFLATED_BYTES", "1"),
        ("MAX_INDEX_INFLATED_BYTES", "1"),
    ] {
        let (client, _) = server.connect_with_limits(&[(name, value)]).await?;
        let error = client
            .call_tool(
                CallToolRequestParams::new("search_classes").with_arguments(arguments(
                    json!({"project_path": project_path, "query": "Foo"}),
                )),
            )
            .await
            .expect_err("a limit must fail the tool rather than return partial results");
        assert!(error.to_string().contains(name), "{error}");
        client.cancel().await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_archive_limit_is_an_invalid_params_error_that_names_the_archive() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let arguments = json!({ "project_path": project, "query": "Foo" });

    let (client, _) = server
        .connect_with_limits(&[("MAX_JAR_ENTRIES", "1")])
        .await?;
    let message = call_error(&client, "search_classes", arguments).await;
    client.cancel().await?;

    assert_contains_all(
        &message,
        &[
            "-32602",
            "archive `helper-2.0.jar` exceeds `MAX_JAR_ENTRIES` (2 > 1)",
        ],
    );
    assert_no_secret_or_host_path(&Value::String(message.clone()), project);
    assert_no_secret_or_host_path(&Value::String(message), &project.canonicalize()?);
    Ok(())
}

#[tokio::test]
async fn the_index_worker_count_does_not_change_the_index() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let arguments = json!({"project_path": server.project_path().unwrap().display().to_string()});

    let (client, _) = server.connect_with_pid().await?;
    let parallel = call(&client, "index_stats", arguments.clone()).await?;
    client.cancel().await?;
    let (client, _) = server
        .connect_with_limits(&[("MAX_INDEX_WORKERS", "1")])
        .await?;
    let serial = call(&client, "index_stats", arguments).await?;
    client.cancel().await?;

    assert_eq!(parallel, serial);
    Ok(())
}

const OVERLOADS_JAVA: &str = r#"package org.example;

public class Overloads {
    /* put(long value) { */
    void put(String value) { String brace = "}"; }

    void put(
            @Deprecated int value) {
        // }
        value++;
    }

    static class Inner {
        void put(String value) {}
    }
}
"#;

const GREETER_KOTLIN: &str = r#"package org.example

class Greeter {
    fun greet(name: String) = """Hello ${ "}" } $name"""

    fun greet(times: Int): String {
        return "{".repeat(times)
    }
}
"#;

async fn declaration_lookup(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    project_path: &str,
    class_name: &str,
    member_name: &str,
    descriptor: &str,
) -> Result<Value> {
    Ok(structured(
        client
            .call_tool(
                CallToolRequestParams::new("get_declaration_source").with_arguments(arguments(
                    json!({
                        "project_path": project_path,
                        "class_name": class_name,
                        "member_name": member_name,
                        "descriptor": descriptor
                    }),
                )),
            )
            .await?,
    ))
}

#[tokio::test]
async fn declaration_source_selects_overloads_by_descriptor_through_stdio() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let put = |descriptor| ("put", descriptor);
    let overloads = support::member_class(
        "org/example/Overloads",
        &[],
        &[put("(J)V"), put("(I)V"), put("(Ljava/lang/String;)V")],
    );
    let inner = support::member_class(
        "org/example/Overloads$Inner",
        &[],
        &[put("(Ljava/lang/String;)V")],
    );
    let greeter = support::member_class(
        "org/example/Greeter",
        &[],
        &[
            ("greet", "(I)Ljava/lang/String;"),
            ("greet", "(Ljava/lang/String;)Ljava/lang/String;"),
        ],
    );
    server.replace_helper_classes(&[
        ("org/example/Overloads.class", &overloads),
        ("org/example/Overloads$Inner.class", &inner),
        ("org/example/Greeter.class", &greeter),
    ])?;
    server.replace_helper_sources(&[
        ("org/example/Overloads.java", OVERLOADS_JAVA.as_bytes()),
        ("org/example/Greeter.kt", GREETER_KOTLIN.as_bytes()),
    ])?;
    let project_path = server.project_path().unwrap().display().to_string();
    let client = server.connect().await?;
    let lookup = |class_name, member_name, descriptor| {
        declaration_lookup(&client, &project_path, class_name, member_name, descriptor)
    };
    let lines = |response: &Value| {
        assert_eq!(response["unresolved"], json!([]));
        assert_eq!(response["results"].as_array().unwrap().len(), 1);
        let result = &response["results"][0];
        assert_eq!(result["truncated"], false);
        (result["start_line"].clone(), result["end_line"].clone())
    };

    let integer = lookup("org.example.Overloads", "put", "(I)V").await?;
    assert_eq!(lines(&integer), (json!(7), json!(11)));
    assert!(
        integer["results"][0]["source"]
            .as_str()
            .unwrap()
            .starts_with("    void put(\n            @Deprecated int value) {")
    );
    let string = lookup("org.example.Overloads", "put", "(Ljava/lang/String;)V").await?;
    assert_eq!(lines(&string), (json!(5), json!(5)));
    let nested = lookup(
        "org.example.Overloads$Inner",
        "put",
        "(Ljava/lang/String;)V",
    )
    .await?;
    assert_eq!(lines(&nested), (json!(14), json!(14)));
    let kotlin_text = lookup(
        "org.example.Greeter",
        "greet",
        "(Ljava/lang/String;)Ljava/lang/String;",
    )
    .await?;
    assert_eq!(lines(&kotlin_text), (json!(4), json!(4)));
    let kotlin_count = lookup("org.example.Greeter", "greet", "(I)Ljava/lang/String;").await?;
    assert_eq!(lines(&kotlin_count), (json!(6), json!(8)));

    let unproven = lookup("org.example.Overloads", "put", "(J)V").await?;
    assert_eq!(unproven["results"], json!([]));
    assert_eq!(unproven["ambiguous_candidates"], json!([]));
    assert_eq!(
        unproven["unresolved"],
        json!([{
            "class_name": "org.example.Overloads",
            "kind": "method",
            "name": "put",
            "descriptor": "(J)V",
            "source_jar": unproven["unresolved"][0]["source_jar"].clone(),
            "entry": "org/example/Overloads.java",
            "reason": "unproven",
            "candidate_lines": [5, 7],
            "truncated": false
        }])
    );
    assert_eq!(
        unproven["unresolved"][0]["source_jar"]["coordinate"],
        "org.libs:helper:2.0:sources"
    );
    client.cancel().await?;

    // The limit cuts the source inside the body of `put(int)`; the slice ends at the last
    // code token that was read.
    let limit = OVERLOADS_JAVA.find("value++").unwrap().to_string();
    let (truncated_client, _) = server
        .connect_with_limits(&[("MAX_SOURCE_BYTES", limit.as_str())])
        .await?;
    let truncated = declaration_lookup(
        &truncated_client,
        &project_path,
        "org.example.Overloads",
        "put",
        "(I)V",
    )
    .await?;
    let result = &truncated["results"][0];
    assert_eq!(result["truncated"], true);
    assert_eq!(
        (&result["start_line"], &result["end_line"]),
        (&json!(7), &json!(8))
    );
    assert!(
        result["source"]
            .as_str()
            .unwrap()
            .ends_with("@Deprecated int value) {")
    );
    truncated_client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn source_search_reports_truncated_sources_with_and_without_matches() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    server.replace_helper_sources(&[
        (
            "org/example/Foo.java",
            b"package org.example; public class Foo { int scoped = 2; }",
        ),
        (
            "org/example/Resource.java",
            b"class Resource { int marker; }",
        ),
    ])?;
    let project_path = server.project_path().unwrap().display().to_string();
    let search = |limit: &'static str, query: &'static str, case_sensitive: bool| {
        let project_path = project_path.clone();
        let server = &server;
        async move {
            let (client, _) = server
                .connect_with_limits(&[("MAX_SOURCE_BYTES", limit)])
                .await?;
            let result = client
                .call_tool(
                    CallToolRequestParams::new("search_source").with_arguments(arguments(json!({
                        "project_path": project_path,
                        "query": query,
                        "case_sensitive": case_sensitive,
                    }))),
                )
                .await?;
            client.cancel().await?;
            Ok::<_, anyhow::Error>(structured(result))
        }
    };

    // Foo.java (57 bytes) and Resource.java (30 bytes) both fit in 64 bytes.
    let complete = search("64", "no-such-text", false).await?;
    assert_eq!(complete["results"], json!([]));
    assert_eq!(complete["incomplete"], false);

    // At 24 bytes Resource.java ends inside "marker", so nothing matches.
    let after_limit = search("24", "marker", false).await?;
    assert_eq!(after_limit["results"], json!([]));
    assert_eq!(after_limit["incomplete"], true);

    // A match in a fully read source does not hide the truncated Foo.java.
    let mixed = search("40", "marker", false).await?;
    let matches = mixed["results"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "{mixed}");
    assert_eq!(matches[0]["truncated"], false);
    // The match shares its sources JAR with the truncated Foo.java.
    assert_eq!(matches[0]["incomplete"], true);
    assert_eq!(mixed["incomplete"], true);

    // Letter case is ignored unless the request asks to match it.
    let folded = search("64", "MARKER", false).await?;
    assert_eq!(folded["results"].as_array().unwrap().len(), 1, "{folded}");
    let exact = search("64", "MARKER", true).await?;
    assert_eq!(exact["results"], json!([]));
    Ok(())
}

#[test]
fn resource_limit_configuration_rejects_unbounded_values() {
    for name in [
        "MAX_XML_BYTES",
        "MAX_JAR_ENTRIES",
        "MAX_INDEX_ENTRIES",
        "MAX_INDEX_NAME_BYTES",
        "MAX_JAR_INFLATED_BYTES",
        "MAX_INDEX_INFLATED_BYTES",
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_maven-mcp"))
            .env(name, usize::MAX.to_string())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(name));
    }
}

#[tokio::test]
async fn classfile_tools_agree_on_the_effective_multi_release_variant() -> Result<()> {
    let server = TestServer::start_with_multi_release_project().await?;
    let project_path = server.project_path().unwrap().display().to_string();
    let client = server.connect().await?;
    let call = |tool: &'static str, extra: Value| {
        let mut arguments = arguments(extra);
        arguments.insert("project_path".to_owned(), json!(project_path));
        let client = &client;
        async move {
            Ok::<_, anyhow::Error>(structured(
                client
                    .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
                    .await?,
            ))
        }
    };
    let count = |value: &Value| value["results"].as_array().map_or(0, Vec::len);

    let described = call(
        "describe_class",
        json!({"class_name": "org.mr.Shape", "jar": "org.libs:multi-release:1.0"}),
    )
    .await?;
    assert_eq!(count(&described), 1);
    let shape = &described["results"][0];
    assert_eq!(shape["super_class"], "java.lang.Number");
    let fields = shape["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0]["name"], "java17x");

    let hierarchy = |parent: &'static str, jar: &'static str| {
        call(
            "search_type_hierarchy",
            json!({"type_name": parent, "jar": jar}),
        )
    };
    assert_eq!(
        count(&hierarchy("java.lang.Number", "org.libs:multi-release:1.0").await?),
        1
    );
    let object_children = hierarchy("java.lang.Object", "org.libs:multi-release:1.0").await?;
    assert_eq!(
        object_children["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["type_name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["org.mr.VersionOnly"]
    );

    for (query, expected) in [("java17x", 1), ("java11x", 0), ("baseval", 0)] {
        let members = call(
            "search_class_members",
            json!({"query": query, "jar": "org.libs:multi-release:1.0"}),
        )
        .await?;
        assert_eq!(count(&members), expected, "member query {query}");
    }

    let references = call(
        "search_class_references",
        json!({
            "class_name": "org.mr.Shape",
            "direction": "outbound",
            "kind": "class",
            "jar": "org.libs:multi-release:1.0"
        }),
    )
    .await?;
    let targets = references["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reference| reference["target_owner"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(targets.contains(&"java.lang.Number"), "{targets:?}");
    assert!(!targets.contains(&"java.lang.Object"), "{targets:?}");

    let listed = call(
        "list_jar_classes",
        json!({"jar": "org.libs:multi-release:1.0"}),
    )
    .await?;
    assert_eq!(
        listed["results"][0]["classes"],
        json!(["org.mr.Shape", "org.mr.VersionOnly"])
    );

    let diff = call(
        "compare_artifact_api",
        json!({
            "group_id": "org.libs",
            "artifact_id": "multi-release",
            "previous_version": "1.0",
            "current_version": "2.0"
        }),
    )
    .await?;
    assert_eq!(diff["added_classes"], json!([]));
    assert_eq!(diff["removed_classes"], json!(["org.mr.VersionOnly"]));
    let changed = &diff["changed_classes"][0];
    assert_eq!(changed["class_name"], "org.mr.Shape");
    assert_eq!(changed["previous_super_class"], "java.lang.Number");
    assert_eq!(changed["current_super_class"], "java.lang.Object");
    assert_eq!(changed["removed_members"], json!(["field:java17x:I"]));
    assert_eq!(changed["added_members"], json!(["field:baseval:I"]));

    // Control: no `Multi-Release: true` manifest, so every versioned entry is ignored.
    let plain = call(
        "describe_class",
        json!({"class_name": "org.mr.Shape", "jar": "org.libs:plain-release:1.0"}),
    )
    .await?;
    assert_eq!(plain["results"][0]["super_class"], "java.lang.Object");
    assert_eq!(plain["results"][0]["fields"][0]["name"], "baseval");
    assert_eq!(
        count(&hierarchy("java.lang.Number", "org.libs:plain-release:1.0").await?),
        0
    );
    let version_only = call(
        "describe_class",
        json!({"class_name": "org.mr.VersionOnly", "jar": "org.libs:plain-release:1.0"}),
    )
    .await?;
    assert_eq!(count(&version_only), 0);

    client.cancel().await?;
    Ok(())
}

/// Wide, deep, diamond and cyclic hierarchies in one project index: the public
/// `search_type_hierarchy` responses over real STDIO carry the documented depth, path, relation
/// and ordering semantics, and the cycle and the diamond neither loop nor duplicate beyond the
/// distinct child-to-parent edges.
#[tokio::test]
async fn type_hierarchy_search_reports_wide_deep_diamond_and_cyclic_graphs() -> Result<()> {
    const WIDE: usize = 12;
    const DEEP: usize = 12;
    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 1)?;
    let project = projects[0].clone();
    let wide = (0..WIDE)
        .map(|child| format!("org/t/Wide{child:02}"))
        .collect::<Vec<_>>();
    let deep = (0..DEEP)
        .map(|level| format!("org/t/Deep{level:02}"))
        .collect::<Vec<_>>();
    let mut classes = wide
        .iter()
        .map(|name| (name.as_str(), "org/t/WideRoot", &[][..]))
        .collect::<Vec<_>>();
    classes.extend(deep.iter().enumerate().map(|(level, name)| {
        let parent = if level == 0 {
            "org/t/DeepRoot"
        } else {
            deep[level - 1].as_str()
        };
        (name.as_str(), parent, &[][..])
    }));
    classes.extend([
        ("org/t/Left", "java/lang/Object", &["org/t/Top"][..]),
        ("org/t/Right", "java/lang/Object", &["org/t/Top"][..]),
        ("org/t/Bottom", "org/t/Left", &["org/t/Right"][..]),
        ("org/t/CycleA", "org/t/CycleB", &[][..]),
        ("org/t/CycleB", "org/t/CycleA", &[][..]),
    ]);
    let hierarchy = repository_jar(&project, "hierarchy");
    support::write_hierarchy_jar(&hierarchy, &classes)?;
    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha"), hierarchy])?;
    let client = server.connect().await?;
    let project_path = project.display().to_string();
    let search = |type_name: &str, transitive: bool, limit: Option<usize>| {
        let mut arguments = json!({
            "project_path": project_path,
            "type_name": type_name,
            "transitive": transitive,
        });
        if let Some(limit) = limit {
            arguments["limit"] = json!(limit);
        }
        call(&client, "search_type_hierarchy", arguments)
    };
    let summary = |response: &Value| {
        response["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|found| {
                (
                    found["type_name"].as_str().unwrap().to_owned(),
                    found["depth"].as_u64().unwrap(),
                    found["relation"].as_str().unwrap().to_owned(),
                    found["path"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|node| node.as_str().unwrap())
                        .collect::<Vec<_>>()
                        .join(">"),
                )
            })
            .collect::<Vec<_>>()
    };

    let wide_found = summary(&search("org.t.WideRoot", true, None).await?);
    assert_eq!(wide_found.len(), WIDE);
    assert_eq!(wide_found[0].0, "org.t.Wide00");
    assert_eq!(wide_found[WIDE - 1].0, "org.t.Wide11");
    assert!(
        wide_found
            .iter()
            .all(|found| found.1 == 1 && found.2 == "extends")
    );

    let deep_found = summary(&search("org.t.DeepRoot", true, None).await?);
    assert_eq!(deep_found.len(), DEEP);
    assert_eq!(deep_found[DEEP - 1].1, DEEP as u64);
    assert_eq!(deep_found[DEEP - 1].3.split('>').count(), DEEP + 1);
    assert_eq!(
        summary(&search("org.t.DeepRoot", false, None).await?).len(),
        1
    );
    assert_eq!(
        summary(&search("org.t.DeepRoot", true, Some(3)).await?),
        deep_found[..3]
    );

    let diamond = summary(&search("org.t.Top", true, None).await?);
    assert_eq!(
        diamond,
        vec![
            (
                "org.t.Left".to_owned(),
                1,
                "implements".to_owned(),
                "org.t.Top>org.t.Left".to_owned()
            ),
            (
                "org.t.Right".to_owned(),
                1,
                "implements".to_owned(),
                "org.t.Top>org.t.Right".to_owned()
            ),
            (
                "org.t.Bottom".to_owned(),
                2,
                "extends".to_owned(),
                "org.t.Top>org.t.Left>org.t.Bottom".to_owned()
            ),
            (
                "org.t.Bottom".to_owned(),
                2,
                "implements".to_owned(),
                "org.t.Top>org.t.Right>org.t.Bottom".to_owned()
            ),
        ]
    );

    let cycle = summary(&search("org.t.CycleA", true, None).await?);
    assert_eq!(
        cycle,
        vec![(
            "org.t.CycleB".to_owned(),
            1,
            "extends".to_owned(),
            "org.t.CycleA>org.t.CycleB".to_owned()
        )]
    );
    client.cancel().await?;
    Ok(())
}

/// Class names of one corpus JAR with their direct parents, written by hand from the sources
/// below `tests/fixtures/classfiles/sources/`.
type CorpusClasses = Vec<(&'static str, Vec<(&'static str, &'static str)>)>;

fn java_corpus_classes(release: u32) -> CorpusClasses {
    const OBJECT: (&str, &str) = ("java.lang.Object", "extends");
    const ANNOTATION: (&str, &str) = ("java.lang.annotation.Annotation", "implements");
    const RECORD: (&str, &str) = ("java.lang.Record", "extends");
    const SHAPE: (&str, &str) = ("org.corpus.Shape", "implements");
    const OPERATION: (&str, &str) = ("org.corpus.Operation", "extends");
    let mut classes: CorpusClasses = vec![
        ("org.corpus.Annotated", vec![OBJECT]),
        ("org.corpus.Anonymous", vec![OBJECT]),
        (
            "org.corpus.Anonymous$1",
            vec![OBJECT, ("java.lang.Runnable", "implements")],
        ),
        (
            "org.corpus.Box",
            vec![OBJECT, ("java.lang.Comparable", "implements")],
        ),
        ("org.corpus.ClassTag", vec![OBJECT, ANNOTATION]),
        (
            "org.corpus.EnglishGreeter",
            vec![OBJECT, ("org.corpus.Greeter", "implements")],
        ),
        ("org.corpus.Greeter", vec![OBJECT]),
        ("org.corpus.Lambdas", vec![OBJECT]),
        ("org.corpus.Operation", vec![("java.lang.Enum", "extends")]),
        ("org.corpus.Operation$1", vec![OPERATION]),
        ("org.corpus.Operation$2", vec![OPERATION]),
        ("org.corpus.Outer", vec![OBJECT]),
        ("org.corpus.Outer$Inner", vec![OBJECT]),
        ("org.corpus.Outer$Inner$Deepest", vec![OBJECT]),
        ("org.corpus.Outer$StaticNested", vec![OBJECT]),
        ("org.corpus.RuntimeTag", vec![OBJECT, ANNOTATION]),
        ("org.corpus.SourceTag", vec![OBJECT, ANNOTATION]),
    ];
    if release >= 17 {
        classes.extend([
            ("org.corpus.Circle", vec![RECORD, SHAPE]),
            (
                "org.corpus.Point",
                vec![RECORD, ("java.io.Serializable", "implements")],
            ),
            ("org.corpus.Shape", vec![OBJECT]),
            ("org.corpus.Square", vec![OBJECT, SHAPE]),
        ]);
    }
    if release >= 21 {
        classes.push(("org.corpus.ShapeDescriber", vec![OBJECT]));
    }
    classes.sort_unstable();
    classes
}

fn kotlin_corpus_classes() -> CorpusClasses {
    const OBJECT: (&str, &str) = ("java.lang.Object", "extends");
    const ANIMAL: (&str, &str) = ("org.corpus.kotlin.Animal", "implements");
    vec![
        ("org.corpus.kotlin.Animal", vec![OBJECT]),
        ("org.corpus.kotlin.Cat", vec![OBJECT, ANIMAL]),
        ("org.corpus.kotlin.Dog", vec![OBJECT, ANIMAL]),
        ("org.corpus.kotlin.Person", vec![OBJECT]),
        ("org.corpus.kotlin.StringsKt", vec![OBJECT]),
    ]
}

/// Lets the corpus classfiles through the fixture's small `MAX_SOURCE_BYTES` and returns whole
/// results instead of result pages.
const CORPUS_LIMITS: [(&str, &str); 3] = [
    ("MAX_RESULTS", "500"),
    ("MAX_SOURCE_BYTES", "65536"),
    UNPAGED,
];

#[tokio::test]
async fn every_compiled_corpus_class_is_listed_described_and_linked() -> Result<()> {
    let server = TestServer::start_with_classfile_corpus_project().await?;
    let project = server.project_path().unwrap().display().to_string();
    let (client, _) = server.connect_with_limits(&CORPUS_LIMITS).await?;

    let stats = call(&client, "index_stats", json!({"project_path": project})).await?;
    assert_eq!(stats["jar_count"], 5, "{stats}");
    assert_eq!(stats["class_count"], 17 + 21 + 22 + 22 + 5, "{stats}");
    assert_eq!(stats["skipped_classes"], 0, "{stats}");
    assert_eq!(stats["duplicate_entries"], 0, "{stats}");
    assert_eq!(stats["unaddressable_entries"], 0, "{stats}");

    let jars = [(8, 52), (17, 61), (21, 65), (25, 69)]
        .map(|(release, major)| {
            (
                format!("org.corpus:corpus-java:{release}"),
                major,
                java_corpus_classes(release),
            )
        })
        .into_iter()
        .chain([(
            "org.corpus:corpus-kotlin:1.0".to_owned(),
            52,
            kotlin_corpus_classes(),
        )]);
    for (jar, major, classes) in jars {
        let listed = call(
            &client,
            "list_jar_classes",
            json!({"project_path": project, "jar": jar}),
        )
        .await?;
        let expected = classes.iter().map(|(name, _)| *name).collect::<Vec<_>>();
        assert_eq!(listed["results"][0]["classes"], json!(expected), "{jar}");

        let mut children = std::collections::BTreeMap::<&str, BTreeSet<(String, String)>>::new();
        for (class_name, parents) in &classes {
            let described = call(
                &client,
                "describe_class",
                json!({"project_path": project, "class_name": class_name, "jar": jar}),
            )
            .await?;
            let results = described["results"].as_array().unwrap();
            assert_eq!(results.len(), 1, "{jar} {class_name}: {described}");
            assert_eq!(results[0]["class_name"], *class_name, "{jar}");
            assert_eq!(
                results[0]["class_file_version"], major,
                "{jar} {class_name}"
            );

            let references = call(
                &client,
                "search_class_references",
                json!({
                    "project_path": project,
                    "class_name": class_name,
                    "direction": "outbound",
                    "jar": jar,
                }),
            )
            .await?;
            let references = references["results"].as_array().unwrap();
            assert!(!references.is_empty(), "{jar} {class_name}");
            assert!(
                references
                    .iter()
                    .all(|reference| reference["source_class"] == *class_name),
                "{jar} {class_name}"
            );

            for (parent, relation) in parents {
                children
                    .entry(*parent)
                    .or_default()
                    .insert(((*class_name).to_owned(), (*relation).to_owned()));
            }
        }

        for (parent, expected) in children {
            let found = call(
                &client,
                "search_type_hierarchy",
                json!({"project_path": project, "type_name": parent, "jar": jar}),
            )
            .await?;
            let found = found["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|result| {
                    (
                        result["type_name"].as_str().unwrap().to_owned(),
                        result["relation"].as_str().unwrap().to_owned(),
                    )
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(found, expected, "{jar} {parent}");
        }
    }
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn compiled_corpus_constructs_keep_their_classfile_facts() -> Result<()> {
    let server = TestServer::start_with_classfile_corpus_project().await?;
    let project = server.project_path().unwrap().display().to_string();
    let (client, _) = server.connect_with_limits(&CORPUS_LIMITS).await?;

    // Who refers to a class: lambdas, records, type switches, nest members and Kotlin checks.
    for (release, target, source) in [
        (
            8,
            "java.lang.invoke.LambdaMetafactory",
            "org.corpus.Lambdas",
        ),
        (
            25,
            "java.lang.invoke.LambdaMetafactory",
            "org.corpus.Lambdas",
        ),
        (17, "java.lang.runtime.ObjectMethods", "org.corpus.Point"),
        (
            21,
            "java.lang.runtime.SwitchBootstraps",
            "org.corpus.ShapeDescriber",
        ),
        (25, "org.corpus.Circle", "org.corpus.ShapeDescriber"),
        (8, "org.corpus.Outer", "org.corpus.Outer$Inner$Deepest"),
        (25, "org.corpus.Outer", "org.corpus.Outer$Inner$Deepest"),
    ] {
        let jar = format!("org.corpus:corpus-java:{release}");
        let found = call(
            &client,
            "search_class_references",
            json!({
                "project_path": project,
                "class_name": target,
                "direction": "inbound",
                "jar": jar,
            }),
        )
        .await?;
        assert!(
            found["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reference| reference["source_class"] == source),
            "{jar} {source} -> {target}: {found}"
        );
    }
    let intrinsics = call(
        &client,
        "search_class_references",
        json!({
            "project_path": project,
            "class_name": "kotlin.jvm.internal.Intrinsics",
            "direction": "inbound",
        }),
    )
    .await?;
    let callers = intrinsics["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reference| reference["source_class"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert!(
        callers.contains("org.corpus.kotlin.Person")
            && callers.contains("org.corpus.kotlin.StringsKt"),
        "{intrinsics}"
    );

    let describe = |class_name: &'static str| {
        let arguments = json!({
            "project_path": project,
            "class_name": class_name,
            "jar": "org.corpus:corpus-java:25",
        });
        let client = &client;
        async move {
            let described = call(client, "describe_class", arguments).await?;
            Ok::<_, anyhow::Error>(described["results"][0].clone())
        }
    };
    let generic = describe("org.corpus.Box").await?;
    assert_eq!(
        generic["generic_signature"],
        "<T::Ljava/lang/Comparable<TT;>;>Ljava/lang/Object;Ljava/lang/Comparable<Lorg/corpus/Box<TT;>;>;",
        "{generic}"
    );
    let annotated = describe("org.corpus.Annotated").await?;
    let annotations = annotated["annotations"].to_string();
    assert!(
        annotations.contains("org.corpus.RuntimeTag")
            && annotations.contains("org.corpus.ClassTag")
            && !annotations.contains("SourceTag"),
        "{annotated}"
    );
    let operation = describe("org.corpus.Operation").await?;
    assert!(
        operation["modifiers"]
            .as_array()
            .unwrap()
            .contains(&json!("enum")),
        "{operation}"
    );

    // `module-info` is no listed class, but its services are indexed.
    for release in [17, 21, 25] {
        let providers = call(
            &client,
            "search_providers",
            json!({
                "project_path": project,
                "service": "org.corpus.Greeter",
                "jar": format!("org.corpus:corpus-java:{release}"),
            }),
        )
        .await?;
        let facts = providers["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fact| {
                (
                    fact["descriptor_kind"].as_str().unwrap(),
                    fact["provider"].as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            facts,
            [
                ("module_uses", None),
                ("module_provides", Some("org.corpus.EnglishGreeter")),
            ],
            "{release}: {providers}"
        );
    }
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_corrupt_classfile_is_reported_as_a_skipped_class() -> Result<()> {
    let server = TestServer::start_with_corrupt_classfile_project().await?;
    let project = server.project_path().unwrap().display().to_string();
    let (client, _) = server.connect_with_limits(&CORPUS_LIMITS).await?;

    let stats = call(&client, "index_stats", json!({"project_path": project})).await?;
    assert_eq!(stats["skipped_classes"], 1, "{stats}");
    assert_eq!(stats["class_count"], 2, "{stats}");

    // The class is still listed by its entry name; only its classfile facts are missing.
    let listed = call(
        &client,
        "list_jar_classes",
        json!({"project_path": project, "jar": "org.corpus:corpus-corrupt:1.0"}),
    )
    .await?;
    assert_eq!(
        listed["results"][0]["classes"],
        json!(["org.corpus.Box", "org.corpus.Greeter"])
    );
    let children = call(
        &client,
        "search_type_hierarchy",
        json!({"project_path": project, "type_name": "java.lang.Object"}),
    )
    .await?;
    assert_eq!(children["results"].as_array().unwrap().len(), 1);
    assert_eq!(children["results"][0]["type_name"], "org.corpus.Greeter");

    let refreshed = call(
        &client,
        "refresh_maven_project",
        json!({"project_path": project}),
    )
    .await?;
    assert_eq!(refreshed["index"]["skipped_classes"], 1, "{refreshed}");
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn classes_above_the_size_limit_are_counted_by_stats_and_diagnosis() -> Result<()> {
    let server = TestServer::start_with_api_corpus_project().await?;
    let project = server.project_path().unwrap().display().to_string();
    // The fixture's `MAX_SOURCE_BYTES` of 1024 excludes the three records of the corpus API.
    let (client, _) = server.connect_with_limits(&[UNPAGED]).await?;

    let stats = call(&client, "index_stats", json!({"project_path": project})).await?;
    assert_eq!(stats["skipped_oversized_classes"], 3, "{stats}");
    assert_eq!(stats["skipped_classes"], 3, "{stats}");

    let health = call(
        &client,
        "diagnose_artifact",
        json!({"project_path": project, "coordinate": "org.corpus:corpus-api:1"}),
    )
    .await?;
    let jar = health["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["file_name"] == "corpus-api-1.jar")
        .unwrap();
    assert_eq!(jar["skipped_oversized_classes"], 3, "{health}");
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn each_jar_is_diagnosed_under_its_own_archive_budget() -> Result<()> {
    let server = TestServer::start_with_api_corpus_project().await?;
    let project = server.project_path().unwrap().display().to_string();
    let directory = server
        .project_path()
        .unwrap()
        .join("execution-repository/org/corpus/corpus-api/1");
    std::fs::copy(
        directory.join("corpus-api-1.jar"),
        directory.join("corpus-api-1-tests.jar"),
    )?;
    // Each copy has 15 archive entries: either one fits the budget, both together do not.
    let (client, _) = server
        .connect_with_limits(&[UNPAGED, ("MAX_INDEX_ENTRIES", "20")])
        .await?;

    let health = call(
        &client,
        "diagnose_artifact",
        json!({"project_path": project, "coordinate": "org.corpus:corpus-api:1"}),
    )
    .await?;
    let counts = health["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|file| file["kind"] == "jar")
        .map(|file| {
            (
                file["file_name"].as_str().unwrap(),
                file["skipped_oversized_classes"].as_u64(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        counts,
        [
            ("corpus-api-1-tests.jar", Some(3)),
            ("corpus-api-1.jar", Some(3)),
        ],
        "{health}"
    );
    client.cancel().await?;
    Ok(())
}

const DOCUMENTED_JAVA: &str = r#"package org.example;

/** A documented class. */
public class Documented {
    /**
     * Takes a number.
     */
    public void put(int value) {}

    public void put(String value) {}
}
"#;

#[tokio::test]
async fn declaration_doc_returns_the_comment_of_a_class_and_of_a_selected_overload() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let documented = support::member_class(
        "org/example/Documented",
        &[],
        &[("put", "(I)V"), ("put", "(Ljava/lang/String;)V")],
    );
    server.replace_helper_classes(&[("org/example/Documented.class", &documented)])?;
    server
        .replace_helper_sources(&[("org/example/Documented.java", DOCUMENTED_JAVA.as_bytes())])?;
    let project_path = server.project_path().unwrap().display().to_string();
    let client = server.connect().await?;
    let doc = |member: Option<(&str, &str)>| {
        let mut request = json!({
            "project_path": project_path,
            "class_name": "org.example.Documented"
        });
        if let Some((name, descriptor)) = member {
            request["member_name"] = json!(name);
            request["descriptor"] = json!(descriptor);
        }
        call(&client, "get_declaration_doc", request)
    };

    let class = doc(None).await?;
    assert_eq!(class["results"][0]["doc"], "/** A documented class. */");
    assert_eq!(class["results"][0]["start_line"], 3);
    assert_eq!(class["results"][0]["end_line"], 3);

    let method = doc(Some(("put", "(I)V"))).await?;
    let result = &method["results"][0];
    assert_eq!(result["source"], "sources_jar");
    assert_eq!(result["documented"], true);
    assert_eq!(result["doc"], "/**\n     * Takes a number.\n     */");
    assert_eq!(
        (
            &result["start_line"],
            &result["end_line"],
            &result["declaration_line"]
        ),
        (&json!(5), &json!(7), &json!(8))
    );
    assert_eq!(result["jar"]["coordinate"], "org.libs:helper:2.0:sources");

    let undocumented = doc(Some(("put", "(Ljava/lang/String;)V"))).await?;
    let result = &undocumented["results"][0];
    assert_eq!(result["documented"], false);
    assert_eq!(result.get("doc"), None);
    assert_eq!(result.get("start_line"), None);
    assert_eq!(result["declaration_line"], 10);

    let unproven = doc(Some(("put", "(J)V"))).await?;
    assert_eq!(unproven["results"], json!([]));
    assert_eq!(unproven["unresolved"], json!([]));
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn declaration_doc_reads_the_javadoc_jar_only_without_a_sources_jar() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let artifact = project.join("execution-repository/org/libs/helper/2.0");
    support::write_jar(
        &artifact.join("helper-2.0-javadoc.jar"),
        &[(
            "org/example/Foo.html",
            b"<html><body><main><h1>Class Foo</h1><p>From the page.</p></main></body></html>",
        )],
    )?;
    let request = json!({
        "project_path": project.display().to_string(),
        "class_name": "org.example.Foo"
    });
    let client = server.connect().await?;

    let with_sources = call(&client, "get_declaration_doc", request.clone()).await?;
    assert_eq!(with_sources["results"][0]["source"], "sources_jar");

    std::fs::remove_file(artifact.join("helper-2.0-sources.jar"))?;
    let without_sources = call(&client, "get_declaration_doc", request.clone()).await?;
    let result = &without_sources["results"][0];
    assert_eq!(result["source"], "javadoc_jar");
    assert_eq!(result["doc"], "Class Foo\nFrom the page.");
    assert_eq!(result["entry"], "org/example/Foo.html");
    assert_eq!(result["jar"]["coordinate"], "org.libs:helper:2.0:javadoc");
    client.cancel().await?;

    let (limited, _) = server
        .connect_with_limits(&[
            ("MAX_SOURCE_BYTES", "65536"),
            ("MAX_JAR_INFLATED_BYTES", "4096"),
        ])
        .await?;
    support::write_jar(
        &artifact.join("helper-2.0-javadoc.jar"),
        &[("org/example/Foo.html", &[b'a'; 8192])],
    )?;
    let error = call_error(&limited, "get_declaration_doc", request).await;
    assert_contains_all(
        &error,
        &[
            "-32602",
            "archive `helper-2.0-javadoc.jar` exceeds `MAX_JAR_INFLATED_BYTES`",
        ],
    );
    limited.cancel().await?;
    Ok(())
}
