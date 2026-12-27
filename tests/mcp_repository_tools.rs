//! STDIO contract of the repository and project inspection tools: a happy path and every
//! documented error or boundary branch of each tool.
//!
//! "Empty" is a successful empty result, "-32602" invalid params and "-32603" an internal
//! error. A JAR selector or an entry name that matches nothing is not an error.
//!
//! All eight tools: a relative or untrusted `project_path` is -32602.
//! The four index-backed tools (`search_jar_entries`, `get_jar_entry`, `search_jar_content`,
//! `search_providers`): a failed classpath resolution is -32603 with its category.
//!
//! | Tool                            | Case                                        | Result                       |
//! | ------------------------------- | ------------------------------------------- | ---------------------------- |
//! | `search_jar_entries`            | entry path substring, with a JAR selector   | matches                      |
//! |                                 | unknown JAR, no match, `../`, blank query   | empty                        |
//! |                                 | `limit` above `MAX_RESULTS`                 | capped                       |
//! | `get_jar_entry`                 | exact text entry                            | content                      |
//! |                                 | blank `jar` or `entry`                      | -32602                       |
//! |                                 | unknown JAR, missing entry                  | empty                        |
//! |                                 | `../` or absolute name (JAR, class folder)  | empty                        |
//! |                                 | non-UTF-8 entry                             | `binary` with bytes          |
//! |                                 | entry above `MAX_SOURCE_BYTES`              | `truncated`                  |
//! | `search_jar_content`            | text resource match                         | line and context             |
//! |                                 | unknown JAR, no match, blank query          | empty, complete              |
//! |                                 | binary or unsupported entry                 | skipped, complete            |
//! |                                 | entry above `MAX_SOURCE_BYTES`              | skipped, `incomplete`        |
//! |                                 | aggregate size budget reached               | `incomplete`                 |
//! |                                 | `limit` above `MAX_RESULTS`                 | capped, `incomplete`         |
//! | `search_providers`              | ServiceLoader declaration                   | provider fact                |
//! |                                 | unknown service, provider, JAR, other kind  | empty                        |
//! |                                 | unknown `descriptor_kind`                   | tool error                   |
//! |                                 | `limit` above `MAX_RESULTS`                 | capped                       |
//! | `explain_dependency_resolution` | dependency tree                             | explanations                 |
//! |                                 | filter that matches no coordinate           | `empty`                      |
//! |                                 | invalid filter                              | -32602                       |
//! |                                 | unknown module                              | `runner_error` result        |
//! |                                 | malformed dependency tree                   | `invalid`, `incomplete`      |
//! |                                 | unknown `scope`                             | tool error                   |
//! |                                 | Maven failure                               | `resolution_failed`          |
//! |                                 | more explanations than `MAX_RESULTS`        | `incomplete`                 |
//! | `get_maven_classpath`           | `build` and `test`                          | coordinates                  |
//! |                                 | no dependencies                             | empty                        |
//! |                                 | unknown module                              | `runner_error` result        |
//! |                                 | missing or unknown `kind`                   | tool error                   |
//! |                                 | Maven failure                               | `build_failure`, `incomplete`|
//! | `get_jacoco_coverage_gaps`      | existing report                             | ranked gaps                  |
//! |                                 | no report                                   | empty, `missing`             |
//! |                                 | report older than the compiled classes      | `stale`                      |
//! |                                 | malformed report                            | `invalid` with `error`       |
//! |                                 | `limit` above `MAX_RESULTS`                 | capped, `incomplete`         |
//! | `list_maven_test_classes`       | test sources                                | class names                  |
//! |                                 | query that matches no class                 | empty                        |
//! |                                 | unknown module                              | -32602                       |
//! |                                 | `limit` above `MAX_RESULTS`                 | capped, `truncated`          |

mod support;

use std::{
    fs::File,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{
    Client, SECRET_MARKER, arguments, assert_no_secret_or_host_path, call, call_error,
};

const INDEX_TOOLS: [&str; 4] = [
    "search_jar_entries",
    "get_jar_entry",
    "search_jar_content",
    "search_providers",
];
const PROJECT_TOOLS: [&str; 4] = [
    "explain_dependency_resolution",
    "get_maven_classpath",
    "get_jacoco_coverage_gaps",
    "list_maven_test_classes",
];
const RESOURCE_JAR: &str = "resource-fixture-1.0.jar";
const HELPER_JAR: &str = "helper-2.0.jar";
/// `MAX_SOURCE_BYTES` of every [`TestServer`].
const SOURCE_LIMIT: usize = 1024;

struct Fixture {
    server: TestServer,
    client: Client,
    project: PathBuf,
}

impl Fixture {
    async fn start() -> Result<Self> {
        Self::connect(
            TestServer::start_with_repository_inspection_project().await?,
            &[],
        )
        .await
    }

    async fn with_limits(limits: &[(&str, &str)]) -> Result<Self> {
        Self::connect(
            TestServer::start_with_repository_inspection_project().await?,
            limits,
        )
        .await
    }

    /// A server whose `org.libs:helper:2.0` JAR holds exactly `entries`.
    async fn with_helper_entries(
        entries: &[(&str, &[u8])],
        limits: &[(&str, &str)],
    ) -> Result<Self> {
        let server = TestServer::start_with_repository_inspection_project().await?;
        server.replace_helper_classes(entries)?;
        Self::connect(server, limits).await
    }

    async fn connect(server: TestServer, limits: &[(&str, &str)]) -> Result<Self> {
        let project = server
            .project_path()
            .expect("fixture project")
            .to_path_buf();
        let (client, _) = server.connect_with_limits(limits).await?;
        Ok(Self {
            server,
            client,
            project,
        })
    }

    /// `arguments` with the project's `project_path`.
    fn request(&self, arguments: Value) -> Value {
        with_project(&self.project, arguments)
    }

    /// A successful result, which never names the host's project directory.
    async fn call(&self, tool: &str, arguments: Value) -> Result<Value> {
        let result = call(&self.client, tool, self.request(arguments)).await?;
        assert_no_secret_or_host_path(&result, &self.project);
        assert_no_secret_or_host_path(&result, &self.project.canonicalize()?);
        Ok(result)
    }

    async fn invalid_params(&self, tool: &str, arguments: Value) -> String {
        let error = call_error(&self.client, tool, self.request(arguments)).await;
        assert!(error.contains("-32602"), "{tool}: {error}");
        assert_no_secret_or_host_path(&Value::String(error.clone()), &self.project);
        error
    }

    /// The text of a result that rejects arguments which do not match the input schema.
    async fn tool_error(&self, tool: &str, value: Value) -> Result<String> {
        let result = self
            .client
            .call_tool(
                CallToolRequestParams::new(tool.to_owned())
                    .with_arguments(arguments(self.request(value))),
            )
            .await?;
        assert_eq!(result.is_error, Some(true), "{tool}");
        Ok(result.content[0]
            .as_text()
            .expect("text content")
            .text
            .clone())
    }

    async fn stop(self) -> Result<()> {
        self.client.cancel().await?;
        Ok(())
    }
}

fn with_project(project: &Path, mut request: Value) -> Value {
    request
        .as_object_mut()
        .expect("tool arguments must be a JSON object")
        .insert(
            "project_path".to_owned(),
            json!(project.display().to_string()),
        );
    request
}

/// Arguments of each tool that are valid apart from `project_path`.
fn minimal_arguments(tool: &str) -> Value {
    match tool {
        "search_jar_entries" | "search_jar_content" => json!({ "query": "Foo" }),
        "get_jar_entry" => json!({ "jar": HELPER_JAR, "entry": "org/example/Foo.class" }),
        "get_maven_classpath" => json!({ "kind": "test" }),
        _ => json!({}),
    }
}

/// Replaces the fixture's Maven Wrapper with a shell script.
fn write_wrapper(project: &Path, body: &str) -> Result<()> {
    let wrapper = project.join("mvnw");
    std::fs::write(&wrapper, format!("#!/bin/sh\n{body}\n"))?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn fail_maven(project: &Path) -> Result<()> {
    write_wrapper(
        project,
        "printf '%s\\n' '[ERROR] resolution failed on purpose'\nexit 1",
    )
}

/// A wrapper whose dependency tree of the root project holds `lines`.
fn print_dependency_tree(project: &Path, lines: &[&str]) -> Result<()> {
    let lines = lines
        .iter()
        .map(|line| format!(" '{line}'"))
        .collect::<String>();
    write_wrapper(
        project,
        &format!(
            "printf '%s\\n' '[INFO] --- dependency:3.8.1:tree (default-cli) @ fixture-project ---' '[INFO] org.example:fixture-project:jar:1.0'{lines}"
        ),
    )
}

fn results(value: &Value) -> &[Value] {
    value["results"].as_array().expect("a results array")
}

fn field<'a>(values: &'a [Value], name: &str) -> Vec<&'a str> {
    values
        .iter()
        .map(|value| value[name].as_str().expect("a string field"))
        .collect()
}

#[tokio::test]
async fn every_tool_rejects_relative_and_untrusted_project_paths() -> Result<()> {
    let fixture = Fixture::start().await?;
    let outside = tempfile::TempDir::new()?;
    std::fs::write(outside.path().join("pom.xml"), "<project/>")?;
    let untrusted = outside.path().display().to_string();

    for tool in INDEX_TOOLS.into_iter().chain(PROJECT_TOOLS) {
        for (project_path, expected) in [
            (untrusted.as_str(), "not a trusted project"),
            ("relative/project", "must be an absolute path"),
        ] {
            let mut request = minimal_arguments(tool);
            request["project_path"] = json!(project_path);
            let error = call_error(&fixture.client, tool, request).await;
            assert!(
                error.contains("-32602") && error.contains(expected),
                "{tool}: {error}"
            );
            assert_no_secret_or_host_path(&Value::String(error), outside.path());
        }
    }

    fixture.stop().await
}

#[tokio::test]
async fn index_backed_tools_report_a_failed_classpath_resolution() -> Result<()> {
    let server = TestServer::start_with_repository_inspection_project().await?;
    fail_maven(server.project_path().expect("fixture project"))?;
    let fixture = Fixture::connect(server, &[]).await?;

    for tool in INDEX_TOOLS {
        let error = call_error(
            &fixture.client,
            tool,
            fixture.request(minimal_arguments(tool)),
        )
        .await;
        assert!(
            error.contains("-32603") && error.contains("Category: maven_error"),
            "{tool}: {error}"
        );
        assert_no_secret_or_host_path(&Value::String(error), &fixture.project);
    }

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_entries_finds_entry_paths() -> Result<()> {
    let fixture = Fixture::start().await?;

    for selector in [RESOURCE_JAR, "org.libs:resource-fixture:1.0"] {
        let found = fixture
            .call(
                "search_jar_entries",
                json!({ "query": "SERVICES/", "jar": selector }),
            )
            .await?;
        assert_eq!(
            field(results(&found), "entry"),
            ["META-INF/services/org.example.Service"],
            "{selector}"
        );
        assert_eq!(
            found["results"][0]["jar"]["coordinate"],
            "org.libs:resource-fixture:1.0"
        );
    }

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_entries_without_a_match_is_an_empty_success() -> Result<()> {
    let fixture = Fixture::start().await?;

    for request in [
        json!({ "query": "no-such-entry" }),
        json!({ "query": "services", "jar": "org.absent:absent:1.0" }),
        json!({ "query": "services", "jar": "absent.jar" }),
        json!({ "query": "../" }),
        json!({ "query": " " }),
    ] {
        let found = fixture.call("search_jar_entries", request.clone()).await?;
        assert_eq!(found, json!({ "results": [] }), "{request}");
    }

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_entries_caps_the_limit_at_max_results() -> Result<()> {
    let fixture = Fixture::with_limits(&[("MAX_RESULTS", "2")]).await?;

    for request in [
        json!({ "query": ".", "limit": 100 }),
        json!({ "query": "." }),
    ] {
        let found = fixture.call("search_jar_entries", request.clone()).await?;
        assert_eq!(results(&found).len(), 2, "{request}");
    }

    fixture.stop().await
}

#[tokio::test]
async fn get_jar_entry_reads_an_exact_text_entry() -> Result<()> {
    let fixture = Fixture::start().await?;
    let text = "feature.provider=org.example.Provider\n";

    let read = fixture
        .call(
            "get_jar_entry",
            json!({ "jar": RESOURCE_JAR, "entry": "config/inspection.properties" }),
        )
        .await?;
    assert_eq!(results(&read).len(), 1);
    let entry = &read["results"][0];
    assert_eq!(entry["jar"]["coordinate"], "org.libs:resource-fixture:1.0");
    assert_eq!(entry["entry"], "config/inspection.properties");
    assert_eq!(entry["content_kind"], "text");
    assert_eq!(entry["text"], text);
    assert_eq!(entry["original_size"], text.len());
    assert_eq!(entry["truncated"], false);
    assert!(entry.get("bytes").is_none());

    fixture.stop().await
}

#[tokio::test]
async fn get_jar_entry_rejects_blank_arguments() -> Result<()> {
    let fixture = Fixture::start().await?;

    for request in [
        json!({ "jar": " ", "entry": "META-INF/MANIFEST.MF" }),
        json!({ "jar": RESOURCE_JAR, "entry": "" }),
    ] {
        let error = fixture.invalid_params("get_jar_entry", request).await;
        assert!(error.contains("must not be empty"), "{error}");
    }

    fixture.stop().await
}

#[tokio::test]
async fn get_jar_entry_of_an_unknown_jar_or_entry_is_an_empty_success() -> Result<()> {
    let fixture = Fixture::start().await?;
    let entry = "config/inspection.properties";

    for (jar, entry) in [
        ("org.absent:absent:1.0", entry),
        ("absent.jar", entry),
        (RESOURCE_JAR, "config/absent.properties"),
        (RESOURCE_JAR, "CONFIG/INSPECTION.PROPERTIES"),
        (RESOURCE_JAR, "../config/inspection.properties"),
        (RESOURCE_JAR, "config/../config/inspection.properties"),
        (RESOURCE_JAR, "/config/inspection.properties"),
        (RESOURCE_JAR, "/etc/passwd"),
    ] {
        let read = fixture
            .call("get_jar_entry", json!({ "jar": jar, "entry": entry }))
            .await?;
        assert_eq!(read, json!({ "results": [] }), "{jar} {entry}");
    }

    fixture.stop().await
}

/// A class directory is the one archive whose entry names reach the file system.
#[tokio::test]
async fn get_jar_entry_never_leaves_a_class_directory() -> Result<()> {
    let server = TestServer::start_with_repository_inspection_project().await?;
    let project = server.project_path().expect("fixture project");
    let classes = project.join("target/classes");
    support::write_class_directory(&classes, &["org/example/Reactor".to_owned()])?;
    std::fs::write(classes.join("inside.txt"), "inside")?;
    let outside = project.join("target/outside.txt");
    std::fs::write(&outside, SECRET_MARKER)?;
    std::os::unix::fs::symlink(&outside, classes.join("linked.txt"))?;
    support::install_controlled_wrapper(project, std::slice::from_ref(&classes))?;
    let outside = outside.display().to_string();
    let fixture = Fixture::connect(server, &[]).await?;

    let inside = fixture
        .call(
            "get_jar_entry",
            json!({ "jar": "classes", "entry": "inside.txt" }),
        )
        .await?;
    assert_eq!(inside["results"][0]["text"], "inside");
    for entry in [
        "../outside.txt",
        "..\\outside.txt",
        "org/../../outside.txt",
        "linked.txt",
        outside.as_str(),
    ] {
        let read = fixture
            .call("get_jar_entry", json!({ "jar": "classes", "entry": entry }))
            .await?;
        assert_eq!(read, json!({ "results": [] }), "{entry}");
    }

    fixture.stop().await
}

#[tokio::test]
async fn get_jar_entry_returns_binary_content_as_bytes() -> Result<()> {
    let fixture =
        Fixture::with_helper_entries(&[("native/image.bin", &[0, 159, 146, 150])], &[]).await?;

    let read = fixture
        .call(
            "get_jar_entry",
            json!({ "jar": HELPER_JAR, "entry": "native/image.bin" }),
        )
        .await?;
    let entry = &read["results"][0];
    assert_eq!(entry["content_kind"], "binary");
    assert_eq!(entry["bytes"], json!([0, 159, 146, 150]));
    assert_eq!(entry["original_size"], 4);
    assert_eq!(entry["truncated"], false);
    assert!(entry.get("text").is_none());

    fixture.stop().await
}

#[tokio::test]
async fn get_jar_entry_truncates_entries_above_the_source_limit() -> Result<()> {
    let exact = "a".repeat(SOURCE_LIMIT);
    let long = "a".repeat(SOURCE_LIMIT + 100);
    // The limit falls inside the two bytes of the last character.
    let split = format!("{}é", "a".repeat(SOURCE_LIMIT - 1));
    let binary = vec![0xff; SOURCE_LIMIT + 1];
    let fixture = Fixture::with_helper_entries(
        &[
            ("exact.txt", exact.as_bytes()),
            ("long.txt", long.as_bytes()),
            ("split.txt", split.as_bytes()),
            ("long.bin", &binary),
        ],
        &[],
    )
    .await?;
    let read = |entry: &str| {
        fixture.call(
            "get_jar_entry",
            json!({ "jar": HELPER_JAR, "entry": entry }),
        )
    };

    for (name, content, returned, truncated) in [
        ("exact.txt", &exact, SOURCE_LIMIT, false),
        ("long.txt", &long, SOURCE_LIMIT, true),
        ("split.txt", &split, SOURCE_LIMIT - 1, true),
    ] {
        let entry = read(name).await?["results"][0].clone();
        assert_eq!(entry["content_kind"], "text", "{name}");
        assert_eq!(entry["text"], content[..returned], "{name}");
        assert_eq!(entry["original_size"], content.len(), "{name}");
        assert_eq!(entry["truncated"], truncated, "{name}");
    }
    let entry = read("long.bin").await?["results"][0].clone();
    assert_eq!(entry["content_kind"], "binary");
    assert_eq!(entry["bytes"].as_array().map(Vec::len), Some(SOURCE_LIMIT));
    assert_eq!(entry["original_size"], binary.len());
    assert_eq!(entry["truncated"], true);

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_content_finds_text_in_resources() -> Result<()> {
    let fixture = Fixture::start().await?;

    let found = fixture
        .call(
            "search_jar_content",
            json!({ "query": "FEATURE.PROVIDER", "jar": RESOURCE_JAR }),
        )
        .await?;
    assert_eq!(
        field(results(&found), "entry"),
        ["config/inspection.properties"]
    );
    assert_eq!(found["results"][0]["line"], 1);
    assert_eq!(
        found["results"][0]["context"],
        "feature.provider=org.example.Provider"
    );
    assert_eq!(found["incomplete"], false);

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_content_without_a_match_is_an_empty_complete_success() -> Result<()> {
    let fixture = Fixture::start().await?;

    for request in [
        json!({ "query": "no-such-text" }),
        json!({ "query": "provider", "jar": "org.absent:absent:1.0" }),
        json!({ "query": " " }),
    ] {
        let found = fixture.call("search_jar_content", request.clone()).await?;
        assert_eq!(found["results"], json!([]), "{request}");
        assert_eq!(found["incomplete"], false, "{request}");
    }

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_content_skips_unreadable_and_oversized_entries() -> Result<()> {
    let oversized = format!("needle\n{}", "a".repeat(SOURCE_LIMIT));
    let fixture = Fixture::with_helper_entries(
        &[
            ("binary.txt", b"needle\xff"),
            ("unsupported.bin", b"needle"),
        ],
        &[],
    )
    .await?;
    let request = json!({ "query": "needle", "jar": HELPER_JAR });

    let skipped = fixture.call("search_jar_content", request.clone()).await?;
    assert_eq!(skipped["results"], json!([]));
    assert_eq!(skipped["incomplete"], false);
    fixture.stop().await?;

    let fixture =
        Fixture::with_helper_entries(&[("oversized.txt", oversized.as_bytes())], &[]).await?;
    let partial = fixture.call("search_jar_content", request).await?;
    assert_eq!(partial["results"], json!([]));
    assert_eq!(partial["incomplete"], true);

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_content_stops_at_the_aggregate_size_budget() -> Result<()> {
    let first = "a".repeat(600);
    let second = format!("needle\n{}", "a".repeat(600));
    // The budget is MAX_SOURCE_BYTES times MAX_RESULTS, so the second entry does not fit.
    let fixture = Fixture::with_helper_entries(
        &[
            ("first.txt", first.as_bytes()),
            ("second.txt", second.as_bytes()),
        ],
        &[("MAX_RESULTS", "1")],
    )
    .await?;

    let found = fixture
        .call(
            "search_jar_content",
            json!({ "query": "needle", "jar": HELPER_JAR }),
        )
        .await?;
    assert_eq!(found["results"], json!([]));
    assert_eq!(found["incomplete"], true);
    assert_eq!(found["scanned_bytes"], first.len());

    fixture.stop().await
}

#[tokio::test]
async fn search_jar_content_caps_the_limit_at_max_results() -> Result<()> {
    let fixture = Fixture::with_limits(&[("MAX_RESULTS", "1")]).await?;

    let found = fixture
        .call(
            "search_jar_content",
            json!({ "query": "org.example.Provider", "jar": RESOURCE_JAR, "limit": 100 }),
        )
        .await?;
    assert_eq!(results(&found).len(), 1);
    assert_eq!(found["incomplete"], true);

    fixture.stop().await
}

#[tokio::test]
async fn search_providers_reports_a_service_loader_declaration() -> Result<()> {
    let fixture = Fixture::start().await?;

    let found = fixture
        .call(
            "search_providers",
            json!({ "service": "org.example.Service" }),
        )
        .await?;
    assert_eq!(results(&found).len(), 1);
    let fact = &found["results"][0];
    assert_eq!(fact["provider"], "org.example.Provider");
    assert_eq!(fact["descriptor_kind"], "service_loader");
    assert_eq!(fact["entry"], "META-INF/services/org.example.Service");
    assert_eq!(fact["jar"]["coordinate"], "org.libs:resource-fixture:1.0");

    fixture.stop().await
}

#[tokio::test]
async fn search_providers_without_a_match_is_an_empty_success() -> Result<()> {
    let fixture = Fixture::start().await?;

    for request in [
        json!({ "service": "org.example.Absent" }),
        json!({ "provider": "org.example.Absent" }),
        json!({ "jar": "org.absent:absent:1.0" }),
        json!({ "descriptor_kind": "spring_imports" }),
    ] {
        let found = fixture.call("search_providers", request.clone()).await?;
        assert_eq!(found, json!({ "results": [] }), "{request}");
    }
    let error = fixture
        .tool_error("search_providers", json!({ "descriptor_kind": "absent" }))
        .await?;
    assert!(error.contains("unknown variant"), "{error}");

    fixture.stop().await
}

#[tokio::test]
async fn search_providers_caps_the_limit_at_max_results() -> Result<()> {
    let fixture = Fixture::with_helper_entries(
        &[(
            "META-INF/services/org.example.Many",
            b"org.example.First\norg.example.Second\n",
        )],
        &[("MAX_RESULTS", "1")],
    )
    .await?;

    let found = fixture
        .call(
            "search_providers",
            json!({ "service": "org.example.Many", "limit": 100 }),
        )
        .await?;
    assert_eq!(field(results(&found), "provider"), ["org.example.First"]);

    fixture.stop().await
}

#[tokio::test]
async fn explain_dependency_resolution_explains_the_selected_version() -> Result<()> {
    let fixture = Fixture::start().await?;

    let resolution = fixture
        .call("explain_dependency_resolution", json!({}))
        .await?;
    assert_eq!(resolution["status"], "available");
    assert_eq!(resolution["incomplete"], false);
    let explanation = &resolution["explanations"][0];
    assert_eq!(explanation["artifact"], "org.libs:helper:jar");
    assert_eq!(explanation["selected_version"], "2.0");
    assert_eq!(explanation["requested_versions"], json!(["2.0"]));

    fixture.stop().await
}

#[tokio::test]
async fn explain_dependency_resolution_without_a_match_is_an_empty_success() -> Result<()> {
    let fixture = Fixture::start().await?;

    let resolution = fixture
        .call(
            "explain_dependency_resolution",
            json!({ "coordinate_filter": "org.absent:*" }),
        )
        .await?;
    assert_eq!(resolution["status"], "empty");
    assert_eq!(resolution["explanations"], json!([]));
    assert_eq!(resolution["incomplete"], false);

    fixture.stop().await
}

#[tokio::test]
async fn explain_dependency_resolution_rejects_invalid_arguments() -> Result<()> {
    let fixture = Fixture::start().await?;

    for filter in ["", "org.libs:helper;exit"] {
        let error = fixture
            .invalid_params(
                "explain_dependency_resolution",
                json!({ "coordinate_filter": filter }),
            )
            .await;
        assert!(error.contains("unsupported characters"), "{error}");
    }
    let error = fixture
        .tool_error(
            "explain_dependency_resolution",
            json!({ "scope": "absent" }),
        )
        .await?;
    assert!(error.contains("unknown variant"), "{error}");

    fixture.stop().await
}

#[tokio::test]
async fn explain_dependency_resolution_reports_an_unknown_module_as_a_runner_error() -> Result<()> {
    let fixture = Fixture::start().await?;

    let unknown = fixture
        .call(
            "explain_dependency_resolution",
            json!({ "module": "absent" }),
        )
        .await?;
    assert_eq!(unknown["status"], "resolution_failed");
    assert_eq!(unknown["explanations"], json!([]));
    assert_eq!(unknown["incomplete"], false);
    assert_eq!(unknown["build"]["outcome"], "runner_error");
    for message in [&unknown["error"], &unknown["build"]["run"]["stderr"]] {
        let message = message.as_str().expect("runner error text");
        assert!(
            message.contains("unknown reactor module: absent"),
            "{message}"
        );
    }

    let sensitive = fixture
        .call(
            "explain_dependency_resolution",
            json!({ "module": "token=module-secret-value" }),
        )
        .await?;
    for message in [&sensitive["error"], &sensitive["build"]["run"]["stderr"]] {
        let message = message.as_str().expect("runner error text");
        assert!(message.contains("token=<redacted>"), "{message}");
        assert!(!message.contains("module-secret-value"), "{message}");
    }

    fixture.stop().await
}

#[tokio::test]
async fn explain_dependency_resolution_reports_maven_failures_and_malformed_trees() -> Result<()> {
    let server = TestServer::start_with_repository_inspection_project().await?;
    fail_maven(server.project_path().expect("fixture project"))?;
    let fixture = Fixture::connect(server, &[]).await?;

    let failed = fixture
        .call("explain_dependency_resolution", json!({}))
        .await?;
    assert_eq!(failed["status"], "resolution_failed");
    assert_eq!(failed["explanations"], json!([]));
    assert_eq!(failed["build"]["outcome"], "build_failure");

    print_dependency_tree(
        &fixture.project,
        &[
            "[INFO] +- org.libs:helper:jar:2.0:compile",
            "[INFO] \\- not-a-coordinate",
        ],
    )?;
    let malformed = fixture
        .call("explain_dependency_resolution", json!({}))
        .await?;
    assert_eq!(malformed["status"], "invalid");
    assert_eq!(malformed["incomplete"], true);
    assert_eq!(
        malformed["explanations"][0]["artifact"],
        "org.libs:helper:jar"
    );
    assert_eq!(
        malformed["error"],
        "Maven dependency tree contained malformed dependency entries"
    );
    assert_eq!(malformed["build"]["outcome"], "success");

    fixture.stop().await
}

#[tokio::test]
async fn explain_dependency_resolution_caps_the_explanations_at_max_results() -> Result<()> {
    let server = TestServer::start_with_repository_inspection_project().await?;
    print_dependency_tree(
        server.project_path().expect("fixture project"),
        &[
            "[INFO] +- org.libs:first:jar:1.0:compile",
            "[INFO] \\- org.libs:second:jar:1.0:compile",
        ],
    )?;
    let fixture = Fixture::connect(server, &[("MAX_RESULTS", "1")]).await?;

    let resolution = fixture
        .call("explain_dependency_resolution", json!({}))
        .await?;
    assert_eq!(resolution["status"], "incomplete");
    assert_eq!(resolution["incomplete"], true);
    assert_eq!(resolution["explanations"].as_array().map(Vec::len), Some(1));

    fixture.stop().await
}

#[tokio::test]
async fn get_maven_classpath_lists_build_and_test_coordinates() -> Result<()> {
    let fixture = Fixture::start().await?;

    for kind in ["build", "test"] {
        let classpath = fixture
            .call("get_maven_classpath", json!({ "kind": kind }))
            .await?;
        assert_eq!(
            classpath["artifacts"],
            json!([
                "org.libs:api-fixture:1.0",
                "org.libs:helper:2.0",
                "org.libs:resource-fixture:1.0"
            ]),
            "{kind}"
        );
        assert_eq!(classpath["incomplete"], false, "{kind}");
        assert_eq!(classpath["build"]["outcome"], "success", "{kind}");
    }

    fixture.stop().await
}

#[tokio::test]
async fn get_maven_classpath_without_dependencies_is_an_empty_success() -> Result<()> {
    let server = TestServer::start_with_repository_inspection_project().await?;
    write_wrapper(
        server.project_path().expect("fixture project"),
        "printf '%s\\n' 'Dependencies classpath:' ''",
    )?;
    let fixture = Fixture::connect(server, &[]).await?;

    let classpath = fixture
        .call("get_maven_classpath", json!({ "kind": "test" }))
        .await?;
    assert_eq!(classpath["artifacts"], json!([]));
    assert_eq!(classpath["incomplete"], false);
    assert_eq!(classpath["build"]["outcome"], "success");

    fixture.stop().await
}

#[tokio::test]
async fn get_maven_classpath_reports_invalid_requests_and_maven_failures() -> Result<()> {
    let fixture = Fixture::start().await?;

    let unknown = fixture
        .call(
            "get_maven_classpath",
            json!({ "kind": "test", "module": "absent" }),
        )
        .await?;
    assert_eq!(unknown["artifacts"], json!([]));
    assert_eq!(unknown["build"]["outcome"], "runner_error");
    let stderr = unknown["build"]["run"]["stderr"]
        .as_str()
        .expect("runner error text");
    assert!(
        stderr.contains("unknown reactor module: absent"),
        "{stderr}"
    );

    for (request, expected) in [
        (json!({}), "kind"),
        (json!({ "kind": "absent" }), "unknown variant"),
    ] {
        let error = fixture.tool_error("get_maven_classpath", request).await?;
        assert!(error.contains(expected), "{error}");
    }

    fail_maven(&fixture.project)?;
    let failed = fixture
        .call("get_maven_classpath", json!({ "kind": "test" }))
        .await?;
    assert_eq!(failed["artifacts"], json!([]));
    assert_eq!(failed["incomplete"], true);
    assert_eq!(failed["build"]["outcome"], "build_failure");

    fixture.stop().await
}

fn jacoco_report(project: &Path) -> PathBuf {
    project.join("target/site/jacoco/jacoco.xml")
}

#[tokio::test]
async fn get_jacoco_coverage_gaps_ranks_the_classes_of_the_report() -> Result<()> {
    let fixture = Fixture::start().await?;

    let gaps = fixture.call("get_jacoco_coverage_gaps", json!({})).await?;
    assert_eq!(gaps["status"], "available");
    assert_eq!(gaps["incomplete"], false);
    assert_eq!(gaps["gaps"][0]["class_name"], "org.example.Foo");
    assert_eq!(gaps["gaps"][0]["line"]["missed"], 1);

    fixture.stop().await
}

#[tokio::test]
async fn get_jacoco_coverage_gaps_reports_missing_stale_and_invalid_reports() -> Result<()> {
    let fixture = Fixture::start().await?;
    let report = jacoco_report(&fixture.project);

    support::write_class_directory(
        &fixture.project.join("target/classes"),
        &["org/example/Foo".to_owned()],
    )?;
    File::options()
        .write(true)
        .open(&report)?
        .set_modified(SystemTime::now() - Duration::from_secs(3600))?;
    let stale = fixture.call("get_jacoco_coverage_gaps", json!({})).await?;
    assert_eq!(stale["status"], "stale");

    std::fs::write(&report, format!("<report><{SECRET_MARKER}"))?;
    let invalid = fixture.call("get_jacoco_coverage_gaps", json!({})).await?;
    assert_eq!(invalid["status"], "invalid");
    assert_eq!(invalid["gaps"], json!([]));
    assert!(invalid["error"].is_string(), "{invalid}");

    std::fs::remove_file(&report)?;
    let missing = fixture.call("get_jacoco_coverage_gaps", json!({})).await?;
    assert_eq!(missing["status"], "missing");
    assert_eq!(missing["gaps"], json!([]));
    assert_eq!(missing["incomplete"], false);
    assert!(missing.get("error").is_none());

    fixture.stop().await
}

#[tokio::test]
async fn get_jacoco_coverage_gaps_caps_the_limit_at_max_results() -> Result<()> {
    let fixture = Fixture::with_limits(&[("MAX_RESULTS", "2")]).await?;
    let classes = ["First", "Second", "Third"]
        .map(|name| {
            format!(
                r#"<class name="org/example/{name}"><counter type="LINE" missed="1" covered="1"/></class>"#
            )
        })
        .concat();
    std::fs::write(
        jacoco_report(&fixture.project),
        format!(r#"<report><package name="org/example">{classes}</package></report>"#),
    )?;

    let gaps = fixture
        .call("get_jacoco_coverage_gaps", json!({ "limit": 100 }))
        .await?;
    assert_eq!(gaps["gaps"].as_array().map(Vec::len), Some(2));
    assert_eq!(gaps["incomplete"], true);

    fixture.stop().await
}

#[tokio::test]
async fn list_maven_test_classes_lists_the_test_sources() -> Result<()> {
    let fixture = Fixture::start().await?;

    let tests = fixture.call("list_maven_test_classes", json!({})).await?;
    assert_eq!(
        tests,
        json!({ "results": ["org.example.FooTest"], "source": "files", "truncated": false })
    );

    fixture.stop().await
}

#[tokio::test]
async fn list_maven_test_classes_reports_empty_results_and_unknown_modules() -> Result<()> {
    let fixture = Fixture::start().await?;

    let tests = fixture
        .call("list_maven_test_classes", json!({ "query": "absent" }))
        .await?;
    assert_eq!(tests["results"], json!([]));
    assert_eq!(tests["truncated"], false);
    let error = fixture
        .invalid_params("list_maven_test_classes", json!({ "module": "absent" }))
        .await;
    assert!(error.contains("unknown reactor module"), "{error}");

    fixture.stop().await
}

#[tokio::test]
async fn list_maven_test_classes_caps_the_limit_at_max_results() -> Result<()> {
    let fixture = Fixture::with_limits(&[("MAX_RESULTS", "2")]).await?;
    let sources = fixture.server.project_path().expect("fixture project");
    for name in ["SecondTest", "ThirdTest"] {
        std::fs::write(
            sources.join(format!("src/test/java/org/example/{name}.java")),
            format!("package org.example; class {name} {{}}"),
        )?;
    }

    let tests = fixture
        .call("list_maven_test_classes", json!({ "limit": 100 }))
        .await?;
    assert_eq!(
        tests["results"],
        json!(["org.example.FooTest", "org.example.SecondTest"])
    );
    assert_eq!(tests["truncated"], true);

    fixture.stop().await
}
