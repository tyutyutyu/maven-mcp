//! Dependency tree, classpath coordinates and dependency explanation.

use super::*;

#[tokio::test]
async fn parses_dependency_tree_and_normalizes_classpath_coordinates() {
    // Captured with Apache Maven 3.9.9 and maven-dependency-plugin 3.8.1:
    // mvn -s settings.xml -B -ntp -Dmaven.repo.local=<fixture-repository>
    //   org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree -DoutputType=text
    // settings.xml is <settings/>; the fixture repository contains synthetic JARs/POMs.
    // Expected nodes below are handwritten from the captured output. The ignored
    // tests/real_maven_smoke.rs regenerates the capture with the pinned Maven.
    let tree_script = format!(
        "#!/bin/sh\ncat <<'TREE'\n{}TREE\n",
        include_str!("../../fixtures/dependency_tree.txt")
    );
    let (_root, config) = wrapper_project(&tree_script);
    let runner = MavenRunner::discover(&config).unwrap();
    let tree = runner
        .dependency_tree(None, Some(DependencyScope::Runtime), Some("org.libs:*"))
        .await;
    assert_eq!(tree.dependencies.len(), 4);
    assert_eq!(
        tree.dependencies
            .iter()
            .map(|node| (node.coordinate.as_str(), node.scope.as_deref(), node.depth))
            .collect::<Vec<_>>(),
        vec![
            ("org.libs:helper:2.0", Some("compile"), 1),
            ("org.example:lib:1.2.3", Some("compile"), 1),
            ("org.libs:transitive:2.0", Some("runtime"), 2),
            ("org.libs:native:3.0:linux", Some("runtime"), 1),
        ]
    );
    assert!(!tree.incomplete);

    let repository = config.execution_repository.as_ref().unwrap();
    let classpath_script = format!(
        "#!/bin/sh\nprintf 'Dependencies classpath:\\n\\nDependencies classpath:\\n{}/org/libs/first/2.0/first-2.0.jar:{}/org/libs/native/3.0/native-3.0-linux.jar\\nDependencies classpath:\\n\\n'\n",
        repository.display(),
        repository.display()
    );
    write_executable(&config.project_root.join("mvnw"), &classpath_script);
    let classpath_runner = MavenRunner::discover(&config).unwrap();
    let classpath = classpath_runner
        .build_classpath(None, ClasspathKind::Test)
        .await;
    assert_eq!(
        classpath.artifacts,
        vec!["org.libs:first:2.0", "org.libs:native:3.0:linux"],
        "unexpected Maven result: {:#?}",
        classpath.build.run
    );
    assert!(!classpath.incomplete);
    assert!(
        !classpath
            .build
            .run
            .stdout
            .contains(repository.to_string_lossy().as_ref())
    );
}

#[test]
fn dependency_tree_rejects_roots_missing_scopes_and_coordinate_shaped_noise() {
    // Adversarial additions to the Maven 3.9.9 / dependency-plugin 3.8.1 capture.
    let output = format!(
        "{}{}",
        include_str!("../../fixtures/dependency_tree.txt"),
        r"[INFO] cache:entry:state:ready:retry
[INFO] cache:entry:state:classifier:ready:retry
[INFO] root:project:jar:1.0:compile
[INFO] +- cache:entry:state:ready:retry
[INFO] +- cache:entry:state:classifier:ready:retry
[INFO] +- org.example:missing:jar:1.0
[INFO] +- org.example:missing:jar:linux:1.0
[INFO] +- org.example:missing:jar:linux:extra:1.0
[INFO] diagnostic +- org.example:noise:jar:1.0:compile
[ERROR] +- org.example:noise:jar:1.0:compile
[INFO] +- :empty:jar:1.0:compile
[INFO] +- org.example::jar:1.0:compile
[INFO] +- org.example:empty::1.0:compile
[INFO] +- org.example:empty:jar::compile
[INFO] +- org.example:empty:jar::1.0:compile
[INFO] +- org.example:empty:jar:1.0:
"
    );
    let nodes = parse_dependency_tree(&output);
    assert_eq!(nodes.len(), 4);
    assert_eq!(
        nodes
            .iter()
            .map(|node| (node.coordinate.as_str(), node.scope.as_deref(), node.depth))
            .collect::<Vec<_>>(),
        vec![
            ("org.libs:helper:2.0", Some("compile"), 1),
            ("org.example:lib:1.2.3", Some("compile"), 1),
            ("org.libs:transitive:2.0", Some("runtime"), 2),
            ("org.libs:native:3.0:linux", Some("runtime"), 1),
        ]
    );
    assert_eq!(parse_dependency_tree(&output), nodes);
    for scope in ["compile", "provided", "runtime", "test", "system", "import"] {
        let nodes = parse_dependency_tree(&format!("[INFO] \\- org.example:lib:jar:1.2.3:{scope}"));
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].coordinate, "org.example:lib:1.2.3");
        assert_eq!(nodes[0].scope.as_deref(), Some(scope));
        assert_eq!(nodes[0].depth, 1);
    }
}

#[tokio::test]
async fn dependency_diagnostics_preserve_transitive_depth_and_report_failures_and_truncation() {
    // Synthetic failure/truncation variant of the captured Maven 3.9.9 / plugin 3.8.1 format.
    let script = "#!/bin/sh\nprintf '[INFO] +- org.libs:first:jar:1:compile\\n[INFO] |  \\- org.libs:transitive:jar:2:runtime\\n[ERROR] dependency resolution failed with a deliberately long diagnostic line\\n'\nexit 1\n";
    let (_root, mut config) = wrapper_project(script);
    config.max_output_bytes = 110;
    let runner = MavenRunner::discover(&config).unwrap();
    let tree = runner
        .dependency_tree(Some("core"), Some(DependencyScope::Runtime), None)
        .await;
    assert!(
        tree.incomplete,
        "unexpected Maven result: {:#?}",
        tree.build.run
    );
    assert_eq!(tree.build.outcome, MavenBuildOutcome::BuildFailure);
    assert_eq!(tree.dependencies[0].depth, 1);
    assert!(tree.dependencies.iter().any(|node| node.depth >= 2));

    let missing = runner.effective_pom(Some("core")).await;
    assert_eq!(missing.status, DiagnosticStatus::Missing);
    assert_eq!(missing.build.outcome, MavenBuildOutcome::BuildFailure);
}

#[test]
fn explains_conflicts_management_duplicates_exclusions_and_multiple_module_paths() {
    // Synthetic, not a Maven capture: hand-written `-Dverbose` annotations; the header uses
    // the older `maven-dependency-plugin:3.8.1:tree` form instead of Maven 3.9's
    // `dependency:3.8.1:tree`. The expectations below are written by hand.
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let project = MavenRunner::discover(&config).unwrap().project().clone();
    let output = r#"
[INFO] --- maven-dependency-plugin:3.8.1:tree (default-cli) @ core ---
[INFO] org.example:core:jar:1.0
[INFO] +- org.direct:lib:jar:3.0:compile
[INFO] |  +- org.shared:thing:jar:2.0:compile
[INFO] |  \- (org.shared:thing:jar:1.0:compile - omitted for conflict with 2.0)
[INFO] +- org.managed:item:jar:5.0:compile (version managed from 4.0)
[INFO] +- org.dupe:item:jar:1.0:compile
[INFO] |  \- (org.dupe:item:jar:1.0:compile - omitted for duplicate)
[INFO] \- org.legacy:old:jar:1.0:compile (excluded by declared exclusion)
[INFO] --- maven-dependency-plugin:3.8.1:tree (default-cli) @ web ---
[INFO] org.example:web:war:1.0
[INFO] \- org.web:bridge:jar:1.0:runtime
[INFO]    \- org.shared:thing:jar:2.0:runtime
"#;

    let parsed = parse_dependency_resolution(output, &project);
    assert!(!parsed.malformed);
    let shared = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.shared:thing:jar")
        .unwrap();
    assert_eq!(shared.selected_version.as_deref(), Some("2.0"));
    assert_eq!(shared.requested_versions, vec!["1.0", "2.0"]);
    assert_eq!(shared.paths.len(), 3);
    assert_eq!(shared.paths[0].module, "core");
    assert_eq!(shared.paths[0].nodes.len(), 3);
    assert_eq!(shared.paths[2].module, "apps/web");
    assert!(
        shared
            .selection_reasons
            .contains(&DependencySelectionReason::NearestDefinition)
    );
    assert_eq!(
        shared.paths[1].status,
        DependencyPathStatus::ConflictOmitted
    );

    let managed = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.managed:item:jar")
        .unwrap();
    assert_eq!(managed.selected_version.as_deref(), Some("5.0"));
    assert_eq!(managed.requested_versions, vec!["4.0"]);
    assert!(
        managed
            .selection_reasons
            .contains(&DependencySelectionReason::DependencyManagement)
    );
    let duplicate = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.dupe:item:jar")
        .unwrap();
    assert!(
        duplicate
            .paths
            .iter()
            .any(|path| path.status == DependencyPathStatus::DuplicateOmitted)
    );
    let excluded = parsed
        .explanations
        .iter()
        .find(|explanation| explanation.artifact == "org.legacy:old:jar")
        .unwrap();
    assert_eq!(excluded.paths[0].status, DependencyPathStatus::Excluded);
    assert!(excluded.paths[0].annotations[0].contains("declared exclusion"));
}

#[tokio::test]
async fn dependency_explanation_uses_owned_verbose_arguments_and_rust_filtering() {
    let script = r#"#!/bin/sh
printf '%s\n' "$@"
printf '%s\n' '[INFO] org.example:core:jar:1.0' '[INFO] +- org.keep:first:jar:2.0:compile' '[INFO] \- org.skip:second:jar:3.0:runtime'
"#;
    let (_root, config) = wrapper_project(script);
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .explain_dependency_resolution(
            Some("core"),
            Some(DependencyScope::Runtime),
            Some("org.keep:*"),
        )
        .await;

    assert_eq!(
        result.status,
        DependencyResolutionStatus::Available,
        "unexpected Maven result: {:#?}",
        result.build.run
    );
    assert_eq!(result.explanations.len(), 1);
    assert_eq!(result.explanations[0].artifact, "org.keep:first:jar");
    assert!(result.build.run.stdout.contains("-Dverbose"));
    assert!(result.build.run.stdout.contains("-Dscope=runtime"));
    assert!(!result.build.run.stdout.contains("-Dincludes="));
}

#[tokio::test]
async fn classpath_kinds_pass_the_dependency_plugin_include_scope_user_property() {
    let (_root, config) = wrapper_project("#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
    let runner = MavenRunner::discover(&config).unwrap();
    for (kind, expected) in [
        (ClasspathKind::Build, "-DincludeScope=compile"),
        (ClasspathKind::Test, "-DincludeScope=test"),
    ] {
        let classpath = runner.build_classpath(None, kind).await;
        let arguments = classpath.build.run.stdout.lines().collect::<Vec<_>>();
        let goal = arguments
            .iter()
            .position(|argument| *argument == "dependency:build-classpath")
            .unwrap_or_else(|| panic!("missing goal in {arguments:?}"));
        assert_eq!(arguments.get(goal + 1), Some(&expected), "{arguments:?}");
        assert!(
            !arguments
                .iter()
                .any(|argument| argument.contains("includeScope") && *argument != expected),
            "{arguments:?}"
        );
    }
}

#[tokio::test]
async fn dependency_explanation_reports_empty_failure_truncation_and_invalid_output() {
    let (_root, empty_config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let empty = MavenRunner::discover(&empty_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(empty.status, DependencyResolutionStatus::Empty);

    let (_root, failure_config) = wrapper_project(
        "#!/bin/sh\nprintf '[ERROR] Could not resolve dependencies\\n' >&2\nexit 1\n",
    );
    let failure = MavenRunner::discover(&failure_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(failure.status, DependencyResolutionStatus::ResolutionFailed);
    assert_eq!(failure.build.outcome, MavenBuildOutcome::BuildFailure);

    let (_root, mut truncated_config) = wrapper_project(
        "#!/bin/sh\nprintf '[INFO] org.example:core:jar:1.0\\n[INFO] +- org.libs:first:jar:2.0:compile\\n[INFO] deliberately long trailing output\\n'\n",
    );
    truncated_config.max_output_bytes = 85;
    let truncated = MavenRunner::discover(&truncated_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(truncated.status, DependencyResolutionStatus::Incomplete);
    assert!(truncated.incomplete);
    assert!(!truncated.explanations.is_empty());

    let (_root, invalid_config) = wrapper_project(
        "#!/bin/sh\nprintf '[INFO] org.example:core:jar:1.0\\n[INFO] +- definitely-not-a-coordinate\\n'\n",
    );
    let invalid = MavenRunner::discover(&invalid_config)
        .unwrap()
        .explain_dependency_resolution(None, None, None)
        .await;
    assert_eq!(invalid.status, DependencyResolutionStatus::Invalid);
    assert!(invalid.incomplete);
    assert!(invalid.error.is_some());

    let unsafe_filter = MavenRunner::discover(&empty_config)
        .unwrap()
        .explain_dependency_resolution(None, None, Some("g:a;touch"))
        .await;
    assert_eq!(
        unsafe_filter.status,
        DependencyResolutionStatus::ResolutionFailed
    );
    assert_eq!(unsafe_filter.build.outcome, MavenBuildOutcome::RunnerError);
}

#[test]
fn invalid_effective_pom_and_coordinate_filters_are_rejected() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("effective.xml");
    fs::write(&path, "<project><broken></project>").unwrap();
    assert!(parse_effective_pom(&path).is_err());
    assert!(validate_coordinate_filter("g:a:*").is_ok());
    assert!(validate_coordinate_filter("g:a;touch /tmp/x").is_err());
}
