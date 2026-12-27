//! Exact-limit and one-over cases of `MAX_RESULTS`, `MAX_SOURCE_BYTES` and
//! `MAX_MAVEN_OUTPUT_BYTES` over STDIO.

mod support;

use anyhow::{Context, Result};
use serde_json::json;
use support::TestServer;
use support::calls::{Client, call};

const MAX_RESULTS: usize = 3;
const BYTE_LIMIT: usize = 512;
const HEAD: &str = "class Foo {} // ";

/// Content around [`BYTE_LIMIT`] and what a byte limit keeps of it.
struct Boundary {
    label: &'static str,
    content: String,
    /// The longest prefix of `content` of whole characters within the limit.
    kept: String,
}

impl Boundary {
    fn truncated(&self) -> bool {
        self.content.len() > BYTE_LIMIT
    }
}

/// A line of `length` ASCII bytes.
fn ascii(length: usize) -> String {
    format!("{HEAD}{}", "a".repeat(length - HEAD.len()))
}

fn boundaries() -> [Boundary; 4] {
    let whole = |label, content: String| Boundary {
        label,
        kept: content.clone(),
        content,
    };
    [
        whole("exactly the limit", ascii(BYTE_LIMIT)),
        Boundary {
            label: "one byte over the limit",
            content: ascii(BYTE_LIMIT + 1),
            kept: ascii(BYTE_LIMIT),
        },
        whole(
            "a multibyte character ending at the limit",
            format!("{}é", ascii(BYTE_LIMIT - 2)),
        ),
        Boundary {
            label: "a multibyte character across the limit",
            content: format!("{}é", ascii(BYTE_LIMIT - 1)),
            kept: ascii(BYTE_LIMIT - 1),
        },
    ]
}

async fn connect(server: &TestServer, name: &str, value: usize) -> Result<Client> {
    let value = value.to_string();
    let (client, _) = server.connect_with_limits(&[(name, &value)]).await?;
    Ok(client)
}

#[tokio::test]
async fn a_limit_above_max_results_returns_exactly_max_results_items() -> Result<()> {
    for total in [MAX_RESULTS, MAX_RESULTS + 1] {
        let server = TestServer::start_with_project().await?;
        let project = server.project_path().context("fixture project")?;
        let classes: Vec<String> = (0..total)
            .map(|index| format!("org/example/Match{index}"))
            .collect();
        support::write_class_jar(
            &project.join("execution-repository/org/libs/helper/2.0/helper-2.0.jar"),
            &classes,
        )?;
        // The fixture already has `FooTest`.
        for index in 1..total {
            std::fs::write(
                project.join(format!("src/test/java/org/example/Case{index}Test.java")),
                format!("package org.example; class Case{index}Test {{}}"),
            )?;
        }
        let client = connect(&server, "MAX_RESULTS", MAX_RESULTS).await?;
        let project_path = project.display().to_string();

        let classes = call(
            &client,
            "search_classes",
            json!({ "project_path": project_path, "query": "Match", "limit": 100 }),
        )
        .await?;
        assert_eq!(
            classes["results"].as_array().map(Vec::len),
            Some(MAX_RESULTS),
            "{total} classes: {classes}"
        );

        let tests = call(
            &client,
            "list_maven_test_classes",
            json!({ "project_path": project_path, "limit": 100 }),
        )
        .await?;
        assert_eq!(
            tests["results"].as_array().map(Vec::len),
            Some(MAX_RESULTS),
            "{total} test classes: {tests}"
        );
        assert_eq!(tests["truncated"], total > MAX_RESULTS, "{tests}");
        client.cancel().await?;
    }
    Ok(())
}

#[tokio::test]
async fn max_source_bytes_keeps_whole_sources_and_cuts_longer_ones() -> Result<()> {
    let class = support::member_class("org/example/Foo", &[], &[]);
    for case in boundaries() {
        let server = TestServer::start_with_project().await?;
        server.replace_helper_classes(&[
            ("org/example/Foo.class", &class),
            ("boundary.txt", case.content.as_bytes()),
        ])?;
        server.replace_helper_sources(&[("org/example/Foo.java", case.content.as_bytes())])?;
        let client = connect(&server, "MAX_SOURCE_BYTES", BYTE_LIMIT).await?;
        let project_path = server
            .project_path()
            .context("fixture project")?
            .display()
            .to_string();
        let label = case.label;

        let found = call(
            &client,
            "get_class_source",
            json!({ "project_path": project_path, "class_name": "org.example.Foo" }),
        )
        .await?;
        let source = &found["results"][0];
        assert_eq!(source["truncated"], case.truncated(), "{label}: {found}");
        assert_eq!(source["source"], case.kept, "{label}");

        let found = call(
            &client,
            "get_jar_entry",
            json!({ "project_path": project_path, "jar": "helper-2.0.jar", "entry": "boundary.txt" }),
        )
        .await?;
        let entry = &found["results"][0];
        assert_eq!(entry["content_kind"], "text", "{label}: {found}");
        assert_eq!(entry["text"], case.kept, "{label}");
        assert_eq!(entry["truncated"], case.truncated(), "{label}");
        assert_eq!(entry["original_size"], case.content.len(), "{label}");

        let found = call(
            &client,
            "search_source",
            json!({ "project_path": project_path, "query": "class Foo" }),
        )
        .await?;
        let matched = &found["results"][0];
        assert_eq!(matched["context"], case.kept, "{label}: {found}");
        assert_eq!(matched["truncated"], case.truncated(), "{label}");
        assert_eq!(found["incomplete"], case.truncated(), "{label}");
        assert_eq!(found["scanned_bytes"], case.kept.len(), "{label}");
        client.cancel().await?;
    }
    Ok(())
}

#[tokio::test]
async fn max_source_bytes_cuts_a_declaration_at_a_whole_character() -> Result<()> {
    let class = support::member_class("org/example/Foo", &[], &[]);
    let head = "class Foo { int ";
    // The limit falls inside the last character of an identifier.
    let kept = format!("{head}{}", "a".repeat(BYTE_LIMIT - 1 - head.len()));
    let server = TestServer::start_with_project().await?;
    server.replace_helper_classes(&[("org/example/Foo.class", &class)])?;
    server.replace_helper_sources(&[("org/example/Foo.java", format!("{kept}é").as_bytes())])?;
    let client = connect(&server, "MAX_SOURCE_BYTES", BYTE_LIMIT).await?;
    let project = server.project_path().context("fixture project")?;

    let found = call(
        &client,
        "get_declaration_source",
        json!({ "project_path": project.display().to_string(), "class_name": "org.example.Foo" }),
    )
    .await?;
    assert_eq!(found["results"][0]["source"], kept, "{found}");
    assert_eq!(found["results"][0]["truncated"], true, "{found}");
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn max_maven_output_bytes_keeps_whole_streams_and_cuts_longer_ones() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().context("fixture project")?;
    std::fs::write(
        project.join("mvnw"),
        "#!/bin/sh\ncat stdout.txt\ncat stderr.txt >&2\n",
    )?;
    let client = connect(&server, "MAX_MAVEN_OUTPUT_BYTES", BYTE_LIMIT).await?;
    let project_path = project.display().to_string();

    for case in boundaries() {
        std::fs::write(project.join("stdout.txt"), &case.content)?;
        std::fs::write(project.join("stderr.txt"), &case.content)?;
        let run = call(
            &client,
            "run_maven",
            json!({ "project_path": project_path, "arguments": ["validate"], "output": "full" }),
        )
        .await?;
        let label = case.label;
        assert_eq!(run["status"], "success", "{label}: {run}");
        for (stream, flag) in [
            ("stdout", "stdout_truncated"),
            ("stderr", "stderr_truncated"),
        ] {
            assert_eq!(run[flag], case.truncated(), "{label}: {run}");
            assert_eq!(run[stream], case.kept, "{label}: {stream}");
        }
    }
    client.cancel().await?;
    Ok(())
}
