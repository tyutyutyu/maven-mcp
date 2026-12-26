//! Test and report handling over STDIO: request-scoped Surefire and Failsafe results,
//! report limits and blocked reports, and credential redaction of Maven output.

mod support;

use std::path::Path;

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{SECRET_MARKER, arguments, assert_no_secret_or_host_path, call, structured};
use support::project::{class_names, extra_projects, key_order, names};
use support::requests::within_budget;

async fn overlapping_report_calls(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    gate: &support::MavenReportGate,
    first: CallToolRequestParams,
    second: CallToolRequestParams,
) -> Result<(Value, Value)> {
    let first_call = client.call_tool(first);
    let second_call = async {
        gate.wait_started().await?;
        let call = client.call_tool(second);
        tokio::pin!(call);
        // A round trip establishes that competing requests have been sent while
        // the first child remains held at its marker. No elapsed delay releases it.
        tokio::select! {
            biased;
            result = &mut call => panic!("second report request completed before release: {result:?}"),
            result = client.list_all_tools() => { result?; }
        }
        gate.release()?;
        call.await.map_err(anyhow::Error::from)
    };
    let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(first_call, second_call)
    })
    .await?;
    Ok((structured(first?), structured(second?)))
}

#[tokio::test]
async fn parallel_focused_tests_keep_results_and_last_failures_request_scoped() -> Result<()> {
    for failing in [false, true] {
        let server = TestServer::start_with_project().await?;
        let project = server.project_path().unwrap();
        let body = r#"
for arg in "$@"; do case "$arg" in -Dtest=*) test_class=${arg#-Dtest=} ;; esac; done
mkdir -p target/surefire-reports
failures=0
failure=''
if [ -e .fail-tests ]; then failures=1; failure='<failure message="fixture failure"/>'; fi
printf '<testsuite tests="1" failures="%s" errors="0" skipped="0"><testcase classname="%s" name="runs">%s</testcase></testsuite>' "$failures" "$test_class" "$failure" > "target/surefire-reports/TEST-$test_class.xml"
if [ "$failures" = 1 ]; then exit 1; fi
"#;
        let gate = support::MavenReportGate::new(project, body)?;
        if failing {
            std::fs::write(project.join(".fail-tests"), "fail")?;
        }
        let client = server.connect().await?;
        let request = |test_class: &str| {
            CallToolRequestParams::new("run_maven_test").with_arguments(arguments(
                json!({"project_path": project, "test_class": test_class}),
            ))
        };
        let (first, second) =
            overlapping_report_calls(&client, &gate, request("FirstTest"), request("SecondTest"))
                .await?;
        for result in [&first, &second] {
            assert_eq!(result["report_status"], "available", "{result}");
            assert_eq!(
                result["summary"],
                json!({"passed": usize::from(!failing), "failed": usize::from(failing), "errors": 0, "skipped": 0})
            );
        }
        if failing {
            assert_eq!(first["failures"][0]["class_name"], "FirstTest");
            assert_eq!(second["failures"][0]["class_name"], "SecondTest");
        }
        let last_request = |root: &std::path::Path| {
            CallToolRequestParams::new("get_last_maven_test_failures")
                .with_arguments(arguments(json!({"project_path": root})))
        };
        let last = structured(client.call_tool(last_request(project)).await?);
        assert_eq!(last["available"], true);
        assert_eq!(last["summary"], second["summary"]);
        assert_eq!(last["failures"], second["failures"]);

        let other = server.add_trusted_project("other-test-project")?;
        assert_eq!(
            structured(client.call_tool(last_request(&other)).await?)["available"],
            false
        );
        let other_gate = support::MavenReportGate::new(&other, body)?;
        other_gate.release()?;
        std::fs::write(other.join(".fail-tests"), "fail")?;
        let other_result =
            structured(
                client
                    .call_tool(CallToolRequestParams::new("run_maven_test").with_arguments(
                        arguments(json!({"project_path": other, "test_class": "OtherTest"})),
                    ))
                    .await?,
            );
        assert_eq!(other_result["failures"][0]["class_name"], "OtherTest");
        let other_last = structured(client.call_tool(last_request(&other)).await?);
        assert_eq!(other_last["failures"], other_result["failures"]);
        assert_eq!(
            structured(client.call_tool(last_request(project)).await?),
            last
        );
        client.cancel().await?;
    }
    Ok(())
}

#[tokio::test]
async fn parallel_effective_pom_requests_keep_modules_and_projects_isolated() -> Result<()> {
    for same_project in [true, false] {
        let server = TestServer::start_with_project().await?;
        let first_project = server.project_path().unwrap();
        std::fs::write(first_project.join(".identity"), "first-project")?;
        std::fs::write(
            first_project.join("pom.xml"),
            "<project><artifactId>first-project</artifactId><packaging>pom</packaging><modules><module>alpha</module></modules></project>",
        )?;
        std::fs::create_dir(first_project.join("alpha"))?;
        std::fs::write(
            first_project.join("alpha/pom.xml"),
            "<project><artifactId>alpha</artifactId></project>",
        )?;
        let body = r#"
identity=$(cat .identity)
next_module=false
for arg in "$@"; do
  if [ "$next_module" = true ]; then identity=$arg; next_module=false; fi
  case "$arg" in
    -Doutput=*) output=${arg#-Doutput=} ;;
    --projects) next_module=true ;;
  esac
done
printf '<project><groupId>org.fixture</groupId><artifactId>%s</artifactId><version>1</version></project>' "$identity" > "$output"
"#;
        let gate = support::MavenReportGate::new(first_project, body)?;
        let second_project = if same_project {
            first_project.to_owned()
        } else {
            let other = server.add_trusted_project("second-pom-project")?;
            std::fs::write(other.join(".identity"), "second-project")?;
            support::MavenReportGate::new(&other, body)?.release()?;
            other
        };
        let client = server.connect().await?;
        let first = CallToolRequestParams::new("get_effective_pom")
            .with_arguments(arguments(json!({"project_path": first_project})));
        let second = CallToolRequestParams::new("get_effective_pom").with_arguments(arguments(json!({"project_path": second_project, "module": if same_project { Some("alpha") } else { None }})));
        let (first, second) = overlapping_report_calls(&client, &gate, first, second).await?;
        for result in [&first, &second] {
            assert_eq!(result["status"], "available", "{result}");
            assert_eq!(result["projects"].as_array().unwrap().len(), 1);
        }
        assert_eq!(
            first["projects"][0]["coordinate"]["artifact_id"],
            "first-project"
        );
        assert_eq!(
            second["projects"][0]["coordinate"]["artifact_id"],
            if same_project {
                "alpha"
            } else {
                "second-project"
            }
        );
        for project in [first_project, second_project.as_path()] {
            assert!(!project.join("target/maven-mcp/effective-pom.xml").exists());
        }
        client.cancel().await?;
    }
    Ok(())
}

#[tokio::test]
async fn report_errors_and_timeouts_release_the_permit_and_clean_effective_pom() -> Result<()> {
    for tool in ["run_maven_test", "get_effective_pom"] {
        for mode in ["invalid", "failure", "timeout"] {
            let server = TestServer::start_with_project().await?;
            let project = server.project_path().unwrap();
            let body = r#"
output=''
for arg in "$@"; do case "$arg" in -Doutput=*) output=${arg#-Doutput=} ;; -Dtest=*) test_class=${arg#-Dtest=} ;; esac; done
if [ -z "$output" ]; then
  mkdir -p target/surefire-reports
  output="target/surefire-reports/TEST-$test_class.xml"
  valid='<testsuite tests="1" failures="0" errors="0" skipped="0"><testcase classname="RecoveryTest" name="passes"/></testsuite>'
else
  valid='<project><artifactId>recovered</artifactId></project>'
fi
if [ -e .failure-mode ]; then
  mode=$(cat .failure-mode)
  if [ "$mode" = failure ]; then exit 1; fi
  printf '%s' '<broken>' > "$output"
  if [ "$mode" = timeout ]; then
    touch .report-gate/partial
    while [ ! -e .report-gate/finish ]; do sleep 0.01; done
  fi
  exit 0
fi
printf '%s' "$valid" > "$output"
"#;
            support::MavenReportGate::new(project, body)?.release()?;
            std::fs::write(project.join(".failure-mode"), mode)?;
            let (client, _) = server
                .connect_with_limits(&[("MAVEN_TIMEOUT_SECONDS", "1")])
                .await?;
            let request = |test_class: &str| {
                CallToolRequestParams::new(tool).with_arguments(arguments(
                    if tool == "run_maven_test" {
                        json!({"project_path": project, "test_class": test_class})
                    } else {
                        json!({"project_path": project})
                    },
                ))
            };
            let result = structured(
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.call_tool(request("BrokenTest")),
                )
                .await??,
            );
            let status_field = if tool == "run_maven_test" {
                "report_status"
            } else {
                "status"
            };
            assert_eq!(
                result[status_field],
                if mode == "failure" {
                    "missing"
                } else {
                    "invalid"
                },
                "{result}"
            );
            if mode == "timeout" {
                assert_eq!(result["build"]["outcome"], "timeout", "{result}");
                assert!(project.join(".report-gate/partial").exists());
            } else if mode == "failure" {
                assert_eq!(result["build"]["outcome"], "build_failure");
            }
            assert!(!project.join("target/maven-mcp/effective-pom.xml").exists());
            std::fs::remove_file(project.join(".failure-mode"))?;
            let recovered = structured(
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.call_tool(request("RecoveryTest")),
                )
                .await??,
            );
            assert_eq!(recovered[status_field], "available", "{recovered}");
            assert_eq!(recovered["build"]["outcome"], "success");
            if tool == "run_maven_test" {
                assert_eq!(recovered["summary"]["passed"], 1);
            } else {
                assert_eq!(
                    recovered["projects"][0]["coordinate"]["artifact_id"],
                    "recovered"
                );
            }
            assert!(!project.join("target/maven-mcp/effective-pom.xml").exists());
            client.cancel().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn blocked_report_parsing_does_not_stall_other_requests() -> Result<()> {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 2)?;
    let (testing, warm) = (&projects[0], &projects[1]);
    // The run leaves a named pipe as one report: reading it waits for a writer.
    let wrapper = testing.join("mvnw");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
mkdir -p target/surefire-reports
mkfifo target/surefire-reports/TEST-Blocked.xml
printf '%s' '<testsuite tests="1"><testcase classname="FooTest" name="runs"/></testsuite>' > target/surefire-reports/TEST-FooTest.xml
"#,
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    // One runtime worker: a blocking read on the async runtime would stall every request.
    let (client, _) = server
        .connect_with_limits(&[
            ("TOKIO_WORKER_THREADS", "1"),
            ("MAVEN_TIMEOUT_SECONDS", "30"),
        ])
        .await?;
    let warm_arguments = json!({ "project_path": warm.display().to_string() });
    call(&client, "index_stats", warm_arguments.clone()).await?;

    let testing_client = client.peer().clone();
    let request = CallToolRequestParams::new("run_maven_test").with_arguments(arguments(
        json!({ "project_path": testing.display().to_string(), "test_class": "FooTest" }),
    ));
    let running = tokio::spawn(async move { testing_client.call_tool(request).await });
    let pipe = testing.join("target/surefire-reports/TEST-Blocked.xml");
    let mut writer = support::open_read_pipe(&pipe).await?;

    let stats = within_budget(
        "index_stats",
        call(&client, "index_stats", warm_arguments.clone()),
    )
    .await??;
    assert!(stats.is_object());
    assert!(!running.is_finished());

    writer.write_all(b"<broken>")?;
    drop(writer);
    let result = structured(within_budget("run_maven_test", running).await???);
    assert_eq!(result["report_status"], "available");
    assert_eq!(result["tests_executed"], 1);
    assert_eq!(result["report_errors"].as_array().map(Vec::len), Some(1));
    assert!(result.get("incomplete").is_none(), "{result}");

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_report_pipe_without_a_writer_does_not_hold_maven_or_heavy_work_for_good() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 4)?;
    let (testing, other, covered) = (&projects[0], &projects[1], &projects[2]);
    // Keeps the controlled wrapper, so its classpath resolves.
    let searched = &projects[3];
    for (project, script) in [
        (
            testing,
            "mkdir -p target/surefire-reports\nmkfifo target/surefire-reports/TEST-Blocked.xml\n",
        ),
        (other, ""),
    ] {
        let wrapper = project.join("mvnw");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n{script}mkdir -p target/surefire-reports\nprintf '%s' '<testsuite tests=\"1\"><testcase classname=\"FooTest\" name=\"runs\"/></testsuite>' > target/surefire-reports/TEST-FooTest.xml\n"
            ),
        )?;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    }
    let report = covered.join("target/site/jacoco/jacoco.xml");
    std::fs::create_dir_all(covered.join("target/site/jacoco"))?;
    if report.exists() {
        std::fs::remove_file(&report)?;
    }
    let status = std::process::Command::new("mkfifo").arg(&report).status()?;
    anyhow::ensure!(status.success(), "mkfifo failed");
    let (client, _) = server
        .connect_with_limits(&[("MAX_HEAVY_JOBS", "1"), ("MAVEN_TIMEOUT_SECONDS", "30")])
        .await?;
    let test_arguments = |project: &Path| json!({ "project_path": project.display().to_string(), "test_class": "FooTest" });
    let deadline = std::time::Duration::from_secs(20);

    let blocked = tokio::time::timeout(
        deadline,
        call(&client, "run_maven_test", test_arguments(testing)),
    )
    .await??;
    assert_eq!(blocked["tests_executed"], 1, "{blocked:#}");
    assert_eq!(
        blocked["report_errors"].as_array().map(Vec::len),
        Some(1),
        "{blocked:#}"
    );

    let later = within_budget(
        "the later Maven call",
        call(&client, "run_maven_test", test_arguments(other)),
    )
    .await??;
    assert_eq!(later["report_status"], "available", "{later:#}");

    // The only heavy-work slot is free again after the coverage call gave up on the pipe.
    let covered_arguments = json!({ "project_path": covered.display().to_string() });
    let coverage = tokio::time::timeout(
        deadline,
        call(&client, "get_jacoco_coverage", covered_arguments),
    )
    .await??;
    assert_eq!(coverage["status"], "invalid", "{coverage:#}");
    assert_eq!(
        within_budget("search_classes", class_names(&client, searched, "One")).await??,
        names(&["org.t.AlphaOne"])
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_run_with_more_reports_than_the_limit_tells_the_client() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with_project().await?;
    let project = extra_projects(&server, 1)?.remove(0);
    let count = maven_mcp::config::MAX_XML_FILES + 2;
    let wrapper = project.join("mvnw");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nmkdir -p target/surefire-reports\nnumber=0\nwhile [ $number -lt {count} ]; do\n  printf '%s' '<testsuite tests=\"1\"><testcase classname=\"FooTest\" name=\"runs\"/></testsuite>' > target/surefire-reports/TEST-$number.xml\n  number=$((number+1))\ndone\n"
        ),
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let (client, _) = server
        .connect_with_limits(&[("MAVEN_TIMEOUT_SECONDS", "60")])
        .await?;

    let result = call(
        &client,
        "run_maven_test",
        json!({ "project_path": project.display().to_string(), "test_class": "FooTest" }),
    )
    .await?;

    assert_eq!(result["report_status"], "available", "{result:#}");
    assert_eq!(result["incomplete"], true, "{result:#}");
    assert_eq!(result["skipped_reports"], 2, "{result:#}");

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn credentials_are_redacted_from_maven_output_and_structured_diagnostics() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap();
    let project_path = project.display().to_string();
    let source = format!(
        "package org.example; public class Foo {{ String password = \"{SECRET_MARKER}\"; }}"
    );
    server.replace_helper_sources(&[("org/example/Foo.java", source.as_bytes())])?;
    std::fs::write(
        project.join("execution-repository/org/libs/helper/2.0/helper-2.0.pom"),
        format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>org.libs</groupId><artifactId>helper</artifactId><version>2.0</version><properties><gpg.passphrase>{SECRET_MARKER}</gpg.passphrase><deploy.url>https://deploy:{SECRET_MARKER}@repo.example/releases</deploy.url><java.version>21</java.version></properties></project>"
        ),
    )?;
    std::fs::write(
        project.join(".effective-pom-fixture.xml"),
        format!(
            "<project><artifactId>a</artifactId><properties><db.password>{SECRET_MARKER}</db.password><sonar.token>{SECRET_MARKER}</sonar.token><java.version>21</java.version><greeting>İ ő</greeting></properties></project>"
        ),
    )?;
    let client = server.connect().await?;
    let call = |name: &'static str, extra: Value| {
        let mut request = json!({ "project_path": project_path });
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let client = &client;
        async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                client
                    .call_tool(CallToolRequestParams::new(name).with_arguments(arguments(request))),
            )
            .await
            .map(|result| structured(result.expect("tool call must succeed")))
            .expect("tool must respond in time")
        }
    };

    let effective = call("get_effective_pom", json!({})).await;
    assert_eq!(effective["status"], "available", "{effective:#}");
    let properties = &effective["projects"][0]["properties"];
    assert_eq!(properties["db.password"], "<redacted>");
    assert_eq!(properties["sonar.token"], "<redacted>");
    assert_eq!(properties["java.version"], "21");
    assert_eq!(properties["greeting"], "İ ő");
    assert_no_secret_or_host_path(&effective, project);

    let pom = call(
        "get_artifact_pom",
        json!({"coordinate": "org.libs:helper:2.0"}),
    )
    .await;
    let properties = &pom["descriptor"]["properties"];
    assert_eq!(properties["gpg.passphrase"], "<redacted>");
    assert_eq!(
        properties["deploy.url"],
        "https://<credentials>@repo.example/releases"
    );
    assert_eq!(properties["java.version"], "21");
    assert_no_secret_or_host_path(&pom, project);

    // Requested source code is returned verbatim, even when it looks like a credential.
    let class_source = call("get_class_source", json!({"class_name": "org.example.Foo"})).await;
    assert_eq!(class_source["results"][0]["source"], source);

    std::fs::write(
        project.join("mvnw"),
        format!(
            r#"#!/bin/sh
case " $* " in
  *" test "*)
    mkdir -p target/surefire-reports
    cat > target/surefire-reports/TEST-org.example.LoginTest.xml <<XML
<testsuite tests="2" failures="1" errors="1" skipped="0"><testcase classname="org.example.LoginTest" name="rejects"><failure message="expected token={SECRET_MARKER} to be rejected in $PWD/src/test"/></testcase><testcase classname="org.example.LoginTest" name="errors" time="0.25"><error type="java.lang.IllegalStateException">Authorization: Bearer {SECRET_MARKER}
at org.example.LoginTest.errors(LoginTest.java:7)</error></testcase></testsuite>
XML
    exit 1
    ;;
esac
printf '%s\n' 'İ password=é' 'Authorization: Bearer {SECRET_MARKER}' 'ﬀ token={SECRET_MARKER} ő' 'https://deploy:{SECRET_MARKER}@repo.example/x'
printf 'Proxy-Authorization: Basic {SECRET_MARKER}\n' >&2
"#
        ),
    )?;
    std::fs::create_dir_all(project.join("src/test/java/org/example"))?;
    std::fs::write(
        project.join("src/test/java/org/example/LoginTest.java"),
        "package org.example; class LoginTest {}",
    )?;
    let run = call("run_maven", json!({"arguments": ["custom:goal"]})).await;
    assert_eq!(run["status"], "success", "{run:#}");
    assert_eq!(
        run["stdout"],
        "İ password=<redacted>\nAuthorization: <redacted>\nﬀ token=<redacted> ő\nhttps://<credentials>@repo.example/x\n"
    );
    assert_eq!(run["stderr"], "Proxy-Authorization: <redacted>\n");
    assert_eq!(run["redaction_count"], 5);
    assert_no_secret_or_host_path(&run, project);

    let tested = call(
        "run_maven_test",
        json!({"test_class": "org.example.LoginTest"}),
    )
    .await;
    assert_eq!(tested["report_status"], "available", "{tested:#}");
    let failures = &tested["failures"];
    assert_eq!(failures[0]["class_name"], "org.example.LoginTest");
    assert_eq!(failures[0]["test_name"], "errors");
    assert_eq!(
        failures[0]["message"],
        "Authorization: <redacted>\nat org.example.LoginTest.errors(LoginTest.java:7)"
    );
    assert_eq!(
        failures[0]["exception_type"],
        "java.lang.IllegalStateException"
    );
    assert_eq!(failures[0]["duration_ms"], 250);
    assert_eq!(failures[0]["module"], ".");
    assert_eq!(
        failures[0]["location"],
        json!({"file": "src/test/java/org/example/LoginTest.java", "line": 7})
    );
    assert_eq!(failures[0]["stack_trace"], failures[0]["message"]);
    assert_eq!(failures[1]["test_name"], "rejects");
    assert_eq!(
        failures[1]["message"],
        "expected token=<redacted> to be rejected in <PROJECT_ROOT>/src/test"
    );
    for absent in ["exception_type", "stack_trace", "location", "module"] {
        assert!(failures[1].get(absent).is_none(), "{absent}");
    }
    assert_no_secret_or_host_path(&tested, project);
    let last = call("get_last_maven_test_failures", json!({})).await;
    assert_eq!(last["failures"], tested["failures"]);
    assert_no_secret_or_host_path(&last, project);

    client.cancel().await?;
    Ok(())
}

// Failsafe reports and the test phase.

/// A fake Maven that writes a failing unit test report for `test` and `verify` unless the
/// unit tests are skipped, and a failing integration test report for `verify`.
const FAILSAFE_MAVEN: &str = r#"#!/bin/sh
unit=true
integration=FooIT
for arg in "$@"; do
  case "$arg" in
    -Dtest=FooTest|-Dtest=FooTest#*) ;;
    -Dtest=*) unit=false ;;
    -Dit.test=*) integration=${arg#-Dit.test=} ;;
  esac
done
case " $* " in
  *" test "*|*" verify "*)
    if [ "$unit" = true ]; then
      mkdir -p target/surefire-reports
      printf '%s' '<testsuite tests="1" failures="1" errors="0" skipped="0"><testcase classname="FooTest" name="runs"><failure message="unit failure"/></testcase></testsuite>' > target/surefire-reports/TEST-FooTest.xml
    fi
    ;;
esac
case " $* " in
  *" verify "*)
    mkdir -p target/failsafe-reports
    printf '<testsuite tests="1" failures="1" errors="0" skipped="0"><testcase classname="%s" name="runs"><failure message="integration failure"/></testcase></testsuite>' "$integration" > "target/failsafe-reports/TEST-$integration.xml"
    printf '%s' '<failsafe-summary><completed>1</completed><errors>0</errors><failures>1</failures><skipped>0</skipped></failsafe-summary>' > target/failsafe-reports/failsafe-summary.xml
    exit 1
    ;;
esac
"#;

#[tokio::test]
async fn failsafe_failures_are_structured_for_integration_tests_and_verify() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap().to_owned();
    std::fs::write(project.join("mvnw"), FAILSAFE_MAVEN)?;
    let client = server.connect().await?;
    let project_path = project.display().to_string();

    let focused = call(
        &client,
        "run_maven_test",
        json!({ "project_path": project_path, "test_class": "OrderIT", "kind": "integration" }),
    )
    .await?;
    assert_eq!(focused["report_status"], "available", "{focused:#}");
    assert_eq!(focused["report_sources"], json!(["failsafe"]));
    assert_eq!(focused["build"]["outcome"], "test_failure");
    assert_eq!(
        focused["failures"],
        json!([{
            "class_name": "OrderIT",
            "test_name": "runs",
            "kind": "failure",
            "source": "failsafe",
            "message": "integration failure"
        }])
    );
    let last = call(
        &client,
        "get_last_maven_test_failures",
        json!({ "project_path": project_path }),
    )
    .await?;
    assert_eq!(last["failures"], focused["failures"]);

    let verify = call(
        &client,
        "run_maven_lifecycle",
        json!({ "project_path": project_path, "phase": "verify" }),
    )
    .await?;
    assert_eq!(verify["outcome"], "test_failure", "{verify:#}");
    assert_eq!(verify["report_status"], "available");
    assert_eq!(verify["report_sources"], json!(["surefire", "failsafe"]));
    assert_eq!(
        verify["summary"],
        json!({"passed": 0, "failed": 2, "errors": 0, "skipped": 0})
    );
    assert_eq!(verify["failures"][0]["source"], "failsafe");
    assert_eq!(verify["failures"][1]["source"], "surefire");
    assert_eq!(
        key_order(&verify),
        [
            "outcome",
            "compiler_diagnostics",
            "reactor_summary",
            "report_status",
            "report_sources",
            "summary",
            "failures",
            "run"
        ]
    );

    // A new mtime tells the next run's report from the one the verify run wrote.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let test = call(
        &client,
        "run_maven_lifecycle",
        json!({ "project_path": project_path, "phase": "test" }),
    )
    .await?;
    assert_eq!(test["run"]["status"], "success", "{test:#}");
    assert_eq!(test["report_sources"], json!(["surefire"]));
    assert_eq!(test["failures"].as_array().unwrap().len(), 1);

    let compile = call(
        &client,
        "run_maven_lifecycle",
        json!({ "project_path": project_path, "phase": "compile" }),
    )
    .await?;
    assert!(compile.get("report_status").is_none(), "{compile:#}");
    assert_eq!(compile["failures"], json!([]));

    client.cancel().await?;
    Ok(())
}

/// Logs what Surefire 3.2.5 logs for the selected case; the selector picks the case.
const SELECTOR_MAVEN: &str = r#"#!/bin/sh
selector=''
for arg in "$@"; do case "$arg" in -Dtest=*) selector=${arg#-Dtest=} ;; esac; done
echo '[INFO] --- surefire:3.2.5:test (default-test) @ demo ---'
case "$selector" in
  Skipped*) echo '[INFO] Tests are skipped.' ;;
  Nope*) ;;
  *)
    mkdir -p target/surefire-reports
    printf '%s' '<testsuite tests="1"><testcase classname="FooTest" name="runs"/></testsuite>' > target/surefire-reports/TEST-FooTest.xml
    printf '%s' '<broken>' > target/surefire-reports/TEST-BrokenTest.xml
    ;;
esac
"#;

#[tokio::test]
async fn focused_runs_tell_unmatched_and_skipped_selectors_from_passed_tests() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let project = server.project_path().unwrap().to_owned();
    std::fs::write(project.join("mvnw"), SELECTOR_MAVEN)?;
    let client = server.connect().await?;
    let project_path = project.display().to_string();
    let run = |test_class: &'static str| {
        call(
            &client,
            "run_maven_test",
            json!({ "project_path": project_path, "test_class": test_class }),
        )
    };

    let unmatched = run("Nope*IT").await?;
    assert_eq!(
        unmatched["report_status"], "no_tests_matched",
        "{unmatched:#}"
    );
    assert_eq!(unmatched["tests_executed"], 0);
    assert!(
        unmatched["report_error"]
            .as_str()
            .unwrap()
            .contains("`Nope*IT`"),
        "{unmatched:#}"
    );
    assert_eq!(unmatched["build"]["outcome"], "success");

    let skipped = run("SkippedTest").await?;
    assert_eq!(skipped["report_status"], "missing", "{skipped:#}");
    assert_eq!(skipped["tests_executed"], 0);
    let reason = skipped["report_error"].as_str().unwrap();
    assert!(reason.contains("maven.test.skip"), "{reason}");

    for selector in ["*IT", "com.acme.*Test", "A,B", "Class#method"] {
        let result = run(selector).await?;
        assert_eq!(result["report_status"], "available", "{result:#}");
        assert_eq!(result["tests_executed"], 1);
        assert_eq!(result["summary"]["passed"], 1);
        let errors = result["report_errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{result:#}");
        assert!(
            errors[0].as_str().unwrap().contains("TEST-BrokenTest.xml"),
            "{result:#}"
        );
    }

    let rejected = run("com/acme/FooTest").await?;
    assert_eq!(rejected["build"]["outcome"], "runner_error", "{rejected:#}");

    client.cancel().await?;
    Ok(())
}
