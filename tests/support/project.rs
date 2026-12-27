//! Project fixtures, queries and assertions that several MCP test targets share.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::support;
use crate::support::TestServer;
use crate::support::calls::{Client, arguments, call};
use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Map, Value, json};

/// Starts the shared project fixture of `tests/support` with one connected STDIO client.
pub async fn project_client() -> Result<(TestServer, Client, String)> {
    let server = TestServer::start_with_project().await?;
    let client = server.connect().await?;
    let project_path = server.project_path().unwrap().display().to_string();
    Ok((server, client, project_path))
}

pub async fn listed_tools() -> Result<Vec<rmcp::model::Tool>> {
    let (_server, client, _) = project_client().await?;
    let tools = client.list_all_tools().await?;
    client.cancel().await?;
    Ok(tools)
}

pub fn output_schema<'a>(tools: &'a [rmcp::model::Tool], name: &str) -> &'a Map<String, Value> {
    tools
        .iter()
        .find(|tool| tool.name == name)
        .and_then(|tool| tool.output_schema.as_deref())
        .unwrap_or_else(|| panic!("{name} must publish an output schema"))
}

pub fn assert_schema_properties(schema: &Map<String, Value>, tool: &str, fields: &[&str]) {
    let missing = fields
        .iter()
        .filter(|field| schema["properties"].get(**field).is_none())
        .collect::<Vec<_>>();
    assert!(missing.is_empty(), "{tool} schema misses {missing:?}");
}

pub async fn run_maven_with(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    project: &Path,
    argv: &[&str],
) -> std::result::Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
    client
        .call_tool(
            CallToolRequestParams::new("run_maven").with_arguments(arguments(json!({
                "project_path": project.display().to_string(),
                "arguments": argv
            }))),
        )
        .await
}

pub fn assert_contains_all(message: &str, expected: &[&str]) {
    for text in expected {
        assert!(message.contains(text), "missing {text:?}: {message}");
    }
}

pub async fn class_names(client: &Client, project: &Path, query: &str) -> Result<BTreeSet<String>> {
    let found = call(
        client,
        "search_classes",
        json!({ "project_path": project.display().to_string(), "query": query }),
    )
    .await?;
    Ok(found["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["class_name"].as_str().unwrap().to_owned())
        .collect())
}

pub fn names(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

pub fn repository_jar(project: &Path, artifact: &str) -> PathBuf {
    project.join(format!(
        "execution-repository/org/t/{artifact}/1.0/{artifact}-1.0.jar"
    ))
}

pub fn class_list(classes: &[&str]) -> Vec<String> {
    classes.iter().map(|name| (*name).to_owned()).collect()
}

pub fn runtime_status(runtime_dir: &Path, pid: u32) -> Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(
        runtime_dir.join(format!("{pid}.json")),
    )?)?)
}

/// A project driven by [`support::CONTROLLED_WRAPPER`] whose classpath holds `alpha`.
pub async fn controlled_project() -> Result<(TestServer, PathBuf)> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap().to_owned();
    support::write_class_jar(
        &repository_jar(&project, "alpha"),
        &class_list(&["org/t/AlphaOne"]),
    )?;
    support::write_class_jar(
        &repository_jar(&project, "beta"),
        &class_list(&["org/t/BetaOne"]),
    )?;
    support::install_controlled_wrapper(&project, &[repository_jar(&project, "alpha")])?;
    Ok((server, project))
}

/// Extra trusted projects whose classpath is the shared execution repository's `alpha` JAR.
pub fn extra_projects(server: &TestServer, count: usize) -> Result<Vec<PathBuf>> {
    let first = server.project_path().unwrap();
    support::write_class_jar(
        &repository_jar(first, "alpha"),
        &class_list(&["org/t/AlphaOne"]),
    )?;
    let mut projects = vec![first.to_owned()];
    for number in 1..count {
        projects.push(server.add_trusted_project(&format!("p{number}"))?);
    }
    for project in &projects {
        support::install_controlled_wrapper(project, &[repository_jar(first, "alpha")])?;
    }
    Ok(projects)
}

pub const LONG_MAVEN: &[(&str, &str)] = &[("MAVEN_TIMEOUT_SECONDS", "30")];

/// The refresh outcome flags that distinguish a finished rebuild from a mere invalidation.
pub fn assert_refreshed(result: &Value) {
    assert_eq!(result["status"], "refreshed", "{result}");
    for flag in ["invalidated", "model_reloaded", "index_rebuilt"] {
        assert_eq!(result[flag], true, "{flag} in {result}");
    }
}

/// Every entry of the project's execution repository (the server's `MAVEN_EXECUTION_REPO_PATH`)
/// with its relative path, contents (a symlink's target) and modification time, sorted, so a
/// created, modified or deleted file or directory changes the snapshot.
pub fn repository_snapshot(
    project: &Path,
) -> Result<Vec<(PathBuf, Vec<u8>, std::time::SystemTime)>> {
    let repository = project.join("execution-repository");
    let mut pending = vec![repository.clone()];
    let mut entries = Vec::new();
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path)?;
        let contents = if metadata.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
            Vec::new()
        } else if metadata.file_type().is_symlink() {
            std::fs::read_link(&path)?
                .into_os_string()
                .into_encoded_bytes()
        } else {
            std::fs::read(&path)?
        };
        let relative = path.strip_prefix(&repository)?.to_owned();
        entries.push((relative, contents, metadata.modified()?));
    }
    entries.sort();
    Ok(entries)
}

/// The `json` code blocks below one heading of the README or of a document it links, in
/// order, up to the next heading.
pub fn readme_json_blocks(document: &str, heading: &str) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(document))?;
    anyhow::ensure!(
        text.lines().any(|line| line == heading),
        "{document} misses {heading:?}"
    );
    let mut lines = text.lines().skip_while(|line| *line != heading).skip(1);
    let mut blocks = Vec::new();
    while let Some(line) = lines.next() {
        if line.starts_with('#') {
            break;
        }
        if let Some(language) = line.strip_prefix("```") {
            let block: Vec<&str> = lines.by_ref().take_while(|line| *line != "```").collect();
            if language == "json" {
                blocks.push(serde_json::from_str(&block.join("\n"))?);
            }
        }
    }
    Ok(blocks)
}

pub fn object_keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("a JSON object")
        .keys()
        .map(String::as_str)
        .collect()
}

pub fn persisted_counters(cache: &Value) -> (u64, u64, u64) {
    let counter = |name: &str| cache[name].as_u64().unwrap_or_default();
    (
        counter("persisted_classpath_hits"),
        counter("persisted_record_hits"),
        counter("persisted_record_misses"),
    )
}

/// For tests that measure or check large results whole instead of through result pages.
pub const UNPAGED: (&str, &str) = ("MAX_MCP_RESPONSE_BYTES", "16777216");

pub fn key_order(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}
