//! Every scenario of `tests/scenarios/maven_search.yaml` is a test of its own, named after its
//! `id`: this target has its own harness (`harness = false`), which reads the catalog when the
//! tests run, so a failing scenario hides none of the others. After the run it writes the
//! Markdown report of the scenarios that ran.

mod support;

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use libtest_mimic::{Arguments, Failed, Trial};
use rmcp::model::CallToolRequestParams;
use serde::Deserialize;
use serde_json::{Value, json};
use support::TestServer;

#[derive(Debug, Deserialize)]
struct ScenarioCatalog {
    scenarios: Vec<Scenario>,
}

#[derive(Debug, Deserialize)]
struct Scenario {
    id: String,
    title: String,
    description: String,
    tool: String,
    arguments: Value,
    expect: Expectations,
}

#[derive(Debug, Deserialize)]
struct Expectations {
    result_count: Option<usize>,
    #[serde(default)]
    contains: Vec<Value>,
    matches: Option<Value>,
    equals: Option<Value>,
}

struct Execution {
    scenario: Scenario,
    response: Value,
    failures: Vec<String>,
}

/// The executions of the scenarios that ran, by their position in the catalog.
type Executions = Arc<Mutex<BTreeMap<usize, Arc<Execution>>>>;

fn main() -> Result<()> {
    let arguments = Arguments::from_args();
    let catalog = load_catalog()?;
    ensure!(!catalog.scenarios.is_empty(), "scenario catalog is empty");
    ensure_unique_ids(&catalog.scenarios)?;

    let executions = Executions::default();
    let mut tests = vec![Trial::test(
        "subset_matching_supports_nested_objects_and_arrays",
        || {
            subset_matching_supports_nested_objects_and_arrays();
            Ok(())
        },
    )];
    for (position, scenario) in catalog.scenarios.into_iter().enumerate() {
        let executions = Arc::clone(&executions);
        tests.push(Trial::test(scenario.id.clone(), move || {
            run_scenario(position, scenario, &executions)
        }));
    }
    let conclusion = libtest_mimic::run(&arguments, tests);

    let executions = executions
        .lock()
        .map_err(|_| anyhow::anyhow!("scenario executions are poisoned"))?;
    // A run that only lists the tests, or whose filter selects no scenario, keeps the report.
    if !executions.is_empty() {
        write_markdown_report(&executions.values().cloned().collect::<Vec<_>>())?;
    }
    drop(executions);
    conclusion.exit()
}

/// Runs one scenario, records it for the report and then checks its expectations and snapshot.
fn run_scenario(
    position: usize,
    scenario: Scenario,
    executions: &Executions,
) -> Result<(), Failed> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (response, failures) = match runtime.block_on(call_scenario(&scenario)) {
        Ok(response) => {
            let failures = validate_expectations(&scenario.expect, &response);
            (response, failures)
        }
        Err(error) => (Value::Null, vec![format!("{error:#}")]),
    };
    let execution = Arc::new(Execution {
        scenario,
        response,
        failures,
    });
    executions
        .lock()
        .map_err(|_| "scenario executions are poisoned")?
        .insert(position, Arc::clone(&execution));

    if !execution.failures.is_empty() {
        return Err(format!(
            "scenario expectation failures:\n{}",
            execution.failures.join("\n")
        )
        .into());
    }
    insta::assert_json_snapshot!(execution.scenario.id.as_str(), execution.response);
    Ok(())
}

/// The response of one scenario from a server and fixture project of its own.
async fn call_scenario(scenario: &Scenario) -> Result<Value> {
    let server = TestServer::start_with_api_corpus_project().await?;
    let project_root = server
        .project_path()
        .context("scenario fixture must include a Maven project")?;
    // The records of the corpus API are larger than the fixture's default `MAX_SOURCE_BYTES`.
    let (client, _) = server
        .connect_with_limits(&[("MAX_SOURCE_BYTES", "65536")])
        .await?;
    // The classpath goal writes and removes its output files here, which changes the times of
    // this one directory. Nothing else may change, and no file may stay in it.
    let classpath_output = Path::new("target/maven-mcp");
    fs::create_dir_all(project_root.join(classpath_output))?;
    let mut project_files_before = snapshot_file_tree(project_root)?;
    project_files_before.remove(classpath_output);

    let mut arguments = scenario
        .arguments
        .as_object()
        .context("scenario arguments must be an object")?
        .clone();
    arguments.insert(
        "project_path".to_owned(),
        Value::String(project_root.display().to_string()),
    );
    let result = client
        .call_tool(CallToolRequestParams::new(scenario.tool.clone()).with_arguments(arguments))
        .await
        .context("MCP call failed")?;
    ensure!(
        result.is_error != Some(true),
        "the tool returned an error: {:?}",
        result.content
    );
    let response = result
        .structured_content
        .context("the response has no structured content")?;

    client.cancel().await?;
    let mut project_files_after = snapshot_file_tree(project_root)?;
    project_files_after.remove(classpath_output);
    ensure!(
        project_files_before == project_files_after,
        "repository inspection changed a project or Maven repository file"
    );
    Ok(response)
}

fn load_catalog() -> Result<ScenarioCatalog> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/scenarios/maven_search.yaml");
    let content = fs::read_to_string(&path)
        .with_context(|| format!("cannot read scenario catalog {}", path.display()))?;
    serde_yaml_ng::from_str(&content)
        .with_context(|| format!("invalid scenario catalog {}", path.display()))
}

fn ensure_unique_ids(scenarios: &[Scenario]) -> Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    for scenario in scenarios {
        ensure!(
            ids.insert(&scenario.id),
            "duplicate scenario id: {}",
            scenario.id
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum TreeEntry {
    Directory(TreeMetadata),
    File {
        metadata: TreeMetadata,
        bytes: Vec<u8>,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct TreeMetadata {
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn tree_metadata(metadata: &fs::Metadata) -> TreeMetadata {
    TreeMetadata {
        mode: metadata.mode(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }
}

fn snapshot_file_tree(root: &Path) -> Result<BTreeMap<PathBuf, TreeEntry>> {
    fn visit(
        root: &Path,
        directory: &Path,
        entries: &mut BTreeMap<PathBuf, TreeEntry>,
    ) -> Result<()> {
        let mut children = fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let path = child.path();
            let relative = path
                .strip_prefix(root)
                .context("project file must remain beneath the project root")?
                .to_owned();
            let metadata = child.metadata()?;
            if metadata.is_dir() {
                entries.insert(relative, TreeEntry::Directory(tree_metadata(&metadata)));
                visit(root, &path, entries)?;
            } else if metadata.is_file() {
                entries.insert(
                    relative,
                    TreeEntry::File {
                        metadata: tree_metadata(&metadata),
                        bytes: fs::read(path)?,
                    },
                );
            }
        }
        Ok(())
    }

    let mut entries = BTreeMap::new();
    entries.insert(
        PathBuf::new(),
        TreeEntry::Directory(tree_metadata(&fs::metadata(root)?)),
    );
    visit(root, root, &mut entries)?;
    Ok(entries)
}

fn validate_expectations(expect: &Expectations, actual: &Value) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(expected_count) = expect.result_count {
        match result_items(actual) {
            Some(items) if items.len() != expected_count => failures.push(format!(
                "expected {expected_count} results, received {}",
                items.len()
            )),
            None => failures.push("result_count requires an array response".to_owned()),
            _ => {}
        }
    }
    if !expect.contains.is_empty() {
        match result_items(actual) {
            Some(items) => {
                for expected_item in &expect.contains {
                    if !items.iter().any(|item| is_json_subset(expected_item, item)) {
                        failures.push(format!(
                            "response does not contain expected subset {}",
                            compact_json(expected_item)
                        ));
                    }
                }
            }
            None => failures.push("contains requires an array response".to_owned()),
        }
    }
    if let Some(expected) = &expect.matches
        && !is_json_subset(expected, actual)
    {
        failures.push(format!(
            "response does not match expected subset {}",
            compact_json(expected)
        ));
    }
    if let Some(expected) = &expect.equals
        && expected != actual
    {
        failures.push(format!(
            "expected exact response {}, received {}",
            compact_json(expected),
            compact_json(actual)
        ));
    }
    failures
}

fn result_items(actual: &Value) -> Option<&Vec<Value>> {
    actual
        .as_array()
        .or_else(|| actual.get("results").and_then(Value::as_array))
}

fn is_json_subset(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => expected.iter().all(|(key, value)| {
            actual
                .get(key)
                .is_some_and(|candidate| is_json_subset(value, candidate))
        }),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| is_json_subset(expected, actual))
        }
        _ => expected == actual,
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "<invalid JSON>".to_owned())
}

fn write_markdown_report(executions: &[Arc<Execution>]) -> Result<()> {
    let report_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/mcp-test-report");
    fs::create_dir_all(&report_dir)?;
    let mut report = String::from(
        "# Maven MCP search report\n\n\
         This report was generated from real child-process STDIO MCP calls of the `tests/scenarios/maven_search.yaml` scenarios.\n\n",
    );
    let passed = executions
        .iter()
        .filter(|execution| execution.failures.is_empty())
        .count();
    report.push_str(&format!(
        "**Summary:** {passed}/{} scenarios passed.\n\n",
        executions.len()
    ));

    for execution in executions {
        let status = if execution.failures.is_empty() {
            "✅ Passed"
        } else {
            "❌ Failed"
        };
        report.push_str(&format!(
            "## {status}: {}\n\n{}\n\n",
            execution.scenario.title, execution.scenario.description
        ));
        report.push_str(&format!(
            "### MCP request\n\nTool: `{}`\n\n```json\n{}\n```\n\n",
            execution.scenario.tool,
            serde_json::to_string_pretty(&execution.scenario.arguments)?
        ));
        report.push_str(&format!(
            "### MCP response\n\n```json\n{}\n```\n\n",
            serde_json::to_string_pretty(&execution.response)?
        ));
        report.push_str("### Checks\n\n");
        if execution.failures.is_empty() {
            report.push_str("- ✅ Every semantic expectation was met.\n\n");
        } else {
            for failure in &execution.failures {
                report.push_str(&format!("- ❌ {failure}\n"));
            }
            report.push('\n');
        }
    }

    fs::write(report_dir.join("report.md"), report)?;
    Ok(())
}

fn subset_matching_supports_nested_objects_and_arrays() {
    let expected = json!({"jar": {"coordinate": "g:a:1"}, "classes": ["A"]});
    let actual = json!({
        "jar": {"coordinate": "g:a:1", "path": "g/a/1/a-1.jar"},
        "classes": ["A"],
        "total": 1
    });
    assert!(is_json_subset(&expected, &actual));
    assert!(!is_json_subset(&json!({"total": 2}), &actual));
}
