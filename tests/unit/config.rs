use super::*;
use tempfile::TempDir;

#[test]
fn default_config_is_not_bound_to_repository_or_project_root() {
    let config = Config::from_env().unwrap();
    assert_eq!(config.max_results, DEFAULT_MAX_RESULTS);
    assert_eq!(config.max_source_bytes, DEFAULT_MAX_SOURCE_BYTES);
    assert_eq!(config.max_project_indexes, DEFAULT_MAX_PROJECT_INDEXES);
    assert_eq!(
        config.max_project_index_bytes,
        DEFAULT_MAX_PROJECT_INDEX_BYTES
    );
    assert_eq!(config.max_heavy_jobs, DEFAULT_MAX_HEAVY_JOBS);
    assert_eq!(config.max_queued_heavy_jobs, DEFAULT_MAX_QUEUED_HEAVY_JOBS);
    assert_eq!(config.max_index_workers, default_index_workers());
    assert!((1..=DEFAULT_MAX_INDEX_WORKERS_CAP).contains(&config.max_index_workers));
    assert!(SERVER_ONLY_ENVIRONMENT.contains(&"MAX_INDEX_WORKERS"));
    assert_eq!(
        config.max_mcp_response_bytes,
        DEFAULT_MAX_MCP_RESPONSE_BYTES
    );
    assert_eq!(
        config.max_mcp_result_cache_bytes,
        DEFAULT_MAX_MCP_RESULT_CACHE_BYTES
    );
    assert_eq!(
        config.execution.timeout,
        Duration::from_secs(DEFAULT_MAVEN_TIMEOUT_SECONDS as u64)
    );
    assert_eq!(config.execution.java_environment, JavaEnvironment::Inherit);
    assert!(!config.execution.allow_arbitrary_execution);
}

#[test]
fn arbitrary_execution_is_an_explicit_server_only_opt_in() {
    let name = "MAVEN_ALLOW_ARBITRARY_EXECUTION";
    let parse = |value: Option<&str>| parse_boolean(name, value.map(std::ffi::OsStr::new), false);

    assert!(!parse(None).unwrap());
    assert!(parse(Some("true")).unwrap() && parse(Some("1")).unwrap());
    assert!(!parse(Some("FALSE")).unwrap() && !parse(Some("0")).unwrap());
    for invalid in ["", "yes", "on", "true "] {
        let error = parse(Some(invalid)).unwrap_err().to_string();
        assert!(error.contains(name), "{invalid:?}: {error}");
    }
    assert!(SERVER_ONLY_ENVIRONMENT.contains(&name));
}

#[test]
fn trusted_project_directories_are_canonicalized_and_deduplicated() {
    let root = TempDir::new().unwrap();
    let nested = root.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let value = env::join_paths([root.path(), nested.as_path(), root.path()]).unwrap();

    assert_eq!(
        parse_trusted_project_directories(value).unwrap(),
        vec![
            root.path().canonicalize().unwrap(),
            nested.canonicalize().unwrap()
        ]
    );
}

#[test]
fn trusted_project_directories_reject_relative_paths() {
    let error = parse_trusted_project_directories(OsString::from("relative-projects")).unwrap_err();

    assert!(error.to_string().contains("entries must be absolute paths"));
}

#[test]
fn index_cache_directory_prefers_the_override_then_xdg_then_home() {
    let directory = |configured: Option<&str>, xdg: Option<&str>, home: Option<&str>| {
        index_cache_directory(
            configured.map(OsString::from),
            xdg.map(OsString::from),
            home.map(OsString::from),
        )
    };

    assert_eq!(
        directory(Some("/cache"), Some("/xdg"), Some("/home/u")).unwrap(),
        Some(PathBuf::from("/cache"))
    );
    assert_eq!(
        directory(None, Some("/xdg"), Some("/home/u")).unwrap(),
        Some(PathBuf::from("/xdg/maven-mcp/index"))
    );
    assert_eq!(
        directory(None, Some("relative"), Some("/home/u")).unwrap(),
        Some(PathBuf::from("/home/u/.cache/maven-mcp/index")),
        "a relative XDG_CACHE_HOME is ignored"
    );
    assert_eq!(directory(None, None, None).unwrap(), None);
    assert!(
        directory(Some("relative"), None, None)
            .unwrap_err()
            .to_string()
            .contains("MAVEN_MCP_CACHE_DIR must be an absolute path")
    );
}

#[test]
fn mcp_response_limits_default_to_12_kib_and_64_mib() {
    assert_eq!(DEFAULT_MAX_MCP_RESPONSE_BYTES, 12_288);
    assert_eq!(DEFAULT_MAX_MCP_RESULT_CACHE_BYTES, 64 * 1024 * 1024);
    assert!(SERVER_ONLY_ENVIRONMENT.contains(&"MAX_MCP_RESPONSE_BYTES"));
    assert!(SERVER_ONLY_ENVIRONMENT.contains(&"MAX_MCP_RESULT_CACHE_BYTES"));
}

#[test]
fn positive_limits_accept_missing_and_valid_values_and_reject_zero_and_invalid_ones() {
    for name in ["MAX_MCP_RESPONSE_BYTES", "MAX_MCP_RESULT_CACHE_BYTES"] {
        let parse = |value: Option<&str>| parse_positive(name, value.map(std::ffi::OsStr::new), 7);

        assert_eq!(parse(None).unwrap(), 7, "a missing {name} uses the default");
        assert_eq!(parse(Some("4096")).unwrap(), 4096);
        let zero = parse(Some("0")).unwrap_err().to_string();
        assert!(
            zero.contains(name) && zero.contains("greater than zero"),
            "{zero}"
        );
        for invalid in ["", "-1", "12k", "1.5", "99999999999999999999999"] {
            let error = parse(Some(invalid)).unwrap_err().to_string();
            assert!(
                error.contains(name) && error.contains("positive integer"),
                "{invalid:?}: {error}"
            );
        }
    }
}

fn variables(names: &[&str]) -> Vec<(OsString, OsString)> {
    names
        .iter()
        .map(|name| (OsString::from(name), OsString::from("value")))
        .collect()
}

fn selected(environment: &ChildEnvironment, names: &[&str]) -> Vec<String> {
    environment
        .select(variables(names))
        .into_iter()
        .map(|(name, _)| name.into_string().unwrap())
        .collect()
}

fn child_environment(mode: Option<&str>, allowlist: Option<&str>) -> Result<ChildEnvironment> {
    parse_child_environment(
        mode.map(std::ffi::OsStr::new),
        allowlist.map(std::ffi::OsStr::new),
    )
}

#[test]
fn the_default_child_environment_keeps_only_what_maven_and_java_need() {
    let passed = [
        "HOME",
        "USER",
        "LOGNAME",
        "PATH",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "TMPDIR",
        "JAVA_HOME",
        "JAVA_TOOL_OPTIONS",
        "JDK_JAVA_OPTIONS",
        "MAVEN_OPTS",
        "MAVEN_ARGS",
        "MAVEN_USER_HOME",
        "MAVEN_CONFIG",
        "M2_HOME",
        "MAVEN_HOME",
        "JENV_ROOT",
        "HTTP_PROXY",
        "https_proxy",
        "NO_PROXY",
        "no_proxy",
        "TERM",
        "CI",
    ];
    let withheld = [
        "SECRET_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "SSH_AUTH_SOCK",
        "MAVEN_TRUSTED_PROJECT_DIRECTORIES",
        "MAVEN_EXECUTABLE",
        "MAVEN_EXECUTION_NETWORK",
        "MVNW_PASSWORD",
        "PATHEXT",
        "path",
    ];
    let environment = child_environment(None, None).unwrap();

    assert_eq!(environment, ChildEnvironment::default());
    assert_eq!(
        child_environment(Some("allowlist"), None).unwrap(),
        environment
    );
    assert_eq!(selected(&environment, &passed), passed);
    assert_eq!(selected(&environment, &withheld), Vec::<String>::new());
}

#[test]
fn allowlist_entries_are_names_or_prefixes_and_inherit_passes_everything_else() {
    let names = ["EXACT", "EXACT_NOT", "PRE_ONE", "PRE", "RUST_LOG"];
    let extended = child_environment(None, Some("EXACT, PRE_*")).unwrap();
    assert_eq!(selected(&extended, &names), ["EXACT", "PRE_ONE"]);

    let inherited = child_environment(Some("INHERIT"), Some("EXACT")).unwrap();
    assert_eq!(inherited, ChildEnvironment::Inherit);
    assert_eq!(
        selected(&inherited, &names),
        ["EXACT", "EXACT_NOT", "PRE_ONE", "PRE"],
        "server-only variables are never passed on"
    );

    // Not even an allowlist entry that matches them passes server-only variables.
    let server_only = child_environment(None, Some("RUST_LOG,MAX_*")).unwrap();
    assert!(selected(&server_only, &["RUST_LOG", "MAX_RESULTS"]).is_empty());
}

#[test]
fn invalid_child_environment_settings_name_the_variable() {
    for mode in ["", "all", "none", "inherit "] {
        let error = child_environment(Some(mode), None).unwrap_err().to_string();
        assert!(
            error.contains("MAVEN_MCP_CHILD_ENVIRONMENT"),
            "{mode:?}: {error}"
        );
    }
    for allowlist in [
        "", " ", "A,", "A,,B", "*", "A*B", "*_TOKEN", "A=B", "A B", "1A",
    ] {
        for mode in [None, Some("inherit")] {
            let error = child_environment(mode, Some(allowlist))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("MAVEN_CHILD_ENVIRONMENT_ALLOWLIST"),
                "{allowlist:?}: {error}"
            );
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_maven_executable_must_be_an_absolute_executable_file() {
    let root = TempDir::new().unwrap();
    let executable = root.path().join("mvn");
    let plain = root.path().join("plain");
    for (path, mode) in [(&executable, 0o755), (&plain, 0o644)] {
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        set_mode(path, mode);
    }
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&executable, &link).unwrap();

    for accepted in [&executable, &link] {
        assert_eq!(
            &parse_maven_executable(accepted.into()).unwrap(),
            accepted,
            "the configured spelling is kept"
        );
    }
    for (value, reason) in [
        (PathBuf::new(), "must be an absolute path"),
        (PathBuf::from("mvn"), "must be an absolute path"),
        (root.path().join("absent"), "must name an existing file"),
        (root.path().to_owned(), "must name a file"),
        (plain, "is not executable; run `chmod +x`"),
    ] {
        let error = parse_maven_executable(value.clone().into()).unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("MAVEN_EXECUTABLE ") && message.contains(reason),
            "{value:?}: {message}"
        );
    }
}

#[test]
fn an_execution_repository_must_be_an_absolute_writable_directory() {
    let root = TempDir::new().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, "").unwrap();
    let read_only = root.path().join("read-only");
    std::fs::create_dir(&read_only).unwrap();
    set_mode(&read_only, 0o555);

    assert_eq!(
        parse_execution_repository(root.path().into()).unwrap(),
        root.path()
    );
    assert_eq!(
        std::fs::read_dir(root.path()).unwrap().count(),
        2,
        "the check creates nothing"
    );
    let mut rejected = vec![
        (PathBuf::new(), "must be an absolute path"),
        (PathBuf::from("repository"), "must be an absolute path"),
        (
            root.path().join("absent"),
            "must name an existing directory",
        ),
        (file, "must name a directory"),
    ];
    // A privileged user may write the directory despite its mode.
    if access(&read_only, AccessFlags::W_OK).is_err() {
        rejected.push((read_only.clone(), "must be a writable directory"));
    }
    for (value, reason) in rejected {
        let error = parse_execution_repository(value.clone().into()).unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("MAVEN_EXECUTION_REPO_PATH ") && message.contains(reason),
            "{value:?}: {message}"
        );
    }
    set_mode(&read_only, 0o755);
}
