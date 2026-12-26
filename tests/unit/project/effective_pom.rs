//! The effective POM.

use super::*;

#[tokio::test]
async fn resolves_effective_pom_into_structured_metadata() {
    let effective = r#"<project>
            <groupId>org.example</groupId><artifactId>demo</artifactId><version>1.0</version>
            <packaging>jar</packaging>
            <parent><groupId>org.parent</groupId><artifactId>parent</artifactId><version>2</version></parent>
            <properties><java.version>21</java.version></properties>
            <dependencyManagement><dependencies><dependency><groupId>org.libs</groupId><artifactId>managed</artifactId><version>9</version></dependency></dependencies></dependencyManagement>
            <dependencies><dependency><groupId>org.libs</groupId><artifactId>lib</artifactId><version>3</version><scope>runtime</scope><exclusions><exclusion><groupId>org.bad</groupId><artifactId>legacy</artifactId></exclusion></exclusions></dependency></dependencies>
            <build><plugins><plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-compiler-plugin</artifactId><version>4</version></plugin></plugins></build>
        </project>"#;
    let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in -Doutput=*) output=${{arg#-Doutput=}} ;; esac; done\nprintf '%s' '{}' > \"$output\"\n",
        effective.replace('\'', "'\\''")
    );
    let (_root, config) = wrapper_project(&script);
    let runner = MavenRunner::discover(&config).unwrap();

    let result = runner.effective_pom(None).await;
    assert_eq!(result.status, DiagnosticStatus::Available);
    assert_eq!(result.projects.len(), 1);
    assert_eq!(result.projects[0].coordinate.artifact_id, "demo");
    assert_eq!(result.projects[0].properties["java.version"], "21");
    assert_eq!(
        result.projects[0].dependencies[0].scope.as_deref(),
        Some("runtime")
    );
    assert_eq!(
        result.projects[0].dependencies[0].exclusions[0].artifact_id,
        "legacy"
    );
    assert_eq!(
        result.projects[0].dependency_management[0].artifact_id,
        "managed"
    );
    assert_eq!(
        result.projects[0].plugins[0].artifact_id,
        "maven-compiler-plugin"
    );
    assert!(
        !config
            .project_root
            .join("target/maven-mcp/effective-pom.xml")
            .exists()
    );
}

#[tokio::test]
async fn effective_pom_clears_stale_outputs_and_cleans_every_result() {
    for (body, expected) in [
        ("exit 1", DiagnosticStatus::Missing),
        (
            "printf '%s' '<project>' > \"$output\"; exit 1",
            DiagnosticStatus::Invalid,
        ),
        (
            "printf '%s' '<project><artifactId>fresh</artifactId></project>' > \"$output\"",
            DiagnosticStatus::Available,
        ),
    ] {
        let script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in -Doutput=*) output=${{arg#-Doutput=}} ;; esac; done\n{body}\n"
        );
        let (_root, config) = wrapper_project(&script);
        let output = config
            .project_root
            .join("target/maven-mcp/effective-pom.xml");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::write(&output, "<project><artifactId>stale</artifactId></project>").unwrap();
        let runner = MavenRunner::discover(&config).unwrap();
        let result = runner.effective_pom(None).await;
        assert_eq!(result.status, expected);
        if result.status == DiagnosticStatus::Available {
            assert_eq!(result.projects[0].coordinate.artifact_id, "fresh");
        }
        assert!(!output.exists(), "output survived {expected:?}");
        assert_eq!(runner.permit.available_permits(), 1);
    }
}

#[tokio::test]
async fn cancelling_effective_pom_removes_partial_output_and_releases_the_permit() {
    let (root, config) = wrapper_project(
        r#"#!/bin/sh
for arg in "$@"; do case "$arg" in -Doutput=*) output=${arg#-Doutput=} ;; esac; done
printf '%s' '<project>' > "$output"
touch started
while [ ! -e release ]; do sleep 0.01; done
"#,
    );
    let runner = MavenRunner::discover(&config).unwrap();
    let worker = runner.clone();
    let task = tokio::spawn(async move { worker.effective_pom(None).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(
        !root
            .path()
            .join("target/maven-mcp/effective-pom.xml")
            .exists()
    );
    assert_eq!(runner.permit.available_permits(), 1);
    write_executable(&root.path().join("mvnw"), "#!/bin/sh\necho recovered\n");
    let result = runner.run_arguments(&[]).await.unwrap();
    assert_eq!(result.status, MavenRunStatus::Success);
}

#[test]
fn effective_pom_root_is_detected_from_xml_events() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("effective.xml");
    let module = |artifact: &str| {
        format!(
            "<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version></project>"
        )
    };
    let multi = format!(
        "<?xml version=\"1.0\"?>\n<!-- generated -->\n  <projects xmlns=\"http://maven.apache.org/POM/4.0.0\">{}{}</projects>",
        module("a"),
        module("b")
    );
    fs::write(&path, multi).unwrap();
    let ids: Vec<_> = parse_effective_pom(&path)
        .unwrap()
        .into_iter()
        .map(|project| project.coordinate.artifact_id)
        .collect();
    assert_eq!(ids, ["a", "b"]);

    let single = format!(
        "<?xml version=\"1.0\"?><!-- c -->{}",
        module("solo").replace(
            "<project>",
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">"
        )
    );
    fs::write(&path, single).unwrap();
    assert_eq!(parse_effective_pom(&path).unwrap().len(), 1);

    for bad in [
        "<?xml version=\"1.0\"?><other/>",
        "<!-- only comment -->",
        "<projects><project><artifactId>a</artifactId>",
        "<project/><other>",
        "<project><artifactId>a</artifactId></project><other>",
        "<projects><project><artifactId>a</artifactId></project></projects><project/>",
        "<project/>",
        "<project><artifactId> </artifactId></project>",
        "text<project><artifactId>a</artifactId></project>",
        "<project><artifactId>a</artifactId></project>text",
        "<project><artifactId>a</artifactId></project><![CDATA[text]]>",
        "<project><artifactId>a</artifactId></project>&amp;",
    ] {
        fs::write(&path, bad).unwrap();
        assert!(parse_effective_pom(&path).is_err(), "{bad}");
    }
}
