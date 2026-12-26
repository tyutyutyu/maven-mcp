//! Runner discovery and Maven child processes.

use super::*;

#[test]
fn discovers_wrapper_and_nested_reactor_modules() {
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();

    assert!(runner.project().wrapper);
    assert_eq!(runner.project().artifact_id, "root");
    assert_eq!(runner.project().packaging, "pom");
    assert_eq!(
        runner
            .project()
            .modules
            .iter()
            .map(|module| (module.selector.clone(), module.packaging.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("apps".to_owned(), "pom".to_owned()),
            ("apps/web".to_owned(), "war".to_owned()),
            ("core".to_owned(), "jar".to_owned()),
        ]
    );
}

#[test]
fn selects_an_absolute_system_maven_without_a_wrapper() {
    let root = TempDir::new().unwrap();
    write_pom(&root.path().join("pom.xml"), "single", "jar", &[]);
    let executable_dir = TempDir::new().unwrap();
    let executable = executable_dir.path().join("mvn");
    write_executable(&executable, "#!/bin/sh\nexit 0\n");
    let config = ProjectExecutionConfig {
        project_root: root.path().to_owned(),
        maven_executable: Some(executable),
        execution_repository: None,
        timeout: Duration::from_secs(1),
        max_output_bytes: 1024,
        max_results: 100,
        network_enabled: false,
        allow_arbitrary_execution: false,
        java_environment: JavaEnvironment::Inherit,
        child_environment: ChildEnvironment::default(),
    };

    let runner = MavenRunner::discover(&config).unwrap();
    assert!(!runner.project().wrapper);
    assert_eq!(runner.project().artifact_id, "single");
}

#[tokio::test]
async fn arbitrary_arguments_reject_nul_before_starting_maven() {
    let (root, config) = wrapper_project("#!/bin/sh\ntouch child-started\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let error = runner
        .run_arguments(&["bad\0argument".to_owned()])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("NUL"));
    assert!(!root.path().join("child-started").exists());
}

#[tokio::test]
async fn runs_validated_module_arguments_and_redacts_sensitive_output() {
    let (root, config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\\n' \"$@\"\nprintf 'password=hunter2 root=%s url=https://user:pass@example.invalid/repo\\n' \"$PWD\" >&2\n",
    );
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: Some("apps/web".to_owned()),
            also_make: true,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::Success);
    assert!(result.stdout.contains("--offline"));
    assert!(
        result
            .stdout
            .contains("--projects\napps/web\n--also-make\ncompile")
    );
    assert!(
        !result.stdout.contains(
            config
                .execution_repository
                .as_ref()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
    assert!(!result.stderr.contains("hunter2"));
    assert!(!result.stderr.contains("user:pass"));
    assert!(
        !result
            .stderr
            .contains(root.path().to_string_lossy().as_ref())
    );
    assert!(result.redaction_count >= 3);
}

#[tokio::test]
async fn applies_jenv_selected_java_only_to_the_maven_child() {
    let jenv_root = TempDir::new().unwrap();
    let java_home = jenv_root.path().join("jdks/selected");
    write_executable(&java_home.join("bin/java"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &jenv_root.path().join("bin/jenv"),
        "#!/bin/sh\nversion=$(sed -n '1p' .java-version)\nprintf '%s\\n' \"$JENV_ROOT/jdks/$version\"\n",
    );
    let wrapper = format!(
        "#!/bin/sh\n[ \"$JAVA_HOME\" = '{}' ] || exit 8\ncase \"$PATH\" in \"$JAVA_HOME/bin:\"*) exit 0 ;; *) exit 9 ;; esac\n",
        java_home.display()
    );
    let (project, mut config) = wrapper_project(&wrapper);
    fs::write(project.path().join(".java-version"), "selected\n").unwrap();
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::Success, "{result:#?}");
}

/// Cargo sets `CARGO_MANIFEST_DIR` for the test process: a variable no child needs.
/// The fake jenv and wrapper record variable names only, never the host's values.
#[tokio::test]
async fn jenv_and_maven_children_receive_the_reduced_environment() {
    let jenv_root = TempDir::new().unwrap();
    let java_home = jenv_root.path().join("jdks/selected");
    write_executable(&java_home.join("bin/java"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &jenv_root.path().join("bin/jenv"),
        &format!(
            "#!/bin/sh\nawk 'BEGIN {{ for (name in ENVIRON) print name }}' > \"$JENV_ROOT/child-environment\"\nprintf '%s\\n' '{}'\n",
            java_home.display()
        ),
    );
    let (project, mut config) = wrapper_project(
        "#!/bin/sh\nawk 'BEGIN { for (name in ENVIRON) print name }' > child-environment\n",
    );
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    for (child_environment, inherited) in [
        (ChildEnvironment::default(), false),
        (ChildEnvironment::Inherit, true),
    ] {
        config.child_environment = child_environment;
        let result = MavenRunner::discover(&config)
            .unwrap()
            .run(&MavenInvocation {
                phase: LifecyclePhase::Compile,
                module: None,
                also_make: false,
            })
            .await;
        assert_eq!(result.status, MavenRunStatus::Success, "{result:#?}");

        for dump in [
            jenv_root.path().join("child-environment"),
            project.path().join("child-environment"),
        ] {
            let dump = fs::read_to_string(dump).unwrap();
            let has = |name: &str| dump.lines().any(|line| line == name);
            assert!(has("PATH"), "PATH is missing");
            assert_eq!(has("CARGO_MANIFEST_DIR"), inherited);
        }
    }
}

#[tokio::test]
async fn reports_jenv_resolution_failure_without_starting_maven() {
    let jenv_root = TempDir::new().unwrap();
    write_executable(&jenv_root.path().join("bin/jenv"), "#!/bin/sh\nexit 1\n");
    let marker = jenv_root.path().join("maven-started");
    let wrapper = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    let (project, mut config) = wrapper_project(&wrapper);
    fs::write(project.path().join(".java-version"), "missing\n").unwrap();
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("verify .java-version"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn reports_missing_jenv_without_starting_maven() {
    let jenv_root = TempDir::new().unwrap();
    let marker = jenv_root.path().join("maven-started");
    let wrapper = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    let (_project, mut config) = wrapper_project(&wrapper);
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("jenv executable is missing"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn rejects_a_jenv_home_without_executable_java() {
    let jenv_root = TempDir::new().unwrap();
    let invalid_java_home = jenv_root.path().join("invalid-java");
    fs::create_dir(&invalid_java_home).unwrap();
    write_executable(
        &jenv_root.path().join("bin/jenv"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' '{}'\n",
            invalid_java_home.display()
        ),
    );
    let marker = jenv_root.path().join("maven-started");
    let wrapper = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    let (_project, mut config) = wrapper_project(&wrapper);
    config.java_environment = JavaEnvironment::Jenv {
        root: jenv_root.path().to_owned(),
    };

    let result = MavenRunner::discover(&config)
        .unwrap()
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("executable bin/java"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn returns_structured_errors_for_unknown_modules() {
    let (_root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let result = runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: Some("../outside".to_owned()),
            also_make: false,
        })
        .await;

    assert_eq!(result.status, MavenRunStatus::RunnerError);
    assert!(result.stderr.contains("unknown reactor module"));
}

#[tokio::test]
async fn enforces_timeout_and_output_limits() {
    let (_root, mut timeout_config) = wrapper_project("#!/bin/sh\nsleep 5\n");
    timeout_config.timeout = Duration::from_millis(50);
    let timeout_runner = MavenRunner::discover(&timeout_config).unwrap();
    let timed_out = timeout_runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Verify,
            module: None,
            also_make: false,
        })
        .await;
    assert_eq!(
        timed_out.status,
        MavenRunStatus::Timeout,
        "unexpected Maven result: {timed_out:#?}"
    );
    assert!(timed_out.timed_out);

    let (_root, mut output_config) = wrapper_project(
        "#!/bin/sh\nprintf 'abcdefghijklmnopqr\\nstuvwxyz'\nprintf 'ABCDEFGHIJKLMNOPQR\\nSTUVWXYZ' >&2\nexit 1\n",
    );
    output_config.max_output_bytes = 8;
    let output_runner = MavenRunner::discover(&output_config).unwrap();
    let limited = output_runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;
    assert_eq!(limited.status, MavenRunStatus::BuildFailure);
    assert_eq!(limited.exit_code, Some(1));
    assert_eq!(limited.stdout.len(), 8);
    assert_eq!(limited.stderr.len(), 8);
    assert_eq!(limited.stdout, "stuvwxyz");
    assert_eq!(limited.stderr, "STUVWXYZ");
    assert!(limited.stdout_truncated);
    assert!(limited.stderr_truncated);
}

#[tokio::test]
async fn a_pipe_holder_outside_the_process_group_does_not_discard_the_captured_output() {
    let (root, config) = wrapper_project(
        "#!/bin/sh\necho to-stdout\necho to-stderr >&2\nsetsid sleep 30 &\nprintf '%s' \"$!\" > escaped.pid\nexit 3\n",
    );
    let runner = MavenRunner::discover(&config).unwrap();

    let result = runner
        .run(&MavenInvocation {
            phase: LifecyclePhase::Compile,
            module: None,
            also_make: false,
        })
        .await;

    let escaped = std::fs::read_to_string(root.path().join("escaped.pid")).unwrap();
    let _ = nix::sys::signal::kill(Pid::from_raw(escaped.parse().unwrap()), Signal::SIGKILL);
    assert_eq!(result.status, MavenRunStatus::BuildFailure, "{result:#?}");
    assert_eq!(result.exit_code, Some(3));
    assert!(!result.timed_out);
    assert!(result.output_cut_short);
    assert_eq!(result.stdout, "to-stdout\n");
    assert_eq!(result.stderr, "to-stderr\n");
}

#[tokio::test]
async fn the_default_tail_of_a_successful_run_beyond_the_capture_limit_is_the_end_of_the_stream() {
    let (_root, mut config) = wrapper_project(
        "#!/bin/sh\nprintf 'abcdefghijklmnopqr\\nstuvwxyz'\nprintf 'ABCDEFGHIJKLMNOPQRSTUVWXYZ-fi\\nnal-line' >&2\nexit 0\n",
    );
    config.max_output_bytes = 8;
    let runner = MavenRunner::discover(&config).unwrap();
    let invocation = MavenInvocation {
        phase: LifecyclePhase::Compile,
        module: None,
        also_make: false,
    };

    let mut full = runner.run(&invocation).await;
    assert_eq!(full.status, MavenRunStatus::Success);
    assert_eq!(full.stdout, "abcdefgh", "the captured prefix");
    assert!(full.stdout_truncated && full.stderr_truncated);
    let mut tail = full.clone();
    full.apply_output(MavenOutputMode::Full);
    assert_eq!(full.stdout, "abcdefgh");

    tail.apply_output(MavenOutputMode::default());
    assert_eq!(tail.stdout, "stuvwxyz", "the end of the captured stream");
    assert_eq!(tail.stderr, "nal-line", "the end of the captured stream");
    assert!(tail.stdout_truncated && tail.stderr_truncated);
}

#[tokio::test]
async fn classifies_compile_and_verify_test_failures_from_real_child_processes() {
    let (_root, compile_config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\n' '[ERROR] COMPILATION ERROR' '[ERROR] src/Foo.java:[1,1] missing symbol' >&2\nexit 1\n",
    );
    let compile = MavenBuildResult::from_run(
        MavenRunner::discover(&compile_config)
            .unwrap()
            .run(&MavenInvocation {
                phase: LifecyclePhase::Compile,
                module: None,
                also_make: false,
            })
            .await,
    );
    assert_eq!(compile.outcome, MavenBuildOutcome::CompilationError);
    assert_eq!(compile.compiler_diagnostics.len(), 2);

    let (_root, verify_config) = wrapper_project(
        "#!/bin/sh\nprintf '%s\n' '[ERROR] There are test failures' 'Tests run: 2, Failures: 1, Errors: 0' >&2\nexit 1\n",
    );
    let verify = MavenBuildResult::from_run(
        MavenRunner::discover(&verify_config)
            .unwrap()
            .run(&MavenInvocation {
                phase: LifecyclePhase::Verify,
                module: Some("core".to_owned()),
                also_make: true,
            })
            .await,
    );
    assert_eq!(verify.outcome, MavenBuildOutcome::TestFailure);
}

#[test]
fn explains_offline_artifact_resolution_without_misclassifying_other_runs() {
    let offline_failure = MavenBuildResult::from_run(MavenRunResult {
            status: MavenRunStatus::BuildFailure,
            exit_code: Some(1),
            duration_ms: 1,
            timed_out: false,
            output_cut_short: false,
            stdout: "[ERROR] Cannot access central in offline mode and the artifact org.example:demo:jar:1.0 has not been downloaded from it before."
                .to_owned(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            redaction_count: 0,
            stream_tails: StreamTails::default(),
        });
    let notice = offline_failure
        .policy_notice
        .expect("offline repository resolution should explain the server policy");
    assert!(notice.contains("MAVEN_EXECUTION_NETWORK=true"));
    assert!(notice.contains("intentional security policy"));
    assert!(notice.contains("not necessarily a project error"));

    let unrelated_failure = MavenBuildResult::from_run(MavenRunResult {
        status: MavenRunStatus::BuildFailure,
        exit_code: Some(1),
        duration_ms: 1,
        timed_out: false,
        output_cut_short: false,
        stdout: "[ERROR] Failed to execute goal: invalid configuration".to_owned(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        redaction_count: 0,
        stream_tails: StreamTails::default(),
    });
    assert_eq!(unrelated_failure.policy_notice, None);

    let successful_run = MavenBuildResult::from_run(MavenRunResult {
        status: MavenRunStatus::Success,
        exit_code: Some(0),
        duration_ms: 1,
        timed_out: false,
        output_cut_short: false,
        stdout: "Cannot access central in offline mode".to_owned(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        redaction_count: 0,
        stream_tails: StreamTails::default(),
    });
    assert_eq!(successful_run.policy_notice, None);
}

#[test]
fn rediscovery_rereads_the_reactor_and_keeps_the_last_focused_test_state() {
    let (root, config) = wrapper_project("#!/bin/sh\nexit 0\n");
    let runner = MavenRunner::discover(&config).unwrap();
    let before = runner.fingerprint_paths();
    write_pom(&root.path().join("extra/pom.xml"), "extra", "jar", &[]);
    write_pom(
        &root.path().join("pom.xml"),
        "root",
        "pom",
        &["core", "apps", "extra"],
    );

    let refreshed = runner
        .rediscover(
            &MavenExecutionConfig {
                trusted_project_directories: Vec::new(),
                maven_executable: config.maven_executable.clone(),
                execution_repository: config.execution_repository.clone(),
                timeout: config.timeout,
                max_output_bytes: config.max_output_bytes,
                max_results: config.max_results,
                network_enabled: config.network_enabled,
                allow_arbitrary_execution: config.allow_arbitrary_execution,
                java_environment: config.java_environment.clone(),
                child_environment: config.child_environment.clone(),
            },
            Arc::new(Semaphore::new(1)),
        )
        .unwrap();

    assert!(
        refreshed
            .project()
            .modules
            .iter()
            .any(|module| module.selector == "extra")
    );
    assert!(Arc::ptr_eq(
        &runner.last_test_result,
        &refreshed.last_test_result
    ));
    let after = refreshed.fingerprint_paths();
    assert!(!before.contains(&refreshed.root.join("extra/pom.xml")));
    assert!(after.contains(&refreshed.root.join("extra/pom.xml")));
    for expected in [
        "pom.xml",
        "mvnw",
        ".mvn/wrapper/maven-wrapper.properties",
        "apps/web/pom.xml",
    ] {
        assert!(after.contains(&refreshed.root.join(expected)), "{expected}");
    }
}
