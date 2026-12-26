//! The on-disk index cache across real STDIO processes: reuse, invalidation, damage,
//! concurrent writers and the size budget.

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use support::TestServer;
use support::calls::{Client, call};
use support::debug_log::StderrLog;
use support::project::{
    assert_refreshed, class_list, class_names, controlled_project, names, persisted_counters,
    repository_jar, repository_snapshot, runtime_status,
};
use support::requests::{spawn_search, wait_for_file};

/// Limits of a server process that uses the TestServer's on-disk index cache.
const PERSISTED: &[(&str, &str)] = &[
    ("MAVEN_TIMEOUT_SECONDS", "30"),
    support::PERSISTENT_INDEX_CACHE,
];

/// A controlled project with `alpha` and `beta` on the classpath and a root `target/classes`
/// reactor output, every file old enough to be persisted.
async fn persisted_project() -> Result<(TestServer, PathBuf)> {
    let (server, project) = controlled_project().await?;
    let classes = project.join("target/classes");
    support::write_class_directory(&classes, &class_list(&["org/example/ReactorOne"]))?;
    support::set_controlled_classpath(
        &project,
        &[
            repository_jar(&project, "alpha"),
            repository_jar(&project, "beta"),
            classes,
        ],
    )?;
    support::settle_tree(&project)?;
    Ok((server, project))
}

/// One search in a fresh STDIO process: its class names and the process's cache counters.
async fn search_in_new_process(
    server: &TestServer,
    project: &Path,
    query: &str,
    limits: &[(&str, &str)],
) -> Result<(BTreeSet<String>, Value)> {
    let runtime = tempfile::tempdir()?;
    let runtime_dir = runtime.path().to_str().unwrap().to_owned();
    let mut limits = limits.to_vec();
    limits.push(("MAVEN_MCP_RUNTIME_DIR", &runtime_dir));
    let (client, pid) = server.connect_with_limits(&limits).await?;
    let found = class_names(&client, project, query).await;
    let cache = runtime_status(runtime.path(), pid)?["cache"].clone();
    client.cancel().await?;
    Ok((found?, cache))
}

fn integrity(database: &Path) -> Result<String> {
    Ok(rusqlite::Connection::open(database)?
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))?)
}

fn every_class() -> BTreeSet<String> {
    names(&["org.example.ReactorOne", "org.t.AlphaOne", "org.t.BetaOne"])
}

#[tokio::test]
async fn a_new_stdio_process_reuses_the_persisted_index_without_maven_or_a_startup_scan()
-> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let (server, project) = persisted_project().await?;
    let repository = repository_snapshot(&project)?;
    let database = server.index_cache_database();

    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache), (0, 0, 3), "cold build");
    assert_eq!(support::controlled_classpath_runs(&project), 1);
    let mode =
        |path: &Path| std::fs::metadata(path).map(|metadata| metadata.permissions().mode() & 0o777);
    assert_eq!(mode(&database)?, 0o600);
    assert_eq!(mode(database.parent().unwrap())?, 0o700);

    // Starting a process and serving a project-independent request reads no cache.
    let modified = std::fs::metadata(&database)?.modified()?;
    let runtime = tempfile::tempdir()?;
    let (client, pid) = server
        .connect_with_limits(&[
            support::PERSISTENT_INDEX_CACHE,
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
        ])
        .await?;
    call(
        &client,
        "inspect_maven_project",
        json!({ "project_path": project.display().to_string() }),
    )
    .await?;
    let idle = runtime_status(runtime.path(), pid)?["cache"].clone();
    assert_eq!(persisted_counters(&idle), (0, 0, 0));
    assert_eq!(idle["misses"], 0);
    client.cancel().await?;

    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache), (1, 3, 0), "warm first search");
    assert_eq!(
        support::controlled_classpath_runs(&project),
        1,
        "no Maven run"
    );
    assert!(std::fs::metadata(&database)?.modified()? >= modified);
    assert_eq!(
        repository_snapshot(&project)?,
        repository,
        "repository unchanged"
    );
    Ok(())
}

#[tokio::test]
async fn persisted_entries_never_serve_changed_artifacts_poms_or_reactor_outputs() -> Result<()> {
    let (server, project) = persisted_project().await?;
    search_in_new_process(&server, &project, "One", PERSISTED).await?;

    // A modified repository JAR is re-read; the other entries and the classpath are reused.
    support::write_class_jar(
        &repository_jar(&project, "alpha"),
        &class_list(&["org/t/AlphaOne", "org/t/AlphaTwo"]),
    )?;
    support::settle_tree(&project)?;
    let (found, cache) = search_in_new_process(&server, &project, "Alpha", PERSISTED).await?;
    assert_eq!(found, names(&["org.t.AlphaOne", "org.t.AlphaTwo"]));
    assert_eq!(persisted_counters(&cache), (1, 2, 1));
    assert_eq!(support::controlled_classpath_runs(&project), 1);

    // Added and deleted reactor class files are visible to the next process.
    let classes = project.join("target/classes");
    support::write_class_directory(&classes, &class_list(&["org/example/ReactorTwo"]))?;
    std::fs::remove_file(classes.join("org/example/ReactorOne.class"))?;
    support::settle_tree(&project)?;
    let (found, cache) = search_in_new_process(&server, &project, "Reactor", PERSISTED).await?;
    assert_eq!(found, names(&["org.example.ReactorTwo"]));
    assert_eq!(persisted_counters(&cache), (1, 2, 1));

    // A deleted classpath artifact makes the persisted classpath invalid: Maven decides again.
    std::fs::remove_file(repository_jar(&project, "beta"))?;
    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha"), classes])?;
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, names(&["org.t.AlphaOne"]));
    assert_eq!(persisted_counters(&cache), (0, 2, 0));
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    // A POM edit (a new or removed module edits a POM too) resolves the classpath again,
    // while the unchanged artifact records stay reusable.
    support::set_controlled_classpath(&project, &[repository_jar(&project, "alpha")])?;
    let pom = project.join("pom.xml");
    let edited = std::fs::read_to_string(&pom)?.replace("</project>", "<!-- edit --></project>");
    std::fs::write(&pom, edited)?;
    support::settle_tree(&project)?;
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, names(&["org.t.AlphaOne"]));
    assert_eq!(persisted_counters(&cache), (0, 1, 0));
    assert_eq!(support::controlled_classpath_runs(&project), 3);
    Ok(())
}

/// A new process rebuilds every entry, runs Maven for the `runs`-th time and leaves an
/// intact database.
async fn assert_full_rebuild(server: &TestServer, project: &Path, runs: usize) -> Result<()> {
    let (found, cache) = search_in_new_process(server, project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache), (0, 0, 3), "full rebuild");
    assert_eq!(support::controlled_classpath_runs(project), runs);
    assert_eq!(integrity(&server.index_cache_database())?, "ok");
    Ok(())
}

#[tokio::test]
async fn missing_damaged_or_incompatible_caches_are_rebuilt_automatically() -> Result<()> {
    let (server, project) = persisted_project().await?;
    let database = server.index_cache_database();
    search_in_new_process(&server, &project, "One", PERSISTED).await?;

    let rebuilt = |runs| assert_full_rebuild(&server, &project, runs);

    // Absence: the whole cache directory was deleted.
    std::fs::remove_dir_all(database.parent().unwrap())?;
    rebuilt(2).await?;

    // Corruption: the database file is garbage.
    std::fs::write(&database, vec![0x5a; 16 * 1024])?;
    rebuilt(3).await?;

    // Downgrade: entries written by a newer version are not reused, and are kept for it.
    let connection = rusqlite::Connection::open(&database)?;
    connection.execute("UPDATE records SET tool_version = '99.0.0+newer'", [])?;
    drop(connection);
    rebuilt(4).await?;
    let newer: i64 = rusqlite::Connection::open(&database)?.query_row(
        "SELECT COUNT(*) FROM records WHERE tool_version = '99.0.0+newer'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        newer, 4,
        "three records and the classpath of the newer version"
    );

    // Incompatibility: a database of another format is replaced.
    rusqlite::Connection::open(&database)?
        .execute("UPDATE meta SET value = '999' WHERE name = 'format'", [])?;
    rebuilt(5).await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_processes_and_an_interrupted_write_never_expose_a_partial_cache() -> Result<()>
{
    let (server, project) = persisted_project().await?;
    let database = server.index_cache_database();

    // Two processes resolve, build and publish the same cold project at the same time.
    std::fs::write(project.join("gate"), "")?;
    let (first, _) = server.connect_with_limits(PERSISTED).await?;
    let (second, _) = server.connect_with_limits(PERSISTED).await?;
    let searches = [
        spawn_search(&first, &project).await?,
        spawn_search(&second, &project).await?,
    ];
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while support::controlled_classpath_runs(&project) < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await?;
    std::fs::remove_file(project.join("gate"))?;
    for search in searches {
        assert_eq!(search.await??["results"].as_array().unwrap().len(), 3);
    }
    first.cancel().await?;
    second.cancel().await?;
    assert_eq!(integrity(&database)?, "ok");
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache), (1, 3, 0));

    // A process killed inside its write transaction leaves only uncommitted log frames: no
    // partial entry becomes visible. The trigger keeps the transaction open after the new
    // record's metadata and payload are inserted.
    support::write_class_jar(
        &repository_jar(&project, "alpha"),
        &class_list(&["org/t/AlphaOne", "org/t/AlphaTwo"]),
    )?;
    support::settle_tree(&project)?;
    let observer = rusqlite::Connection::open(&database)?;
    observer.execute_batch(
        "CREATE VIEW endless AS
             WITH RECURSIVE steps(step) AS (SELECT 1 UNION ALL SELECT step + 1 FROM steps)
             SELECT step FROM steps;
         CREATE TRIGGER hang AFTER INSERT ON payloads
         BEGIN
             SELECT COUNT(*) FROM endless;
         END;",
    )?;
    observer.busy_timeout(std::time::Duration::ZERO)?;
    let (writer, pid) = server.connect_with_limits(PERSISTED).await?;
    let interrupted = spawn_search(&writer, &project).await?;
    assert_eq!(
        interrupted.await??["results"].as_array().unwrap().len(),
        3,
        "the answer does not wait for the write"
    );
    wait_for_write_lock(&observer).await?;
    std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()?;
    observer.busy_timeout(std::time::Duration::from_secs(5))?;
    observer.execute_batch("DROP TRIGGER hang; DROP VIEW endless;")?;
    drop(observer);

    let (found, cache) = search_in_new_process(&server, &project, "Alpha", PERSISTED).await?;
    assert_eq!(found, names(&["org.t.AlphaOne", "org.t.AlphaTwo"]));
    assert_eq!(
        persisted_counters(&cache),
        (1, 2, 1),
        "the lost record is rebuilt"
    );
    assert_eq!(integrity(&database)?, "ok");
    let (_, cache) = search_in_new_process(&server, &project, "Alpha", PERSISTED).await?;
    assert_eq!(persisted_counters(&cache), (1, 3, 0));
    Ok(())
}

/// Makes the server log the end of each cache write.
const CACHE_WRITE_LOG: (&str, &str) = ("RUST_LOG", "maven_mcp=debug");

/// Waits until the server has written the cache `writes` times.
async fn wait_for_cache_writes(stderr: &StderrLog, writes: usize) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while stderr
            .snapshot()
            .iter()
            .filter(|line| line.contains("index cache written"))
            .count()
            < writes
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the cache was not written {writes} times"))
}

#[tokio::test]
async fn the_first_answer_does_not_wait_for_the_persisted_record() -> Result<()> {
    let (server, project) = persisted_project().await?;
    let database = server.index_cache_database();
    search_in_new_process(&server, &project, "One", PERSISTED).await?;
    let writer = rusqlite::Connection::open(&database)?;
    let stored = |connection: &rusqlite::Connection| -> Result<i64> {
        Ok(connection.query_row(
            "SELECT COUNT(*) FROM records WHERE kind = 'record'",
            [],
            |row| row.get(0),
        )?)
    };
    assert_eq!(stored(&writer)?, 3);

    // The next process has every record to write again, and cannot while this one writes.
    writer.execute_batch("DELETE FROM records; BEGIN IMMEDIATE;")?;
    let logged = [PERSISTED, &[CACHE_WRITE_LOG]].concat();
    let (client, _, stderr) = server.connect_with_stderr(&logged).await?;
    let stderr = StderrLog::capture(stderr);
    assert_eq!(class_names(&client, &project, "One").await?, every_class());
    assert_eq!(
        stored(&writer)?,
        0,
        "the answer arrived before the records were written"
    );
    writer.execute_batch("COMMIT;")?;

    wait_for_cache_writes(&stderr, 1).await?;
    assert_eq!(stored(&writer)?, 3, "the records appear afterwards");
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn a_pending_write_does_not_store_a_classpath_that_maven_invalidated() -> Result<()> {
    let (server, project) = persisted_project().await?;
    search_in_new_process(&server, &project, "One", PERSISTED).await?;
    let writer = rusqlite::Connection::open(server.index_cache_database())?;
    writer.execute_batch("DELETE FROM records; BEGIN IMMEDIATE;")?;
    let logged = [PERSISTED, &[CACHE_WRITE_LOG]].concat();
    let (client, _, stderr) = server.connect_with_stderr(&logged).await?;
    let stderr = StderrLog::capture(stderr);
    assert_eq!(class_names(&client, &project, "One").await?, every_class());

    // Maven runs while the write of that build waits for the database.
    let run = call(
        &client,
        "run_maven",
        json!({ "project_path": project.display().to_string(), "arguments": ["-v"] }),
    );
    let unlock = async {
        stderr.wait_for(|line| line.contains("maven_ran")).await?;
        writer.execute_batch("COMMIT;")?;
        anyhow::Ok(())
    };
    tokio::try_join!(run, unlock)?;

    let manifests: i64 = writer.query_row(
        "SELECT COUNT(*) FROM records WHERE kind = 'classpath'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(manifests, 0, "the invalidated classpath is not stored");
    client.cancel().await?;
    Ok(())
}

/// Two projects that share one JAR of many long-named resources, every file old enough to be
/// persisted.
fn two_projects_with_a_large_index(server: &TestServer) -> Result<[PathBuf; 2]> {
    let first = server.project_path().unwrap().to_owned();
    let second = server.add_trusted_project("second")?;
    let names = (0..1_000)
        .map(|number| format!("org/t/{}/{number:06}.properties", "n".repeat(1_000)))
        .collect::<Vec<_>>();
    let content = names
        .iter()
        .map(|name| (name.as_str(), &b""[..]))
        .collect::<Vec<_>>();
    let jar = repository_jar(&first, "huge");
    support::write_jar(&jar, &content)?;
    for project in [&first, &second] {
        support::install_controlled_wrapper(project, std::slice::from_ref(&jar))?;
        support::settle_tree(project)?;
    }
    Ok([first, second])
}

async fn index_stats_of(client: &Client, project: &Path) -> Result<Value> {
    call(
        client,
        "index_stats",
        json!({ "project_path": project.display().to_string() }),
    )
    .await
}

#[tokio::test]
async fn pending_cache_writes_never_fail_a_build_for_lack_of_memory() -> Result<()> {
    let server = TestServer::start_with_project().await?;
    let [first, second] = two_projects_with_a_large_index(&server)?;
    // Creates the database.
    let (client, _) = server.connect_with_limits(PERSISTED).await?;
    index_stats_of(&client, &first).await?;
    client.cancel().await?;
    let writer = rusqlite::Connection::open(server.index_cache_database())?;
    writer.execute_batch("DELETE FROM records; BEGIN IMMEDIATE;")?;
    // Holds the claim for one index while it is built, but not beside another index.
    let limits = [
        PERSISTED,
        &[CACHE_WRITE_LOG, ("MAX_PROJECT_INDEX_BYTES", "6200000")],
    ]
    .concat();
    let (client, _, stderr) = server.connect_with_stderr(&limits).await?;
    let stderr = StderrLog::capture(stderr);
    let waited = |line: &str| line.contains("waits for pending cache writes");

    index_stats_of(&client, &first).await?;
    // The first write releases its index once encoded, although it then waits for the database.
    stderr
        .wait_for(|line| line.contains("index cache records encoded"))
        .await?;
    index_stats_of(&client, &second).await?;
    assert!(!stderr.snapshot().iter().any(|line| waited(line)));

    // The second write is queued behind it and still holds the index of the second project.
    let third = index_stats_of(&client, &first);
    let unlock = async {
        stderr.wait_for(waited).await?;
        writer.execute_batch("COMMIT;")?;
        anyhow::Ok(())
    };
    tokio::try_join!(third, unlock)?;
    client.cancel().await?;
    Ok(())
}

/// A controlled project with a JAR of many long-named resources and a tiny second JAR.
async fn huge_name_project() -> Result<(TestServer, PathBuf)> {
    let (server, project) = controlled_project().await?;
    let names = (0..500)
        .map(|number| format!("org/t/{}/{number:06}.properties", "n".repeat(1_000)))
        .collect::<Vec<_>>();
    let content = names
        .iter()
        .map(|name| (name.as_str(), &b""[..]))
        .collect::<Vec<_>>();
    let huge = repository_jar(&project, "huge");
    support::write_jar(&huge, &content)?;
    let tiny = repository_jar(&project, "tiny");
    support::write_jar(&tiny, &[("org/t/tiny.properties", b"")])?;
    support::set_controlled_classpath(&project, &[huge, tiny])?;
    Ok((server, project))
}

/// Whether a new process with `limit` bytes and `workers` index workers can build the index;
/// a failure must be the budget error.
async fn index_fits(
    server: &TestServer,
    project: &Path,
    limit: u64,
    workers: &str,
) -> Result<bool> {
    let limit = limit.to_string();
    let (client, _) = server
        .connect_with_limits(&[
            ("MAX_PROJECT_INDEX_BYTES", &limit),
            ("MAX_INDEX_WORKERS", workers),
            ("MAVEN_TIMEOUT_SECONDS", "30"),
        ])
        .await?;
    let result = client
        .call_tool(
            CallToolRequestParams::new("index_stats").with_arguments(
                json!({ "project_path": project.display().to_string() })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await;
    client.cancel().await?;
    Ok(match result {
        Ok(_) => true,
        Err(rmcp::service::ServiceError::McpError(error)) => {
            assert_eq!(
                error.code,
                rmcp::model::ErrorCode::INVALID_PARAMS,
                "{error}"
            );
            assert!(error.message.contains("MAX_PROJECT_INDEX_BYTES"), "{error}");
            false
        }
        Err(error) => return Err(error.into()),
    })
}

#[tokio::test]
async fn a_huge_name_build_fails_with_the_budget_error_whatever_the_worker_count() -> Result<()> {
    // Names this long make the claim for the huge JAR, while it is read, exceed the JAR files
    // plus the buffers of a second worker, so a budget just large enough for a serial build
    // still grants that worker.
    let (server, project) = huge_name_project().await?;

    // The claim for the huge JAR does not fit one million bytes.
    assert!(!index_fits(&server, &project, 1_000_000, "1").await?);
    let (mut too_small, mut enough) = (1_000_000_u64, 64_000_000_u64);
    assert!(index_fits(&server, &project, enough, "1").await?);
    while enough - too_small > 1_000 {
        let limit = too_small.midpoint(enough);
        if index_fits(&server, &project, limit, "1").await? {
            enough = limit;
        } else {
            too_small = limit;
        }
    }
    // Parallel workers hold more while they read, but never decide whether a project fits.
    assert!(index_fits(&server, &project, enough, "4").await?);
    Ok(())
}

/// Waits until another process holds the write lock of the database `observer` reads.
async fn wait_for_write_lock(observer: &rusqlite::Connection) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while observer.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_ok() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("no process started a write"))
}

#[tokio::test]
async fn a_concurrent_large_write_only_makes_a_reader_skip_persistence() -> Result<()> {
    let (server, project) = persisted_project().await?;
    let database = server.index_cache_database();
    search_in_new_process(&server, &project, "One", PERSISTED).await?;

    // Another process is 50 MB into a write; the reused entries are due for a use update.
    let writer = rusqlite::Connection::open(&database)?;
    writer.execute("UPDATE records SET last_used = 0", [])?;
    writer.execute_batch(
        "BEGIN IMMEDIATE;
         INSERT INTO records (id, kind, key, tool_version, bytes, last_used, created)
             VALUES (1000, 'record', '/other.jar', 'other', 52428800, 0, 0);
         INSERT INTO payloads (id, payload) VALUES (1000, zeroblob(52428800));",
    )?;

    let runtime = tempfile::tempdir()?;
    let (client, pid, stderr) = server
        .connect_with_stderr(&[
            support::PERSISTENT_INDEX_CACHE,
            ("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap()),
        ])
        .await?;
    let stderr = StderrLog::capture(stderr);
    assert_eq!(class_names(&client, &project, "One").await?, every_class());
    let cache = runtime_status(runtime.path(), pid)?["cache"].clone();
    // The background write gives up once the busy timeout has passed.
    stderr
        .wait_for(|line| line.contains("skipping persistence"))
        .await?;
    client.cancel().await?;
    let diagnostics = stderr.finish().await?.join("\n");
    writer.execute_batch("COMMIT;")?;

    assert_eq!(persisted_counters(&cache), (1, 3, 0), "nothing is rebuilt");
    assert_eq!(support::controlled_classpath_runs(&project), 1);
    assert_eq!(
        diagnostics.matches("skipping persistence").count(),
        1,
        "{diagnostics}"
    );
    assert_eq!(integrity(&database)?, "ok");
    Ok(())
}

#[tokio::test]
async fn a_classpath_that_could_not_be_forgotten_is_not_reused() -> Result<()> {
    let (server, project) = persisted_project().await?;
    let database = server.index_cache_database();
    search_in_new_process(&server, &project, "One", PERSISTED).await?;
    let project_path = project.display().to_string();
    let manifest_id = || -> Result<i64> {
        Ok(rusqlite::Connection::open(&database)?.query_row(
            "SELECT id FROM records WHERE kind = 'classpath'",
            [],
            |row| row.get(0),
        )?)
    };

    for (tool, arguments) in [
        (
            "refresh_maven_project",
            json!({ "project_path": project_path }),
        ),
        (
            "run_maven",
            json!({ "project_path": project_path, "arguments": ["-v"] }),
        ),
    ] {
        let logged = [PERSISTED, &[CACHE_WRITE_LOG]].concat();
        let (client, _, stderr) = server.connect_with_stderr(&logged).await?;
        let stderr = StderrLog::capture(stderr);
        let runs = support::controlled_classpath_runs(&project);
        assert_eq!(class_names(&client, &project, "One").await?, every_class());
        assert_eq!(support::controlled_classpath_runs(&project), runs);
        wait_for_cache_writes(&stderr, 1).await?;
        let stored = manifest_id()?;

        // Another process is writing, so the stored classpath cannot be deleted.
        let writer = rusqlite::Connection::open(&database)?;
        writer.execute_batch("BEGIN IMMEDIATE;")?;
        call(&client, tool, arguments).await?;
        if tool == "refresh_maven_project" {
            assert_eq!(support::controlled_classpath_runs(&project), runs + 1);
        }
        writer.execute_batch("COMMIT;")?;

        assert_eq!(class_names(&client, &project, "One").await?, every_class());
        assert_eq!(
            support::controlled_classpath_runs(&project),
            runs + 1,
            "{tool} resolves the classpath through Maven"
        );
        if tool == "run_maven" {
            wait_for_cache_writes(&stderr, 2).await?;
            assert_ne!(
                manifest_id()?,
                stored,
                "the next build replaces the manifest it could not delete"
            );
        }
        client.cancel().await?;
        let diagnostics = stderr.finish().await?.join("\n");
        assert_eq!(
            diagnostics.matches("skipping persistence").count(),
            1,
            "{diagnostics}"
        );
    }
    assert_eq!(integrity(&database)?, "ok");
    Ok(())
}

#[tokio::test]
async fn the_persisted_cache_is_size_bounded_and_forgotten_by_maven_runs_and_refreshes()
-> Result<()> {
    let (server, project) = persisted_project().await?;
    let database = server.index_cache_database();
    let stored_bytes = || -> Result<i64> {
        Ok(rusqlite::Connection::open(&database)?.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM records",
            [],
            |row| row.get(0),
        )?)
    };

    // A budget below one entry keeps nothing, and searches stay correct.
    let tiny = [PERSISTED, &[("MAX_INDEX_CACHE_BYTES", "1")]].concat();
    for runs in 1..=2 {
        let (found, cache) = search_in_new_process(&server, &project, "One", &tiny).await?;
        assert_eq!(found, every_class());
        assert_eq!(persisted_counters(&cache), (0, 0, 3));
        assert_eq!(support::controlled_classpath_runs(&project), runs);
        assert_eq!(stored_bytes()?, 0);
    }

    // run_maven makes every process resolve the classpath again; records stay reusable.
    search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert!(stored_bytes()? > 0);
    let (client, _) = server.connect_with_limits(PERSISTED).await?;
    call(
        &client,
        "run_maven",
        json!({ "project_path": project.display().to_string(), "arguments": ["-v"] }),
    )
    .await?;
    client.cancel().await?;
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache), (0, 3, 0));
    assert_eq!(support::controlled_classpath_runs(&project), 4);

    // An explicit refresh re-reads every archive and replaces the stored records.
    let runtime = tempfile::tempdir()?;
    let limits = [
        PERSISTED,
        &[("MAVEN_MCP_RUNTIME_DIR", runtime.path().to_str().unwrap())],
    ]
    .concat();
    let (client, pid) = server.connect_with_limits(&limits).await?;
    assert_refreshed(
        &call(
            &client,
            "refresh_maven_project",
            json!({ "project_path": project.display().to_string() }),
        )
        .await?,
    );
    let cache = runtime_status(runtime.path(), pid)?["cache"].clone();
    assert_eq!(persisted_counters(&cache), (0, 0, 3));
    assert_eq!(support::controlled_classpath_runs(&project), 5);
    assert_eq!(class_names(&client, &project, "One").await?, every_class());
    client.cancel().await?;
    let (_, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(persisted_counters(&cache), (1, 3, 0));
    Ok(())
}

/// Lets the Maven child receive the `CLASSPATH_VARIANT` the controlled wrapper reads.
const PASS_CLASSPATH_VARIANT: (&str, &str) =
    ("MAVEN_CHILD_ENVIRONMENT_ALLOWLIST", "CLASSPATH_VARIANT");

/// [`persisted_project`] whose Maven configuration references the `CLASSPATH_VARIANT` the
/// controlled wrapper reads, so the variable takes part in the classpath identity.
async fn persisted_project_reading_the_classpath_variant() -> Result<(TestServer, PathBuf)> {
    let (server, project) = persisted_project().await?;
    std::fs::create_dir_all(project.join(".mvn"))?;
    std::fs::write(
        project.join(".mvn/maven.config"),
        "-Dclasspath.variant=${env.CLASSPATH_VARIANT}\n",
    )?;
    support::settle_tree(&project)?;
    Ok((server, project))
}

#[tokio::test]
async fn a_restarted_host_with_new_session_variables_reuses_the_persisted_classpath() -> Result<()>
{
    let (server, project) = persisted_project().await?;
    let first_session = [
        PERSISTED,
        &[
            ("CLAUDE_CODE_SESSION_ID", "session-1"),
            ("SSH_AUTH_SOCK", "/tmp/ssh-1/agent"),
            ("VSCODE_IPC_HOOK", "/run/user/1000/vscode-1.sock"),
        ],
    ]
    .concat();
    let second_session = [
        PERSISTED,
        &[
            ("CLAUDE_CODE_SESSION_ID", "session-2"),
            ("SSH_AUTH_SOCK", "/tmp/ssh-2/agent"),
            ("VSCODE_IPC_HOOK", "/run/user/1000/vscode-2.sock"),
        ],
    ]
    .concat();
    search_in_new_process(&server, &project, "One", &first_session).await?;

    let (found, cache) = search_in_new_process(&server, &project, "One", &second_session).await?;

    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache).0, 1, "a classpath cache hit");
    assert_eq!(support::controlled_classpath_runs(&project), 1);
    Ok(())
}

#[tokio::test]
async fn a_changed_inherited_environment_or_maven_installation_resolves_the_classpath_again()
-> Result<()> {
    let (server, project) = persisted_project_reading_the_classpath_variant().await?;
    let classes = project.join("target/classes");
    let alpha_only = [repository_jar(&project, "alpha"), classes];
    let reactor_and_alpha = names(&["org.example.ReactorOne", "org.t.AlphaOne"]);
    search_in_new_process(&server, &project, "One", PERSISTED).await?;

    // A variable the build reads (here: the classpath the wrapper prints, referenced through
    // `${env.CLASSPATH_VARIANT}`) selects another dependency set; the stored classpath of the
    // old environment is not served.
    let alpha_line = alpha_only
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    std::fs::write(project.join("classpath-alpha.txt"), alpha_line)?;
    support::settle_tree(&project)?;
    let alpha_environment = [
        PERSISTED,
        &[("CLASSPATH_VARIANT", "alpha"), PASS_CLASSPATH_VARIANT],
    ]
    .concat();
    let (found, cache) =
        search_in_new_process(&server, &project, "One", &alpha_environment).await?;
    assert_eq!(found, reactor_and_alpha);
    assert_eq!(persisted_counters(&cache).0, 0, "no stored classpath");
    assert_eq!(support::controlled_classpath_runs(&project), 2);
    // The first environment still has its own valid classpath.
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache).0, 1);
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    // The global settings of a system Maven installation are resolution inputs too.
    let installation = tempfile::tempdir()?;
    let maven = installation.path().join("bin/mvn");
    std::fs::create_dir_all(maven.parent().unwrap())?;
    std::fs::copy(project.join("mvnw"), &maven)?;
    std::fs::remove_file(project.join("mvnw"))?;
    let settings = installation.path().join("conf/settings.xml");
    std::fs::create_dir_all(settings.parent().unwrap())?;
    std::fs::write(&settings, "<settings/>")?;
    support::settle_tree(installation.path())?;
    let system_maven = [PERSISTED, &[("MAVEN_EXECUTABLE", maven.to_str().unwrap())]].concat();
    search_in_new_process(&server, &project, "One", &system_maven).await?;
    let (_, cache) = search_in_new_process(&server, &project, "One", &system_maven).await?;
    assert_eq!(persisted_counters(&cache).0, 1, "an unchanged installation");
    assert_eq!(support::controlled_classpath_runs(&project), 3);

    std::fs::write(&settings, "<settings><offline>true</offline></settings>")?;
    support::settle_tree(installation.path())?;
    support::set_controlled_classpath(&project, &alpha_only)?;
    support::settle_tree(&project)?;
    let (found, cache) = search_in_new_process(&server, &project, "One", &system_maven).await?;
    assert_eq!(found, reactor_and_alpha, "no stale match");
    assert_eq!(persisted_counters(&cache).0, 0);
    assert_eq!(support::controlled_classpath_runs(&project), 4);
    Ok(())
}

#[tokio::test]
async fn edited_or_deleted_external_parents_and_imported_boms_resolve_the_classpath_again()
-> Result<()> {
    let (server, project) = persisted_project().await?;
    let classes = project.join("target/classes");
    let repository = project.join("execution-repository/org/t");
    let parent = repository.join("corp-parent/1/corp-parent-1.pom");
    let bom = repository.join("corp-bom/3/corp-bom-3.pom");
    for (pom, artifact) in [(&parent, "corp-parent"), (&bom, "corp-bom")] {
        std::fs::create_dir_all(pom.parent().unwrap())?;
        std::fs::write(
            pom,
            format!(
                "<project><groupId>org.t</groupId><artifactId>{artifact}</artifactId></project>"
            ),
        )?;
    }
    std::fs::write(
        project.join("pom.xml"),
        "<project><modelVersion>4.0.0</modelVersion>\
         <parent><groupId>org.t</groupId><artifactId>corp-parent</artifactId><version>1</version><relativePath/></parent>\
         <artifactId>fixture-project</artifactId><version>1.0</version>\
         <dependencyManagement><dependencies><dependency><groupId>org.t</groupId>\
         <artifactId>corp-bom</artifactId><version>${bom.version}</version><type>pom</type>\
         <scope>import</scope></dependency></dependencies></dependencyManagement></project>",
    )?;
    support::settle_tree(&project)?;
    search_in_new_process(&server, &project, "One", PERSISTED).await?;
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(
        persisted_counters(&cache).0,
        1,
        "parents and BOMs are reusable"
    );
    assert_eq!(support::controlled_classpath_runs(&project), 1);

    // An edited parent outside the reactor makes Maven decide again.
    std::fs::write(
        &parent,
        std::fs::read_to_string(&parent)?.replace("</project>", "<!-- edit --></project>"),
    )?;
    support::set_controlled_classpath(
        &project,
        &[repository_jar(&project, "alpha"), classes.clone()],
    )?;
    support::settle_tree(&project)?;
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, names(&["org.example.ReactorOne", "org.t.AlphaOne"]));
    assert_eq!(persisted_counters(&cache).0, 0);
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    // So does a deleted imported BOM, whose version only Maven decides.
    std::fs::remove_file(&bom)?;
    support::set_controlled_classpath(
        &project,
        &[
            repository_jar(&project, "alpha"),
            repository_jar(&project, "beta"),
            classes,
        ],
    )?;
    support::settle_tree(&project)?;
    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(found, every_class());
    assert_eq!(persisted_counters(&cache).0, 0);
    assert_eq!(support::controlled_classpath_runs(&project), 3);
    Ok(())
}

#[tokio::test]
async fn a_variable_only_a_parent_outside_the_reactor_references_resolves_the_classpath_again()
-> Result<()> {
    let (server, project) = persisted_project().await?;
    let parent = project.join("execution-repository/org/t/corp-parent/1/corp-parent-1.pom");
    std::fs::create_dir_all(parent.parent().unwrap())?;
    std::fs::write(
        &parent,
        "<project><groupId>org.t</groupId><artifactId>corp-parent</artifactId>\
         <properties><classpath.variant>${env.CLASSPATH_VARIANT}</classpath.variant>\
         </properties></project>",
    )?;
    std::fs::write(
        project.join("pom.xml"),
        "<project><modelVersion>4.0.0</modelVersion>\
         <parent><groupId>org.t</groupId><artifactId>corp-parent</artifactId><version>1</version><relativePath/></parent>\
         <artifactId>fixture-project</artifactId><version>1.0</version></project>",
    )?;
    let alpha_only = [
        repository_jar(&project, "alpha"),
        project.join("target/classes"),
    ];
    let alpha_line = alpha_only
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    std::fs::write(project.join("classpath-alpha.txt"), alpha_line)?;
    support::settle_tree(&project)?;
    let alpha_environment = [
        PERSISTED,
        &[("CLASSPATH_VARIANT", "alpha"), PASS_CLASSPATH_VARIANT],
    ]
    .concat();
    search_in_new_process(&server, &project, "One", PERSISTED).await?;

    // Only the repository parent reads the variable, so it is not part of the context key,
    // but the stored classpath records it and is not served after it changed.
    let (found, cache) =
        search_in_new_process(&server, &project, "One", &alpha_environment).await?;
    assert_eq!(found, names(&["org.example.ReactorOne", "org.t.AlphaOne"]));
    assert_eq!(persisted_counters(&cache).0, 0, "no stale classpath");
    assert_eq!(support::controlled_classpath_runs(&project), 2);

    let session = [
        PERSISTED,
        &[
            ("CLASSPATH_VARIANT", "alpha"),
            PASS_CLASSPATH_VARIANT,
            ("CLAUDE_CODE_SESSION_ID", "another-session"),
        ],
    ]
    .concat();
    let (found, cache) = search_in_new_process(&server, &project, "One", &session).await?;
    assert_eq!(found, names(&["org.example.ReactorOne", "org.t.AlphaOne"]));
    assert_eq!(
        persisted_counters(&cache).0,
        1,
        "an unchanged variable is reused"
    );
    assert_eq!(support::controlled_classpath_runs(&project), 2);
    Ok(())
}

#[tokio::test]
async fn a_resolution_input_changed_after_maven_read_it_is_never_persisted() -> Result<()> {
    let (server, project) = persisted_project().await?;
    let beta_pom = project.join("execution-repository/org/t/beta/1.0/beta-1.0.pom");

    // Maven has read its inputs and holds the old classpath; then the POM of a classpath
    // artifact changes and stays unchanged for longer than the settling age, through the
    // rest of the resolution and the index build.
    std::fs::write(project.join("gate"), "")?;
    let (client, _) = server.connect_with_limits(PERSISTED).await?;
    let search = spawn_search(&client, &project).await?;
    wait_for_file(&project.join("classpath-started")).await?;
    std::fs::write(
        &beta_pom,
        "<project><artifactId>beta</artifactId></project>",
    )?;
    support::set_controlled_classpath(
        &project,
        &[
            repository_jar(&project, "alpha"),
            project.join("target/classes"),
        ],
    )?;
    tokio::time::sleep(maven_mcp::index::SETTLED_AGE + std::time::Duration::from_millis(200)).await;
    std::fs::remove_file(project.join("gate"))?;
    assert_eq!(search.await??["results"].as_array().unwrap().len(), 3);
    client.cancel().await?;

    let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
    assert_eq!(
        found,
        names(&["org.example.ReactorOne", "org.t.AlphaOne"]),
        "no stale match"
    );
    assert_eq!(persisted_counters(&cache).0, 0, "nothing stale was stored");
    assert_eq!(support::controlled_classpath_runs(&project), 2);
    Ok(())
}

#[tokio::test]
async fn concurrent_processes_recover_one_damaged_or_incompatible_cache_once() -> Result<()> {
    const PROCESSES: usize = 4;
    let (server, project) = persisted_project().await?;
    let database = server.index_cache_database();
    search_in_new_process(&server, &project, "One", PERSISTED).await?;

    for damage in ["garbage", "incompatible"] {
        match damage {
            "garbage" => std::fs::write(&database, vec![0x5a; 16 * 1024])?,
            _ => {
                rusqlite::Connection::open(&database)?
                    .execute("UPDATE meta SET value = '999' WHERE name = 'format'", [])?;
            }
        }
        // Every process diagnoses the same damage before any of them rebuilds.
        std::fs::write(project.join("gate"), "")?;
        let runs = support::controlled_classpath_runs(&project);
        let mut clients = Vec::new();
        let mut searches = Vec::new();
        for _ in 0..PROCESSES {
            let (client, _) = server.connect_with_limits(PERSISTED).await?;
            searches.push(spawn_search(&client, &project).await?);
            clients.push(client);
        }
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while support::controlled_classpath_runs(&project) < runs + PROCESSES {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;
        std::fs::remove_file(project.join("gate"))?;
        for search in searches {
            assert_eq!(search.await??["results"].as_array().unwrap().len(), 3);
        }
        for client in clients {
            client.cancel().await?;
        }
        assert_eq!(integrity(&database)?, "ok", "{damage}");
        let (found, cache) = search_in_new_process(&server, &project, "One", PERSISTED).await?;
        assert_eq!(found, every_class());
        assert_eq!(
            persisted_counters(&cache),
            (1, 3, 0),
            "{damage}: stored once, intact"
        );
    }
    Ok(())
}
