//! The project inspection tools over STDIO: inspection, trust and symlink boundaries,
//! effective POM, dependencies, classpath, test classes and coverage.

#[path = "support/annotated_class.rs"]
mod annotated_class;
mod support;

use std::path::{Path, PathBuf};

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{
    SECRET_MARKER, arguments, assert_no_secret_or_host_path, call, call_error, structured,
};
use support::project::project_client;

#[tokio::test]
async fn effective_pom_validates_complete_xml_through_stdio() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let client = server.connect().await?;
    let project = server.project_path().unwrap();
    let fixture = project.join(".effective-pom-fixture.xml");
    for (xml, expected_ids) in [
        (
            "<?xml version=\"1.0\"?>\n<!-- generated -->\n  <projects xmlns=\"http://maven.apache.org/POM/4.0.0\"><project><artifactId>a</artifactId></project><project><artifactId>b</artifactId></project></projects>\n",
            vec!["a", "b"],
        ),
        (
            "<?xml version=\"1.0\"?><!-- generated --><m:project xmlns:m=\"http://maven.apache.org/POM/4.0.0\"><m:artifactId>solo</m:artifactId></m:project>",
            vec!["solo"],
        ),
    ] {
        std::fs::write(&fixture, xml)?;
        let result = structured(
            client
                .call_tool(
                    CallToolRequestParams::new("get_effective_pom").with_arguments(arguments(
                        json!({ "project_path": project.display().to_string() }),
                    )),
                )
                .await?,
        );
        assert_eq!(result["status"], "available");
        let ids: Vec<_> = result["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|project| project["coordinate"]["artifact_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected_ids);
    }
    for xml in [
        "<other/>",
        "<projects><project><artifactId>a</artifactId>",
        "<project/><other>",
        "<project><artifactId>a</artifactId></project><other>",
        "<projects><project><artifactId>a</artifactId></project></projects><project/>",
        "<project/>",
        "<project><artifactId>a</artifactId></project>text",
    ] {
        std::fs::write(&fixture, xml)?;
        let result = structured(
            client
                .call_tool(
                    CallToolRequestParams::new("get_effective_pom").with_arguments(arguments(
                        json!({ "project_path": project.display().to_string() }),
                    )),
                )
                .await?,
        );
        assert_eq!(result["status"], "invalid", "{xml}");
        assert_eq!(result["projects"], json!([]), "{xml}");
        assert!(!result["error"].as_str().unwrap().is_empty(), "{xml}");
    }
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn inspect_reports_the_trusted_wrapper_project() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let project = call(
        &client,
        "inspect_maven_project",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(project["artifact_id"], "fixture-project");
    assert_eq!(project["wrapper"], true);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn inspect_reports_relative_file_profile_and_skipped_modules() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;
    let project = Path::new(&project_path);
    let pom = |relative: &str, artifact_id: &str, body: &str| -> Result<()> {
        let path = project.join(relative);
        std::fs::create_dir_all(path.parent().expect("a POM has a directory"))?;
        std::fs::write(
            path,
            format!("<project><artifactId>{artifact_id}</artifactId>{body}</project>"),
        )?;
        Ok(())
    };
    let inspect = || {
        call(
            &client,
            "inspect_maven_project",
            json!({ "project_path": project_path }),
        )
    };
    pom(
        "pom.xml",
        "fixture-project",
        "<packaging>pom</packaging>\
         <modules><module>../shared</module><module>sub/pom-x.xml</module>\
         <module>generated</module><module>../../../../outside</module></modules>\
         <profiles><profile><id>it</id><modules><module>integration</module></modules>\
         </profile></profiles>",
    )?;
    pom("../shared/pom.xml", "shared", "")?;
    pom("sub/pom-x.xml", "sub-x", "")?;
    pom("integration/pom.xml", "integration", "")?;

    let inspected = inspect().await?;

    assert_eq!(
        inspected["modules"],
        json!([
            { "selector": "../shared", "artifact_id": "shared", "packaging": "jar", "modules": [] },
            {
                "selector": "integration",
                "artifact_id": "integration",
                "packaging": "jar",
                "modules": [],
                "profile": "it"
            },
            { "selector": "sub/pom-x.xml", "artifact_id": "sub-x", "packaging": "jar", "modules": [] }
        ])
    );
    assert_eq!(
        inspected["skipped_modules"],
        json!([
            { "path": "../../../../outside", "reason": "outside_trusted_directory" },
            { "path": "generated", "reason": "missing" }
        ])
    );

    // A module that appears, as one that a profile generates does, is read by the next call.
    pom("generated/pom.xml", "generated", "")?;
    let inspected = inspect().await?;
    assert_eq!(inspected["modules"][1]["selector"], "generated");
    assert_eq!(
        inspected["skipped_modules"].as_array().map(Vec::len),
        Some(1)
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn project_tools_reject_projects_outside_the_trusted_tree() -> Result<()> {
    let (_server, client, _) = project_client().await?;
    let other_server = TestServer::start_with_project().await?;
    let other_project_path = other_server.project_path().unwrap().display().to_string();

    for tool in ["inspect_maven_project", "get_last_maven_test_failures"] {
        let untrusted =
            call_error(&client, tool, json!({ "project_path": other_project_path })).await;
        assert!(
            untrusted.contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES"),
            "{tool}: {untrusted}"
        );
    }

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn untrusted_project_paths_share_one_error_whatever_they_name() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let base = server
        .trusted_project_directory()
        .expect("a trusted directory")
        .canonicalize()?;
    let trusted = base.join("nested");
    // A sibling whose name extends the trusted directory's name is not inside it.
    let sibling = base.join("nested-evil");
    std::fs::create_dir_all(sibling.join("project"))?;
    std::fs::create_dir(sibling.join("empty"))?;
    std::fs::write(sibling.join("project/pom.xml"), "<project/>")?;
    std::fs::write(sibling.join("file"), "")?;
    std::os::unix::fs::symlink(sibling.join("project"), trusted.join("outward"))?;
    std::os::unix::fs::symlink(sibling.join("missing"), trusted.join("dangling"))?;
    std::fs::create_dir(trusted.join("empty"))?;

    let trusted_value = trusted.display().to_string();
    let (client, _) = server
        .connect_with_limits(&[("MAVEN_TRUSTED_PROJECT_DIRECTORIES", &trusted_value)])
        .await?;
    let inspect = |path: PathBuf| json!({ "project_path": path.display().to_string() });
    let search =
        |path: PathBuf| json!({ "project_path": path.display().to_string(), "query": "Helper" });

    for accepted in [
        "projects/fixture-project",
        "empty/../projects/./fixture-project",
    ] {
        let project = call(
            &client,
            "inspect_maven_project",
            inspect(trusted.join(accepted)),
        )
        .await?;
        assert_eq!(project["artifact_id"], "fixture-project", "{accepted}");
        call(&client, "search_classes", search(trusted.join(accepted))).await?;
    }
    let no_pom = call_error(
        &client,
        "inspect_maven_project",
        inspect(trusted.join("empty")),
    )
    .await;
    assert!(no_pom.contains("must contain a pom.xml"), "{no_pom}");

    let expected = call_error(
        &client,
        "inspect_maven_project",
        inspect(sibling.join("project")),
    )
    .await;
    assert!(
        expected.contains("not a trusted project")
            && expected.contains("MAVEN_TRUSTED_PROJECT_DIRECTORIES"),
        "{expected}"
    );
    assert_no_secret_or_host_path(&Value::String(expected.clone()), &base);
    for rejected in [
        "nested-evil/project",
        "nested-evil/empty",
        "nested-evil/file",
        "nested-evil/missing",
        "nested/../nested-evil/project",
        "nested/../nested-evil/missing",
        "nested/outward",
        "nested/outward/missing",
        "nested/dangling",
        // Leaving the tree and returning must not tell whether the visited entry exists.
        "nested-evil/empty/../../nested/projects/fixture-project",
        "nested-evil/missing/../../nested/projects/fixture-project",
    ] {
        for (tool, request) in [
            ("inspect_maven_project", inspect(base.join(rejected))),
            ("search_classes", search(base.join(rejected))),
        ] {
            let error = call_error(&client, tool, request).await;
            assert_eq!(error, expected, "{tool}: {rejected}");
        }
    }

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_wrapper_symlinked_outside_the_project_is_never_started() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;
    let project = Path::new(&project_path);
    let outside = tempfile::TempDir::new()?;
    let outside_path = outside.path().canonicalize()?;
    std::fs::write(
        project.join("mvnw"),
        format!("#!/bin/sh\n: > child-started\nprintf '%s\\n' '{SECRET_MARKER}'\n"),
    )?;
    support::move_behind_outward_symlink(project, "mvnw", &outside_path)?;

    // Inspection starts nothing, so it only has to keep the link target to itself.
    let inspected = call(
        &client,
        "inspect_maven_project",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_no_secret_or_host_path(&inspected, &outside_path);

    for (tool, request) in [
        (
            "run_maven",
            json!({ "project_path": project_path, "arguments": ["validate"] }),
        ),
        (
            "run_maven_lifecycle",
            json!({ "project_path": project_path, "phase": "compile" }),
        ),
        (
            "run_maven_test",
            json!({ "project_path": project_path, "test_class": "org.example.FooTest" }),
        ),
    ] {
        let refused = call(&client, tool, request).await?;
        assert!(
            refused
                .to_string()
                .contains("Maven wrapper escaped the configured project root"),
            "{tool}: {refused}"
        );
        assert_no_secret_or_host_path(&refused, &outside_path);
    }
    let index = call_error(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "Helper" }),
    )
    .await;
    assert!(
        index.contains("Maven wrapper escaped the configured project root"),
        "{index}"
    );
    assert_no_secret_or_host_path(&Value::String(index), &outside_path);
    assert!(!project.join("child-started").exists());

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_surefire_report_directory_symlinked_outside_the_project_is_not_read() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;
    let project = Path::new(&project_path);
    let outside = tempfile::TempDir::new()?;
    let outside_path = outside.path().canonicalize()?;
    std::fs::create_dir_all(project.join("target/surefire-reports"))?;
    support::move_behind_outward_symlink(project, "target/surefire-reports", &outside_path)?;
    // The fixture wrapper writes its report through the link, so the run itself updates it.
    let request = json!({ "project_path": project_path, "test_class": "org.example.FooTest" });

    let tested = call(&client, "run_maven_test", request).await?;

    assert!(
        outside_path
            .join("surefire-reports/TEST-org.example.FooTest.xml")
            .is_file()
    );
    assert_eq!(tested["report_status"], "missing", "{tested}");
    assert!(tested["tests_executed"].is_null(), "{tested}");
    assert_no_secret_or_host_path(&tested, &outside_path);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_jacoco_report_symlinked_outside_the_project_is_not_read() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;
    let project = Path::new(&project_path);
    let outside = tempfile::TempDir::new()?;
    let outside_path = outside.path().canonicalize()?;
    let report = "target/site/jacoco/jacoco.xml";
    std::fs::write(
        project.join(report),
        format!(
            r#"<report><package name="{SECRET_MARKER}"><class name="{SECRET_MARKER}/Outside"><counter type="LINE" missed="7" covered="3"/></class></package><counter type="LINE" missed="7" covered="3"/></report>"#
        ),
    )?;
    support::move_behind_outward_symlink(project, report, &outside_path)?;

    for tool in ["get_jacoco_coverage", "get_jacoco_coverage_gaps"] {
        let coverage = call(&client, tool, json!({ "project_path": project_path })).await?;
        assert_eq!(coverage["status"], "missing", "{tool}: {coverage}");
        assert_no_secret_or_host_path(&coverage, &outside_path);
    }

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_test_source_directory_symlinked_outside_the_project_is_not_listed() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;
    let project = Path::new(&project_path);
    let outside = tempfile::TempDir::new()?;
    let outside_path = outside.path().canonicalize()?;
    std::fs::write(
        project.join(format!(
            "src/test/java/org/example/{SECRET_MARKER}Test.java"
        )),
        "package org.example;",
    )?;
    support::move_behind_outward_symlink(project, "src/test/java", &outside_path)?;

    let listed = call(
        &client,
        "list_maven_test_classes",
        json!({ "project_path": project_path }),
    )
    .await?;

    assert_eq!(listed["results"], json!([]), "{listed}");
    assert_no_secret_or_host_path(&listed, &outside_path);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn lifecycle_compile_reports_success() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let lifecycle = call(
        &client,
        "run_maven_lifecycle",
        json!({ "project_path": project_path, "phase": "compile" }),
    )
    .await?;
    assert_eq!(lifecycle["outcome"], "success");

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn test_class_listing_reports_the_fixture_test() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let tests = call(
        &client,
        "list_maven_test_classes",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(
        tests,
        json!({ "results": ["org.example.FooTest"], "source": "files", "truncated": false })
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn test_class_listing_reads_compiled_classes_and_filters_them() -> Result<()> {
    let (server, client, project_path) = project_client().await?;
    let classes = server
        .project_path()
        .expect("fixture project")
        .join("target/test-classes");
    for (name, annotations) in [
        ("org/example/FooTest", [].as_slice()),
        (
            "org/example/FooTest$Inner",
            &["org.junit.jupiter.api.Nested"],
        ),
        ("org/example/TestHelper", &[]),
    ] {
        annotated_class::TestClassFile {
            name,
            annotations,
            ..Default::default()
        }
        .write(&classes);
    }

    let list = |arguments: Value| {
        let mut request = json!({ "project_path": project_path });
        request
            .as_object_mut()
            .expect("request object")
            .extend(self::arguments(arguments));
        call(&client, "list_maven_test_classes", request)
    };
    assert_eq!(
        list(json!({})).await?,
        json!({
            "results": ["org.example.FooTest", "org.example.FooTest$Inner"],
            "source": "classes",
            "truncated": false
        })
    );
    assert_eq!(
        list(json!({ "query": "inner" })).await?["results"],
        json!(["org.example.FooTest$Inner"])
    );
    let limited = list(json!({ "limit": 1 })).await?;
    assert_eq!(limited["results"], json!(["org.example.FooTest"]));
    assert_eq!(limited["truncated"], true);
    let error = call_error(
        &client,
        "list_maven_test_classes",
        json!({ "project_path": project_path, "module": "missing" }),
    )
    .await;
    assert!(
        error.contains("-32602") && error.contains("unknown reactor module"),
        "{error}"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn focused_test_run_is_reported_and_remembered() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let focused = call(
        &client,
        "run_maven_test",
        json!({ "project_path": project_path, "test_class": "org.example.FooTest" }),
    )
    .await?;
    assert_eq!(focused["report_status"], "available");
    assert_eq!(focused["summary"]["passed"], 1);
    let last_failures = call(
        &client,
        "get_last_maven_test_failures",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(last_failures["available"], true);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn effective_pom_reports_the_project_coordinate() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let effective = call(
        &client,
        "get_effective_pom",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(effective["status"], "available");
    assert_eq!(
        effective["projects"][0]["coordinate"]["artifact_id"],
        "fixture-project"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn dependency_tree_reports_the_direct_dependency_with_scope_and_depth() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let dependency_tree = call(
        &client,
        "get_dependency_tree",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(dependency_tree["dependencies"].as_array().unwrap().len(), 1);
    assert_eq!(
        dependency_tree["dependencies"][0]["coordinate"],
        "org.libs:helper:2.0"
    );
    assert_eq!(dependency_tree["dependencies"][0]["scope"], "compile");
    assert_eq!(dependency_tree["dependencies"][0]["depth"], 1);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn dependency_resolution_explains_the_selected_artifact() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let resolution = call(
        &client,
        "explain_dependency_resolution",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert!(matches!(
        resolution["status"].as_str(),
        Some("available" | "incomplete")
    ));
    assert_eq!(
        resolution["explanations"][0]["artifact"],
        "org.libs:helper:jar"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn test_classpath_lists_normalized_artifact_coordinates() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let classpath = call(
        &client,
        "get_maven_classpath",
        json!({ "project_path": project_path, "kind": "test" }),
    )
    .await?;
    assert_eq!(classpath["artifacts"], json!(["org.libs:helper:2.0"]));

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn jacoco_coverage_reads_the_existing_report() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let coverage = call(
        &client,
        "get_jacoco_coverage",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(coverage["status"], "available");
    assert_eq!(coverage["reports"][0]["metrics"]["lines"]["covered"], 9);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn jacoco_coverage_gaps_rank_the_existing_report() -> Result<()> {
    let (_server, client, project_path) = project_client().await?;

    let gaps = call(
        &client,
        "get_jacoco_coverage_gaps",
        json!({ "project_path": project_path, "limit": 1 }),
    )
    .await?;
    assert_eq!(gaps["gaps"][0]["class_name"], "org.example.Foo");

    client.cancel().await?;
    Ok(())
}
