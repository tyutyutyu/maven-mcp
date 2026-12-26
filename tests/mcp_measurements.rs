//! Cost measurements over STDIO. Each one enforces a threshold relative to another cost
//! of the same run, so it holds on slow and on instrumented builds.

mod support;

use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::call;
use support::project::{
    UNPAGED, controlled_project, extra_projects, persisted_counters, repository_jar, runtime_status,
};

/// Holds the measurements back from each other: each one compares wall-clock times.
static MEASUREMENT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Records the cost profile of a project index on a generated fixture: a reused index answers
/// at least ten times faster than the cold build. Run with
/// `cargo test --test mcp_measurements --locked -- --nocapture` to see the figures.
#[tokio::test]
async fn measure_cold_reuse_invalidation_and_eviction_costs() -> Result<()> {
    let _alone = MEASUREMENT.lock().await;
    const JARS: usize = 3;
    const CLASSES_PER_JAR: usize = 3_000;
    const REUSE_REPETITIONS: u32 = 20;

    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 2)?;
    let first = projects[0].clone();
    let classpath = (0..JARS)
        .map(|jar| {
            let path = repository_jar(&first, &format!("bulk{jar}"));
            let classes = (0..CLASSES_PER_JAR)
                .map(|class| format!("org/t/bulk{jar}/Generated{class}"))
                .collect::<Vec<_>>();
            support::write_class_jar(&path, &classes).map(|()| path)
        })
        .collect::<Result<Vec<_>>>()?;
    for project in &projects {
        support::set_controlled_classpath(project, &classpath)?;
    }
    let runtime = tempfile::tempdir()?;
    let (client, pid) = server
        .connect_with_limits(&[
            ("MAX_PROJECT_INDEXES", "1"),
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
        ])
        .await?;
    let status = || runtime_status(runtime.path(), pid);
    let rss = |status: &Value, key: &str| status["memory"][key].as_u64().unwrap_or_default();
    let timed = |label: &'static str| (label, std::time::Instant::now());
    let search = |project: &Path| {
        call(
            &client,
            "search_classes",
            json!({ "project_path": project.display().to_string(), "query": "Generated2999", "limit": 50 }),
        )
    };

    call(
        &client,
        "inspect_maven_project",
        json!({ "project_path": first.display().to_string() }),
    )
    .await?;
    let baseline_rss = rss(&status()?, "rss_bytes");

    let (_, started) = timed("cold");
    assert_eq!(
        search(&first).await?["results"].as_array().unwrap().len(),
        JARS
    );
    let cold = started.elapsed();
    let built = status()?;
    let estimated = built["projects"][0]["estimated_bytes"].as_u64().unwrap();
    let steady_rss = rss(&built, "rss_bytes");
    let peak_rss = rss(&built, "peak_rss_bytes");

    let (_, started) = timed("reuse");
    for _ in 0..REUSE_REPETITIONS {
        search(&first).await?;
    }
    let reuse = started.elapsed() / REUSE_REPETITIONS;
    assert_eq!(
        support::controlled_classpath_runs(&first),
        1,
        "reuse ran Maven"
    );

    call(
        &client,
        "run_maven",
        json!({ "project_path": first.display().to_string(), "arguments": ["-v"] }),
    )
    .await?;
    let (_, started) = timed("rebuild");
    search(&first).await?;
    let rebuild = started.elapsed();
    assert_eq!(support::controlled_classpath_runs(&first), 2);

    let (_, started) = timed("evicting");
    search(&projects[1]).await?;
    let evicting = started.elapsed();
    let evicted = status()?;
    assert_eq!(evicted["cache"]["entries"], 1);
    assert!(evicted["cache"]["evictions"].as_u64().unwrap() >= 1);

    assert!(estimated > 0 && peak_rss >= steady_rss && steady_rss > 0);
    assert!(
        reuse < cold / 10,
        "a reused index must answer in under a tenth of the cold build: reuse {reuse:?}, cold {cold:?}"
    );
    eprintln!(
        "MEASUREMENT fixture_jars={JARS} classes_per_jar={CLASSES_PER_JAR} reuse_repetitions={REUSE_REPETITIONS} \
         cold_ms={} reuse_ms={:.3} rebuild_after_run_maven_ms={} evicting_build_ms={} \
         estimated_index_bytes={estimated} baseline_rss_bytes={baseline_rss} steady_rss_bytes={steady_rss} \
         peak_rss_bytes={peak_rss} retained_bytes_after_eviction={}",
        cold.as_millis(),
        reuse.as_secs_f64() * 1000.0,
        rebuild.as_millis(),
        evicting.as_millis(),
        evicted["cache"]["retained_bytes"],
    );

    client.cancel().await?;
    Ok(())
}

/// Member search over a JAR with many classes returns the sorted, limited result and costs less
/// than five cold index builds, so it cannot open the JAR once per class. Run with
/// `cargo test --test mcp_measurements --locked measure_member_search -- --nocapture`; the
/// number of opens of the bulk JAR is counted outside the test (`strace -f -e trace=openat`).
#[tokio::test]
async fn measure_member_search_over_a_jar_with_many_classes() -> Result<()> {
    let _alone = MEASUREMENT.lock().await;
    const CLASSES: usize = 3_000;
    const LIMIT: usize = 50;

    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 1)?;
    let project = projects[0].clone();
    let bulk = repository_jar(&project, "bulkmembers");
    let classes = (0..CLASSES)
        .map(|class| format!("org/t/bulk/Generated{class:04}"))
        .collect::<Vec<_>>();
    support::write_class_jar(&bulk, &classes)?;
    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha"), bulk])?;
    let runtime = tempfile::tempdir()?;
    let (client, pid) = server
        .connect_with_limits(&[
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
            UNPAGED,
        ])
        .await?;
    let project_path = project.display().to_string();
    let members = |query: &str, jar: Option<&str>| {
        let mut arguments = json!({ "project_path": project_path, "query": query, "limit": LIMIT });
        if let Some(jar) = jar {
            arguments["jar"] = json!(jar);
        }
        call(&client, "search_class_members", arguments)
    };

    // Warm the project index so that only the member search is timed.
    let started = std::time::Instant::now();
    call(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "Generated0000" }),
    )
    .await?;
    let cold = started.elapsed();
    let before_rss = runtime_status(runtime.path(), pid)?["memory"]["rss_bytes"]
        .as_u64()
        .unwrap_or_default();

    let started = std::time::Instant::now();
    let found = members("value", Some("org.t:bulkmembers:1.0")).await?;
    let elapsed = started.elapsed();
    let results = found["results"].as_array().unwrap();
    assert_eq!(results.len(), LIMIT);
    let class_names = results
        .iter()
        .map(|result| result["class_name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let expected = (0..LIMIT)
        .map(|class| format!("org.t.bulk.Generated{class:04}"))
        .collect::<Vec<_>>();
    assert_eq!(class_names, expected);
    assert!(results.iter().all(|result| result["name"] == "value"));

    // Every class of the other JAR is also visited when no JAR is selected, and the bulk JAR
    // still sorts after the single-class one by coordinate.
    let all = members("value", None).await?;
    assert_eq!(all["results"].as_array().unwrap().len(), LIMIT);
    assert_eq!(all["results"][0]["jar"]["coordinate"], "org.t:alpha:1.0");

    assert!(
        elapsed < cold * 5,
        "a member search must cost less than five cold builds: search {elapsed:?}, cold {cold:?}"
    );

    let after = runtime_status(runtime.path(), pid)?;
    eprintln!(
        "MEASUREMENT member_search classes={CLASSES} limit={LIMIT} search_ms={} \
         rss_before_bytes={before_rss} rss_after_bytes={} peak_rss_bytes={}",
        elapsed.as_millis(),
        after["memory"]["rss_bytes"],
        after["memory"]["peak_rss_bytes"],
    );
    client.cancel().await?;
    Ok(())
}

/// Measures `search_type_hierarchy` over STDIO on one wide and deep project index: a search of
/// the built index takes less than half of the first call, which builds it. Run with
/// `cargo test --test mcp_measurements --locked measure_type_hierarchy -- --nocapture`.
#[tokio::test]
async fn measure_type_hierarchy_search_over_a_wide_and_deep_graph() -> Result<()> {
    let _alone = MEASUREMENT.lock().await;
    const TREES: usize = 20;
    const DEPTH: usize = 20;
    const WIDTH: usize = 10;
    const REPETITIONS: u32 = 5;
    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 1)?;
    let project = projects[0].clone();
    let mut names = Vec::new();
    for tree in 0..TREES {
        for level in 0..DEPTH {
            for leaf in 0..WIDTH {
                let parent = if level == 0 {
                    format!("org/t/T{tree:02}Root")
                } else {
                    format!("org/t/T{tree:02}L{:02}N00", level - 1)
                };
                names.push((format!("org/t/T{tree:02}L{level:02}N{leaf:02}"), parent));
            }
        }
    }
    let classes = names
        .iter()
        .map(|(name, parent)| (name.as_str(), parent.as_str(), &[][..]))
        .collect::<Vec<_>>();
    let measured = repository_jar(&project, "measured");
    support::write_hierarchy_jar(&measured, &classes)?;
    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha"), measured])?;
    let runtime = tempfile::tempdir()?;
    let (client, pid) = server
        .connect_with_limits(&[
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
            ("MAX_RESULTS", "100000"),
            UNPAGED,
        ])
        .await?;
    let project_path = project.display().to_string();
    let search = || {
        call(
            &client,
            "search_type_hierarchy",
            json!({
                "project_path": project_path,
                "type_name": "org.t.T00Root",
                "transitive": true,
                "limit": 100_000,
            }),
        )
    };
    // The first call builds the project index.
    let started = std::time::Instant::now();
    let first = search().await?;
    let cold = started.elapsed();
    assert_eq!(first["results"].as_array().unwrap().len(), DEPTH * WIDTH);
    let started = std::time::Instant::now();
    for _ in 0..REPETITIONS {
        assert_eq!(search().await?, first);
    }
    let elapsed = started.elapsed() / REPETITIONS;
    assert!(
        elapsed < cold / 2,
        "a search of a built index must take less than half of the cold call: search {elapsed:?}, cold {cold:?}"
    );
    let status = runtime_status(runtime.path(), pid)?;
    eprintln!(
        "MEASUREMENT type_hierarchy classes={} matches={} repetitions={REPETITIONS} \
         search_ms={} index_estimated_bytes={} rss_bytes={}",
        names.len(),
        DEPTH * WIDTH,
        elapsed.as_millis(),
        status["projects"][0]["estimated_bytes"],
        status["memory"]["rss_bytes"],
    );
    client.cancel().await?;
    Ok(())
}

/// Records the cost of the full-scan searches over a 300-JAR classpath: each search that is
/// answered from the index costs less than a fifth of the member search, which reads the JARs.
/// Run with `cargo test --test mcp_measurements --locked measure_full_scan -- --nocapture`.
#[tokio::test]
async fn measure_full_scan_searches_over_300_jars() -> Result<()> {
    let _alone = MEASUREMENT.lock().await;
    const JARS: usize = 300;
    const CLASSES_PER_JAR: usize = 200;
    const REPETITIONS: u32 = 3;

    let server = TestServer::start_with_project().await?;
    let projects = extra_projects(&server, 1)?;
    let project = projects[0].clone();
    let classpath = (0..JARS)
        .map(|jar| {
            let path = repository_jar(&project, &format!("scan{jar:03}"));
            let classes = (0..CLASSES_PER_JAR)
                .map(|class| format!("org/t/scan{jar:03}/Generated{class:03}"))
                .collect::<Vec<_>>();
            support::write_class_jar(&path, &classes).map(|()| path)
        })
        .collect::<Result<Vec<_>>>()?;
    support::set_controlled_classpath(&project, &classpath)?;
    let runtime = tempfile::tempdir()?;
    let (client, pid) = server
        .connect_with_limits(&[
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
            // The controlled wrapper prints all 300 classpath entries.
            ("MAX_MAVEN_OUTPUT_BYTES", "1048576"),
            ("MAX_RESULTS", "100"),
            UNPAGED,
        ])
        .await?;
    let project_path = project.display().to_string();
    // The first call builds the project index and is not timed.
    call(
        &client,
        "search_classes",
        json!({ "project_path": project_path, "query": "Generated000" }),
    )
    .await?;

    let measured = [
        (
            "class_references",
            "search_class_references",
            json!({ "project_path": project_path, "class_name": "java.lang.Object", "direction": "inbound" }),
            100,
        ),
        (
            "type_hierarchy_no_hit",
            "search_type_hierarchy",
            json!({ "project_path": project_path, "type_name": "java.lang.Object", "transitive": true, "jar": "org.t:absent:1.0" }),
            0,
        ),
        (
            "class_members",
            "search_class_members",
            json!({ "project_path": project_path, "query": "value" }),
            100,
        ),
        (
            "cache_hit_classes",
            "search_classes",
            json!({ "project_path": project_path, "query": "Generated000" }),
            100,
        ),
    ];
    let mut costs = std::collections::BTreeMap::new();
    for (label, tool, arguments, expected) in measured {
        let started = std::time::Instant::now();
        for _ in 0..REPETITIONS {
            let found = call(&client, tool, arguments.clone()).await?;
            assert_eq!(
                found["results"].as_array().unwrap().len(),
                expected,
                "{label}"
            );
        }
        let elapsed = started.elapsed() / REPETITIONS;
        costs.insert(label, elapsed);
        let status = runtime_status(runtime.path(), pid)?;
        eprintln!(
            "MEASUREMENT full_scan search={label} jars={JARS} classes={} repetitions={REPETITIONS} \
             search_ms={:.1} rss_bytes={} peak_rss_bytes={}",
            JARS * CLASSES_PER_JAR,
            elapsed.as_secs_f64() * 1000.0,
            status["memory"]["rss_bytes"],
            status["memory"]["peak_rss_bytes"],
        );
    }
    let jar_reading = costs["class_members"];
    for label in [
        "class_references",
        "type_hierarchy_no_hit",
        "cache_hit_classes",
    ] {
        assert!(
            costs[label] < jar_reading / 5,
            "{label} must cost less than a fifth of the member search: {:?}, member search {jar_reading:?}",
            costs[label]
        );
    }
    client.cancel().await?;
    Ok(())
}

/// Startup, cold, warm and incremental first-search costs of the on-disk cache across real
/// STDIO processes: a warm first search is faster than a cold one. Run with
/// `cargo test --test mcp_measurements --locked measure_persistent_cache -- --nocapture`.
#[tokio::test]
async fn measure_persistent_cache_startup_cold_warm_and_incremental_costs() -> Result<()> {
    let _alone = MEASUREMENT.lock().await;
    const JARS: usize = 3;
    const CLASSES_PER_JAR: usize = 3_000;

    let (server, project) = controlled_project().await?;
    let classpath = (0..JARS)
        .map(|jar| {
            let path = repository_jar(&project, &format!("bulk{jar}"));
            let classes = (0..CLASSES_PER_JAR)
                .map(|class| format!("org/t/bulk{jar}/Generated{class}"))
                .collect::<Vec<_>>();
            support::write_class_jar(&path, &classes).map(|()| path)
        })
        .collect::<Result<Vec<_>>>()?;
    support::set_controlled_classpath(&project, &classpath)?;
    support::settle_tree(&project)?;
    let first_search = |label: &'static str, persistence: &'static str| {
        let (server, project) = (&server, &project);
        async move {
            let runtime = tempfile::tempdir()?;
            let started = std::time::Instant::now();
            let (client, pid) = server
                .connect_with_limits(&[
                    ("MAVEN_MCP_INDEX_CACHE", persistence),
                    ("MAVEN_TIMEOUT_SECONDS", "30"),
                    ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
                ])
                .await?;
            let startup = started.elapsed();
            let started = std::time::Instant::now();
            let found = call(
                &client,
                "search_classes",
                json!({ "project_path": project.display().to_string(), "query": "Generated2999" }),
            )
            .await?;
            let query = started.elapsed();
            assert_eq!(found["results"].as_array().unwrap().len(), JARS, "{label}");
            let status = runtime_status(runtime.path(), pid)?;
            client.cancel().await?;
            anyhow::Ok((startup, query, status))
        }
    };

    // The earlier behavior: every new process resolves the classpath and indexes every JAR.
    let (_, uncached, uncached_status) = first_search("uncached", "false").await?;
    let (startup, cold, cold_status) = first_search("cold", "true").await?;
    let (_, warm, warm_status) = first_search("warm", "true").await?;
    assert_eq!(persisted_counters(&warm_status["cache"]), (1, 3, 0));
    assert!(
        warm < cold,
        "a warm first search must be faster than a cold one: warm {warm:?}, cold {cold:?}"
    );
    support::write_class_jar(
        &classpath[0],
        &(0..CLASSES_PER_JAR)
            .map(|class| format!("org/t/bulk0/Generated{class}"))
            .chain(["org/t/bulk0/Extra".to_owned()])
            .collect::<Vec<_>>(),
    )?;
    support::settle_tree(&project)?;
    let (_, incremental, incremental_status) = first_search("incremental", "true").await?;
    assert_eq!(persisted_counters(&incremental_status["cache"]), (1, 2, 1));
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    let rss = |status: &Value, key: &str| status["memory"][key].as_u64().unwrap_or_default();
    eprintln!(
        "MEASUREMENT persistent_cache fixture_jars={JARS} classes_per_jar={CLASSES_PER_JAR} \
         startup_ms={} uncached_first_query_ms={} cold_first_query_ms={} warm_first_query_ms={} \
         incremental_first_query_ms={} cache_file_bytes={} uncached_peak_rss_bytes={} \
         cold_peak_rss_bytes={} warm_peak_rss_bytes={} incremental_peak_rss_bytes={}",
        startup.as_millis(),
        uncached.as_millis(),
        cold.as_millis(),
        warm.as_millis(),
        incremental.as_millis(),
        std::fs::metadata(server.index_cache_database())?.len(),
        rss(&uncached_status, "peak_rss_bytes"),
        rss(&cold_status, "peak_rss_bytes"),
        rss(&warm_status, "peak_rss_bytes"),
        rss(&incremental_status, "peak_rss_bytes"),
    );
    Ok(())
}
