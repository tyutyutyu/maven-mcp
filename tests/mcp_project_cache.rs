//! The in-memory project index cache over STDIO: reuse, invalidation, refresh, eviction
//! and builds that overlap changes.

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{arguments, call, call_error};
use support::debug_log::StderrLog;
use support::project::{
    LONG_MAVEN, assert_refreshed, class_list, class_names, controlled_project, extra_projects,
    names, object_keys, readme_json_blocks, repository_jar, repository_snapshot, runtime_status,
};
use support::requests::wait_for_file;

#[tokio::test]
async fn scoped_index_is_reused_until_a_relevant_file_or_maven_run_changes_it() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;

    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );
    assert_eq!(support::controlled_classpath_runs(&project), 1, "reuse");

    // A changed classpath JAR is detected without any Maven execution.
    support::write_class_jar(
        &repository_jar(&project, "alpha"),
        &class_list(&["org/t/AlphaOne", "org/t/AlphaTwo"]),
    )?;
    assert_eq!(
        class_names(&client, &project, "Alpha").await?,
        names(&["org.t.AlphaOne", "org.t.AlphaTwo"])
    );
    assert_eq!(
        support::controlled_classpath_runs(&project),
        2,
        "JAR change"
    );

    // A POM edit invalidates the index and re-reads the model.
    let pom = project.join("pom.xml");
    let edited = std::fs::read_to_string(&pom)?.replace("</project>", "<!-- edit --></project>");
    std::fs::write(&pom, edited)?;
    class_names(&client, &project, "Alpha").await?;
    assert_eq!(
        support::controlled_classpath_runs(&project),
        3,
        "POM change"
    );

    // So does a wrapper change, and the new classpath is what gets indexed.
    support::set_controlled_classpath(
        &project,
        &[
            repository_jar(&project, "alpha"),
            repository_jar(&project, "beta"),
        ],
    )?;
    let wrapper = project.join("mvnw");
    let script = std::fs::read_to_string(&wrapper)?;
    std::fs::write(&wrapper, format!("{script}# edited wrapper\n"))?;
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne", "org.t.BetaOne"])
    );
    assert_eq!(
        support::controlled_classpath_runs(&project),
        4,
        "wrapper change"
    );

    // Files Maven itself rewrites never change a stamp we track, so run_maven is explicit.
    support::set_controlled_classpath(&project, &[repository_jar(&project, "beta")])?;
    assert_eq!(class_names(&client, &project, "One").await?.len(), 2);
    assert_eq!(support::controlled_classpath_runs(&project), 4);
    call(
        &client,
        "run_maven",
        json!({ "project_path": project.display().to_string(), "arguments": ["-v"] }),
    )
    .await?;
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.BetaOne"])
    );
    assert_eq!(support::controlled_classpath_runs(&project), 5, "run_maven");

    // The structured test run compiles into target, so it invalidates like run_maven.
    call(
        &client,
        "run_maven_test",
        json!({ "project_path": project.display().to_string(), "test_class": "org.t.AlphaTest" }),
    )
    .await?;
    class_names(&client, &project, "One").await?;
    assert_eq!(
        support::controlled_classpath_runs(&project),
        6,
        "run_maven_test"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn pom_reactor_changes_reach_the_next_inspection_with_and_without_run_maven() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let client = server.connect().await?;
    let inspect = || {
        call(
            &client,
            "inspect_maven_project",
            json!({ "project_path": project.display().to_string() }),
        )
    };
    let modules = |inspected: &Value| -> Vec<String> {
        inspected["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|module| module["selector"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(modules(&inspect().await?).is_empty());

    let add_module = |name: &str, existing: &str| -> Result<()> {
        std::fs::create_dir_all(project.join(name))?;
        std::fs::write(
            project.join(name).join("pom.xml"),
            format!("<project><artifactId>{name}</artifactId></project>"),
        )?;
        std::fs::write(
            project.join("pom.xml"),
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>1.0</version><packaging>pom</packaging><modules>{existing}<module>{name}</module></modules></project>"
            ),
        )?;
        Ok(())
    };
    add_module("first", "")?;
    call(
        &client,
        "run_maven",
        json!({ "project_path": project.display().to_string(), "arguments": ["-v"] }),
    )
    .await?;
    assert_eq!(modules(&inspect().await?), ["first"]);

    // A further edit is picked up on its own, without any Maven run.
    add_module("second", "<module>first</module>")?;
    assert_eq!(modules(&inspect().await?), ["first", "second"]);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn parallel_cold_requests_share_one_build_and_one_failure() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    std::fs::write(project.join("slow"), "")?;

    let (first, second, third, fourth) = tokio::join!(
        class_names(&client, &project, "One"),
        class_names(&client, &project, "One"),
        class_names(&client, &project, "alpha"),
        class_names(&client, &project, "One"),
    );
    for found in [first?, second?, fourth?] {
        assert_eq!(found, names(&["org.t.AlphaOne"]));
    }
    assert_eq!(third?, names(&["org.t.AlphaOne"]));
    assert_eq!(support::controlled_classpath_runs(&project), 1);

    // A failing build is shared by every waiter and does not poison the retry.
    call(
        &client,
        "run_maven",
        json!({ "project_path": project.display().to_string(), "arguments": ["-v"] }),
    )
    .await?;
    std::fs::write(project.join("fail-classpath"), "")?;
    let project_path = project.display().to_string();
    let failures = tokio::join!(
        call_error(
            &client,
            "search_classes",
            json!({ "project_path": project_path, "query": "One" })
        ),
        call_error(
            &client,
            "search_classes",
            json!({ "project_path": project_path, "query": "One" })
        ),
        call_error(
            &client,
            "search_classes",
            json!({ "project_path": project_path, "query": "One" })
        ),
    );
    for message in [&failures.0, &failures.1, &failures.2] {
        assert!(
            message.contains("classpath resolution failed on purpose"),
            "{message}"
        );
    }
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    std::fs::remove_file(project.join("fail-classpath"))?;
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );
    assert_eq!(support::controlled_classpath_runs(&project), 3);

    client.cancel().await?;
    Ok(())
}

async fn invalidate_while_building(trigger_with_request: bool) -> Result<()> {
    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    std::fs::write(project.join("gate"), "")?;

    let building = async { class_names(&client, &project, "BetaOne").await };
    let changing = async {
        let started = project.join("classpath-started");
        for _ in 0..400 {
            if started.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(started.exists(), "the first Maven build never started");
        support::set_controlled_classpath(
            &project,
            &[
                repository_jar(&project, "alpha"),
                repository_jar(&project, "beta"),
            ],
        )?;
        let pom = project.join("pom.xml");
        let edited =
            std::fs::read_to_string(&pom)?.replace("</project>", "<!-- edit --></project>");
        std::fs::write(&pom, edited)?;
        if trigger_with_request {
            call(
                &client,
                "inspect_maven_project",
                json!({ "project_path": project.display().to_string() }),
            )
            .await?;
        }
        std::fs::remove_file(project.join("gate"))?;
        anyhow::Ok(())
    };
    let (found, changed) = tokio::join!(building, changing);
    changed?;

    // The build that started before the edit saw only `alpha`; it must not be published or
    // returned, so the request completes from the second, fresh build.
    assert_eq!(found?, names(&["org.t.BetaOne"]));
    assert_eq!(support::controlled_classpath_runs(&project), 2);
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne", "org.t.BetaOne"])
    );
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn invalidation_during_a_build_discards_the_stale_index() -> Result<()> {
    invalidate_while_building(true).await
}

#[tokio::test]
async fn project_files_changing_during_a_build_prevent_stale_publication() -> Result<()> {
    invalidate_while_building(false).await
}

#[tokio::test]
async fn refresh_rebuilds_from_the_current_project_without_touching_the_repository() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    let project_path = project.display().to_string();
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );

    // Maven rewrote the classpath without changing any file the cache stamps.
    support::set_controlled_classpath(&project, &[repository_jar(&project, "beta")])?;
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"]),
        "the cache cannot see the change on its own"
    );
    let repository_before = repository_snapshot(&project)?;

    let refreshed = call(
        &client,
        "refresh_maven_project",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_refreshed(&refreshed);
    assert_eq!(refreshed["index"]["jar_count"], 1, "{refreshed}");
    assert_eq!(support::controlled_classpath_runs(&project), 2);
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.BetaOne"])
    );
    assert_eq!(
        support::controlled_classpath_runs(&project),
        2,
        "the refreshed index is cached"
    );
    assert_eq!(repository_snapshot(&project)?, repository_before);

    // The model is re-read too, even though no stamped file changed.
    std::fs::create_dir_all(project.join("late"))?;
    std::fs::write(
        project.join("late/pom.xml"),
        "<project><artifactId>late</artifactId></project>",
    )?;
    let pom = project.join("pom.xml");
    let original = std::fs::read(&pom)?;
    std::fs::write(
        &pom,
        "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>fixture-project</artifactId><version>1.0</version><packaging>pom</packaging><modules><module>late</module></modules></project>",
    )?;
    assert_refreshed(
        &call(
            &client,
            "refresh_maven_project",
            json!({ "project_path": project_path }),
        )
        .await?,
    );
    let inspected = call(
        &client,
        "inspect_maven_project",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(inspected["modules"][0]["selector"], "late");
    std::fs::write(&pom, original)?;

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_requires_a_trusted_project_and_changes_nothing_otherwise() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let other_server = TestServer::start_with_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    class_names(&client, &project, "One").await?;

    let untrusted = call_error(
        &client,
        "refresh_maven_project",
        json!({ "project_path": other_server.project_path().unwrap().display().to_string() }),
    )
    .await;
    assert!(
        untrusted.contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES"),
        "{untrusted}"
    );
    let relative = call_error(
        &client,
        "refresh_maven_project",
        json!({ "project_path": "relative/project" }),
    )
    .await;
    assert!(relative.contains("absolute"), "{relative}");
    for error in [&untrusted, &relative] {
        assert!(
            !error.contains("invalidated but the refresh did not complete"),
            "a rejected path invalidates nothing: {error}"
        );
    }
    assert_eq!(support::controlled_classpath_runs(&project), 1);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn refreshing_one_project_leaves_another_projects_cache_alone() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 2)?;
    let (first, second) = (&projects[0], &projects[1]);
    support::write_class_jar(
        &repository_jar(first, "beta"),
        &class_list(&["org/t/BetaOne"]),
    )?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    for project in [first, second] {
        assert_eq!(
            class_names(&client, project, "One").await?,
            names(&["org.t.AlphaOne"])
        );
    }
    let repository_before = repository_snapshot(first)?;

    for project in [first, second] {
        support::set_controlled_classpath(project, &[repository_jar(first, "beta")])?;
    }
    assert_refreshed(
        &call(
            &client,
            "refresh_maven_project",
            json!({ "project_path": first.display().to_string() }),
        )
        .await?,
    );

    assert_eq!(
        class_names(&client, first, "One").await?,
        names(&["org.t.BetaOne"])
    );
    assert_eq!(
        class_names(&client, second, "One").await?,
        names(&["org.t.AlphaOne"]),
        "the other project keeps its cached index"
    );
    assert_eq!(support::controlled_classpath_runs(first), 2);
    assert_eq!(support::controlled_classpath_runs(second), 1);
    assert_eq!(repository_snapshot(first)?, repository_before);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_during_a_running_build_prevents_the_old_build_from_publishing() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let settings = [LONG_MAVEN, &[("RUST_LOG", "maven_mcp=debug")]].concat();
    let (client, _, stderr) = server.connect_with_stderr(&settings).await?;
    let stderr = StderrLog::capture(stderr);
    let project_path = project.display().to_string();
    std::fs::write(project.join("gate"), "")?;

    let building = class_names(&client, &project, "One");
    let refreshing = async {
        wait_for_file(&project.join("classpath-started")).await?;
        // The running build already read the old classpath.
        support::set_controlled_classpath(
            &project,
            &[
                repository_jar(&project, "alpha"),
                repository_jar(&project, "beta"),
            ],
        )?;
        let refresh = call(
            &client,
            "refresh_maven_project",
            json!({ "project_path": project_path }),
        );
        // Maven is released only once the refresh invalidated the project.
        let release = async {
            stderr
                .wait_for(|line| {
                    support::debug_log::has_message(line, "project cache invalidated")
                        && support::debug_log::field(line, "reason") == Some("refresh")
                })
                .await?;
            std::fs::remove_file(project.join("gate"))?;
            anyhow::Ok(())
        };
        let (refreshed, released) = tokio::join!(refresh, release);
        released?;
        refreshed
    };
    let (found, refreshed) = tokio::join!(building, refreshing);
    assert_refreshed(&refreshed?);
    found?;

    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne", "org.t.BetaOne"]),
        "the build that started before the refresh must not have been published"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn failed_refresh_is_an_error_and_leaves_the_project_invalidated() -> Result<()> {
    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    let project_path = project.display().to_string();
    class_names(&client, &project, "One").await?;

    std::fs::write(project.join("fail-classpath"), "")?;
    let failure = call_error(
        &client,
        "refresh_maven_project",
        json!({ "project_path": project_path }),
    )
    .await;
    assert!(
        failure.contains("invalidated but the refresh did not complete"),
        "{failure}"
    );
    assert!(
        failure.contains("classpath resolution failed on purpose"),
        "{failure}"
    );
    let search = call_error(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "One" }),
    )
    .await;
    assert!(
        search.contains("classpath resolution failed on purpose"),
        "the old index must not be served after a failed refresh: {search}"
    );

    std::fs::remove_file(project.join("fail-classpath"))?;
    assert_refreshed(
        &call(
            &client,
            "refresh_maven_project",
            json!({ "project_path": project_path }),
        )
        .await?,
    );
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn the_documented_refresh_example_runs_and_reports_the_documented_fields() -> Result<()> {
    let blocks = readme_json_blocks("docs/index-lifecycle.md", "## Explicit refresh")?;
    let [request, documented] = blocks.as_slice() else {
        panic!("Explicit refresh must document one request and one response: {blocks:?}");
    };
    assert_eq!(request["method"], "tools/call", "{request}");
    let tool = request["params"]["name"]
        .as_str()
        .expect("the example names a tool");
    let mut arguments = request["params"]["arguments"].clone();
    assert_eq!(object_keys(&arguments), BTreeSet::from(["project_path"]));
    assert!(
        arguments["project_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).is_absolute()),
        "the documented project_path must be absolute: {arguments}"
    );

    let (server, project) = controlled_project().await?;
    let (client, _) = server.connect_with_limits(LONG_MAVEN).await?;
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.AlphaOne"])
    );
    // A classpath change that no stamp shows, the case the refresh workflow exists for.
    support::set_controlled_classpath(&project, &[repository_jar(&project, "beta")])?;
    arguments["project_path"] = json!(project.display().to_string());
    let refreshed = call(&client, tool, arguments).await?;

    assert_eq!(object_keys(&refreshed), object_keys(documented));
    assert_eq!(
        object_keys(&refreshed["index"]),
        object_keys(&documented["index"])
    );
    for (field, value) in documented.as_object().expect("a JSON object") {
        if field != "index" {
            assert_eq!(&refreshed[field], value, "{field} in {refreshed}");
        }
    }
    for (field, value) in refreshed["index"].as_object().expect("index statistics") {
        if field == "stale_reactor_outputs" {
            assert_eq!(value, &documented["index"][field], "{refreshed}");
        } else {
            assert!(value.is_u64(), "{field} must be a count: {refreshed}");
        }
    }
    assert_eq!(refreshed["index"]["jar_count"], 1, "{refreshed}");
    assert_eq!(
        class_names(&client, &project, "One").await?,
        names(&["org.t.BetaOne"]),
        "after the documented refresh the next search sees the change"
    );
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_cold_builds_do_not_pin_runners_beyond_the_limit() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let runtime = tempfile::tempdir()?;
    let projects = extra_projects(&server, 7)?;
    let (client, pid) = server
        .connect_with_limits(&[
            ("MAX_PROJECT_INDEXES", "1"),
            ("MAVEN_TIMEOUT_SECONDS", "30"),
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
        ])
        .await?;

    for project in &projects {
        std::fs::write(project.join("gate"), "")?;
        let handle = client
            .send_cancellable_request(
                rmcp::model::ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                    CallToolRequestParams::new("search_classes").with_arguments(arguments(json!({
                        "project_path": project.display().to_string(),
                        "query": "One",
                    }))),
                )),
                rmcp::service::PeerRequestOptions::no_options(),
            )
            .await?;
        let started = project.join("classpath-started");
        for _ in 0..400 {
            if started.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(started.exists(), "the cold build never started");
        handle.cancel(Some("regression".to_owned())).await?;
    }
    for project in &projects {
        std::fs::remove_file(project.join("gate"))?;
    }

    // The next request re-applies the limits; cancelled builds no longer hold their runners.
    assert_eq!(class_names(&client, &projects[0], "One").await?.len(), 1);
    let cache = runtime_status(runtime.path(), pid)?["cache"].clone();
    assert!(cache["runners"].as_u64().unwrap() <= 4, "{cache}");
    assert!(cache["entries"].as_u64().unwrap() <= 1, "{cache}");
    assert!(cache["retained_bytes"].as_u64().unwrap() <= cache["max_bytes"].as_u64().unwrap());

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn runner_and_index_caches_stay_bounded_while_switching_projects() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let runtime = tempfile::tempdir()?;
    let projects = extra_projects(&server, 7)?;
    let (client, pid) = server
        .connect_with_limits(&[
            ("MAX_PROJECT_INDEXES", "1"),
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
        ])
        .await?;

    let mut plateau = Vec::new();
    for round in 0..4 {
        for project in &projects {
            assert_eq!(class_names(&client, project, "One").await?.len(), 1);
        }
        let cache = runtime_status(runtime.path(), pid)?["cache"].clone();
        assert!(cache["entries"].as_u64().unwrap() <= 1, "{cache}");
        assert!(cache["runners"].as_u64().unwrap() <= 4, "{cache}");
        assert!(cache["retained_bytes"].as_u64().unwrap() <= cache["max_bytes"].as_u64().unwrap());
        plateau.push((
            cache["entries"].clone(),
            cache["runners"].clone(),
            cache["retained_bytes"].clone(),
        ));
        assert!(
            cache["evictions"].as_u64().unwrap() >= 6 * (round + 1) - 1,
            "{cache}"
        );
    }
    assert!(
        plateau.windows(2).all(|pair| pair[0] == pair[1]),
        "{plateau:?}"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn byte_budget_evicts_indexes_and_rejects_builds_that_cannot_fit() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 2)?;
    let (first, second) = (projects[0].clone(), projects[1].clone());
    let runtime = tempfile::tempdir()?;
    let runtime_dir = runtime.path().to_str().unwrap();

    let (client, pid) = server
        .connect_with_limits(&[("MAVEN_MCP_RUNTIME_DIR", runtime_dir)])
        .await?;
    class_names(&client, &first, "One").await?;
    let one_project = runtime_status(runtime.path(), pid)?["cache"]["retained_bytes"]
        .as_u64()
        .unwrap();
    client.cancel().await?;

    // Room for one project (runner and index) plus slack, not for two.
    let limit = (one_project + 2_000).to_string();
    let (client, pid) = server
        .connect_with_limits(&[
            ("MAVEN_MCP_RUNTIME_DIR", runtime_dir),
            ("MAX_PROJECT_INDEX_BYTES", &limit),
        ])
        .await?;
    class_names(&client, &first, "One").await?;
    class_names(&client, &second, "One").await?;
    class_names(&client, &first, "One").await?;
    let cache = runtime_status(runtime.path(), pid)?["cache"].clone();
    assert_eq!(cache["entries"], 1, "{cache}");
    assert!(cache["evictions"].as_u64().unwrap() >= 2, "{cache}");
    assert!(
        cache["retained_bytes"].as_u64().unwrap() <= one_project + 2_000,
        "{cache}"
    );
    client.cancel().await?;

    // A budget below even one runner cannot hold a build: the error names the limit.
    let (client, _) = server
        .connect_with_limits(&[("MAX_PROJECT_INDEX_BYTES", "1")])
        .await?;
    let message = call_error(
        &client,
        "search_classes",
        json!({ "project_path": first.display().to_string(), "query": "One" }),
    )
    .await;
    assert!(message.contains("MAX_PROJECT_INDEX_BYTES"), "{message}");
    client.cancel().await?;
    Ok(())
}

/// Repeats a write on its own thread until dropped, like an IDE that keeps compiling while
/// the developer types.
struct RepeatedWrite {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RepeatedWrite {
    fn start(write: impl Fn() -> Result<()> + Send + 'static) -> Self {
        Self::start_every(std::time::Duration::from_millis(50), write)
    }

    fn start_every(
        pause: std::time::Duration,
        write: impl Fn() -> Result<()> + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                write().expect("the repeated write succeeds");
                std::thread::sleep(pause);
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for RepeatedWrite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A controlled project with `alpha` and a root `target/classes` on the classpath. The class
/// directory is large enough that indexing it takes longer than the pause between two
/// repeated writes, so every build sees at least one of them.
async fn busy_reactor_project() -> Result<(TestServer, PathBuf)> {
    let (server, project) = controlled_project().await?;
    let classes = project.join("target/classes");
    let busy = (0..4_000)
        .map(|number| format!("org/example/Busy{number:04}"))
        .collect::<Vec<_>>();
    support::write_class_directory(&classes, &busy)?;
    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha"), classes])?;
    Ok((server, project))
}

#[tokio::test]
async fn a_continuously_rewritten_class_directory_publishes_a_stale_index() -> Result<()> {
    let (server, project) = busy_reactor_project().await?;
    let class_file = project.join("target/classes/org/example/Busy0000.class");
    let bytes = std::fs::read(&class_file)?;
    let (client, _) = server
        .connect_with_limits(&[("MAVEN_TIMEOUT_SECONDS", "30")])
        .await?;
    let arguments = json!({ "project_path": project.display().to_string() });

    let writer = RepeatedWrite::start(move || Ok(std::fs::write(&class_file, &bytes)?));
    let found = class_names(&client, &project, "Busy0001").await?;
    assert_eq!(found, names(&["org.example.Busy0001"]));
    assert_eq!(
        support::controlled_classpath_runs(&project),
        2,
        "one retry, then the stale index is published"
    );
    let stats = call(&client, "index_stats", arguments.clone()).await?;
    assert_eq!(stats["stale_reactor_outputs"], true, "{stats}");
    drop(writer);

    // The next request indexes the class directory again, now without concurrent writes.
    let stats = call(&client, "index_stats", arguments).await?;
    assert_eq!(stats["stale_reactor_outputs"], false, "{stats}");
    assert_eq!(stats["class_count"], 4_001, "{stats}");
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_request_joining_another_requests_build_still_converges() -> Result<()> {
    let (server, project) = busy_reactor_project().await?;
    let class_file = project.join("target/classes/org/example/Busy0000.class");
    let bytes = std::fs::read(&class_file)?;
    let (client, _, stderr) = server
        .connect_with_stderr(&[
            ("MAVEN_TIMEOUT_SECONDS", "30"),
            ("RUST_LOG", "maven_mcp=debug"),
        ])
        .await?;
    let stderr = StderrLog::capture(stderr);
    // Only a discarded first build lets the second request start, so the writes are close
    // enough together to hit even a short build.
    let writer = RepeatedWrite::start_every(std::time::Duration::from_millis(5), move || {
        Ok(std::fs::write(&class_file, &bytes)?)
    });
    let gate = project.join("gate");

    // The second request starts a build while the first one waits after its discarded build;
    // the gate holds that build until the first request has joined it.
    let first = class_names(&client, &project, "Busy0001");
    let second = async {
        stderr
            .wait_for_count(1, std::time::Duration::from_secs(60), |line| {
                line.contains("project index build stale; retrying")
            })
            .await?;
        std::fs::write(&gate, "")?;
        let search = class_names(&client, &project, "Busy0002");
        // One miss of each request, and one of the retry: whichever of the two came second
        // to the shared build has joined it.
        let release = async {
            stderr
                .wait_for_count(3, std::time::Duration::from_secs(30), |line| {
                    support::debug_log::has_message(line, "project index cache miss")
                })
                .await?;
            std::fs::remove_file(&gate)?;
            anyhow::Ok(())
        };
        let (found, released) = tokio::join!(search, release);
        released?;
        found
    };
    let (first, second) = tokio::join!(first, second);

    assert_eq!(first?, names(&["org.example.Busy0001"]));
    assert_eq!(second?, names(&["org.example.Busy0002"]));
    assert_eq!(
        support::controlled_classpath_runs(&project),
        2,
        "the shared second build serves both requests"
    );
    drop(writer);
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_repository_jar_replaced_during_every_build_is_never_published() -> Result<()> {
    let (server, project) = busy_reactor_project().await?;
    let alpha = repository_jar(&project, "alpha");
    let (client, _) = server
        .connect_with_limits(&[("MAVEN_TIMEOUT_SECONDS", "30")])
        .await?;

    // Replace the content once, then only move the modification time: a loop that writes
    // file data can stall for longer than one build, which would then be published.
    support::write_class_jar(&alpha, &class_list(&["org/t/AlphaTwo"]))?;
    let writer = RepeatedWrite::start_every(std::time::Duration::from_millis(1), move || {
        std::fs::File::options()
            .write(true)
            .open(&alpha)?
            .set_modified(std::time::SystemTime::now())?;
        Ok(())
    });
    let error = call_error(
        &client,
        "search_classes",
        json!({ "project_path": project.display().to_string(), "query": "Alpha" }),
    )
    .await;
    assert!(error.contains("the project changed repeatedly"), "{error}");
    assert_eq!(support::controlled_classpath_runs(&project), 4);
    drop(writer);

    let found = class_names(&client, &project, "Alpha").await?;
    assert_eq!(found, names(&["org.t.AlphaTwo"]));
    client.cancel().await?;
    Ok(())
}
