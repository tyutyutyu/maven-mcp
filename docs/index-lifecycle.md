# Index lifecycle and caches

## Index lifecycle

The project index goes through these stages. The sections that follow describe
each check in detail.

1. **Server startup.** The MCP host starts the process. Startup reads only the
   environment configuration. It does not scan `~/.m2/repository`, select a
   project, or start Maven. `initialize` and `tools/list` answer right away.
   Tools that need no index never build one: `inspect_maven_project`,
   `get_artifact_pom`, `diagnose_artifact`, `compare_artifact_api`, the JaCoCo
   tools, and the Maven execution and diagnostic tools. The Maven tools start
   Maven only for their own request.
2. **First index-dependent request of a project.** The index-dependent tools are
   `index_stats`, every `search_*` tool, `list_jar_classes`,
   `list_artifact_versions`, `get_class_source`, `get_jar_entry`,
   `get_declaration_source`, `get_declaration_doc`, `describe_class` and `refresh_maven_project`. The
   first such request for a canonical `project_path` reads the reactor model and
   resolves the project's classpath. If the
   [persistent index cache](#persistent-index-cache) holds a valid classpath for
   the project, that classpath is reused. Otherwise Maven runs
   `dependency:build-classpath`, and, only when a reactor sibling cannot be
   resolved, [once more behind `test-compile`](tool-behavior.md#unbuilt-sibling-modules).
   Then the index is built from the classpath
   entries, reusing every valid stored record, and is kept in memory for that
   project. Concurrent first requests share one build.
3. **Later requests in the same process.** Every request checks the stamps listed
   in [Project index cache](#project-index-cache). While they are unchanged, the
   in-memory index is reused without starting Maven. The memory limits can also
   evict an index. The next request then rebuilds it like a first request.
4. **A new process.** Restarting the host session or its MCP server, a crash, or
   an upgrade all start with empty in-memory caches. The first request of each
   project starts again at step 2. The persistent cache can only shorten that
   step, and only when all of its checks pass.

How a change reaches the index:

| Change | Detected | Effect |
| --- | --- | --- |
| Root or module `pom.xml` edited, added or removed | automatically, on the next request | The reactor model is read again and the index is dropped. The classpath is resolved through Maven again, because the stored classpath is keyed by the same POM stamps. |
| Maven Wrapper (`mvnw`, `.mvn/wrapper/maven-wrapper.properties`), Maven executable, `.mvn/maven.config`, `.mvn/jvm.config`, `.mvn/extensions.xml` | automatically, on the next request | Same as a POM change. The runner, including the wrapper or `mvn` selection, is rediscovered. |
| A classpath JAR or its `-sources.jar` modified, or a `.class` file below a classpath class directory edited, added or removed | automatically, on the next request | The index is dropped and rebuilt. With the persistent cache, a still-valid stored classpath is reused, so Maven does not run, and only the changed entry is read again. Without the persistent cache, Maven resolves the classpath again. |
| The class directory of an [unbuilt module](tool-behavior.md#unbuilt-sibling-modules) created | automatically, on the next request | The index is dropped and rebuilt, and Maven resolves the classpath again. |
| A classpath JAR deleted | automatically, on the next request | The index is dropped, and the stored classpath is not reused, so Maven resolves the classpath again. |
| `run_maven`, `run_maven_lifecycle` or `run_maven_test` finished | always | The model is read again, the index is dropped, and the project's stored classpath is forgotten. |
| A parent POM outside the project, `settings.xml`, `toolchains.xml`, a Maven installation's `conf`, an imported BOM, or a dependency re-resolved outside this server (for example a new SNAPSHOT) | not by the in-memory cache | Call `refresh_maven_project` (see [Explicit refresh](#explicit-refresh)). After a restart, the persistent cache checks most of these inputs before it reuses a classpath. Only the explicit refresh covers every case. |
| Environment variables, `--jenv`, or the binary itself (an upgrade) | at process start only | Restart the host session or its MCP server. Configuration is read once, at startup. |

### Changes while an index is built

A finished build is compared with the stamps taken before it. Two classes of
change are handled differently. Each has its own limit of discarded builds per
request, and the server waits 500 ms after a discarded build before it starts the next one.

- **The project model or a classpath archive** changed: a POM or Maven
  configuration file, a JAR or sources JAR (also one that a reactor module
  built), or a Maven run or refresh that invalidated the project. The build is
  discarded and its index is never published. After four such builds the request
  fails with `the project changed repeatedly while its index was being built;
  retry the request`.
- **Only reactor class directories** changed, for example `target/classes` while
  an IDE such as IntelliJ IDEA or Eclipse JDT compiles as you type. A request
  has at most one such build discarded. When the next build it waits for, also
  one that another request started, sees a change too, its index is published and
  marked: `index_stats` reports `stale_reactor_outputs: true`, as do the
  statistics of `refresh_maven_project` and `maven-mcp stats --json`.

While `stale_reactor_outputs` is `true`, results for reactor class directories
may be outdated or incomplete, so an empty result does not prove that a reactor
class is absent. Results from classpath JARs are not affected. The next
index-dependent request builds the index again, and the field is `false` once a
build sees no change. With the persistent cache, unchanged JARs are restored from
their stored records; without it, every rebuild reads the whole classpath again
and runs Maven.

Two workflows follow from this:

- **Refresh.** `refresh_maven_project` brings one project up to date in a
  running server. It is a regular MCP tool call, so agents and scripts can
  automate it. Other projects are not affected.
- **Restart.** Restart the MCP server after a configuration change, an upgrade or
  a rollback. To make every restart cold, disable the persistent cache with
  `MAVEN_MCP_INDEX_CACHE=false` or delete its directory.

No file watcher or background refresh runs. Every check happens inside a request.

## Project index cache

The runner (reactor model) and the index of one project share a validity check
on every request. A cached index is reused while the root and module POMs
(including the absence of a `missing` module POM), the
Maven executable and Maven Wrapper files (`mvnw`,
`.mvn/wrapper/maven-wrapper.properties`), `.mvn/maven.config`, `.mvn/jvm.config`,
`.mvn/extensions.xml` and every classpath JAR (and its `-sources.jar`) keep their
size and modification time; a classpath class directory is checked file by file,
so editing, adding or removing a nested `.class` file also counts. Any difference re-reads the reactor model — for
example a module added to the POM shows up in `inspect_maven_project` — and drops
the index, which is rebuilt on demand. `run_maven`, `run_maven_lifecycle` and
`run_maven_test` always re-read the model and drop the index afterwards, because Maven may have
changed POMs, dependencies or reactor outputs. Parent POMs outside the project and
the contents of the local repository beyond the classpath JARs are not watched by
the in-process cache; use `refresh_maven_project` after changing them. The
[persistent index cache](#persistent-index-cache) adds its own, stricter checks
before a new process reuses a stored classpath.

## Persistent index cache

Every new STDIO process would otherwise pay the full cold cost of its first
project search: resolving the classpath through Maven and reading every JAR. The
server therefore keeps a versioned, user-private **on-disk index cache** of derived
data that all its processes share. It is not a startup scan: nothing is read
before the first index-dependent request of a project, and only that project's
classpath entries are looked up. The local Maven repository stays the
authoritative source and is only read, never written.

The cache is written in the background after a build was published, so neither
the request that built the index nor one that waited for it waits for the disk.
The writes of one process run one at a time, in publication order, and do not
take a `MAX_HEAVY_JOBS` slot. The compressed data that a write holds counts
against `MAX_PROJECT_INDEX_BYTES` until it is written; it evicts nothing, so an
entry that does not fit into the free budget is not stored. A pending write also
keeps its index until it has encoded it; a build that finds the budget exhausted
while writes are pending waits for them and tries once more. A tool that runs
Maven answers, and `refresh_maven_project` rebuilds, only after the pending
writes have ended, so none of them can store an invalidated classpath
afterwards. When the host closes the connection or stops the server, it waits
for them for at most two seconds and drops what is left, which only costs reuse.

The cache holds two kinds of entries, each keyed by the writing `maven-mcp`
version:

- one **record** per indexed JAR, sources JAR or reactor class directory, keyed by
  its canonical path. A record is reused only while the file's size and
  nanosecond modification time (for a class directory: of the directory and
  every entry below it), its Maven coordinate and the result-shaping limits
  (`MAX_SOURCE_BYTES`, `MAX_JAR_ENTRIES`, `MAX_XML_BYTES`) are unchanged. Reused
  records are still charged against `MAX_INDEX_ENTRIES`,
  `MAX_INDEX_NAME_BYTES`, `MAX_JAR_INFLATED_BYTES` and
  `MAX_INDEX_INFLATED_BYTES`, so a limit fails the same way as for a fresh read.
- one **classpath** per project context, keyed by the canonical project root,
  the classpath scope, `MAVEN_EXECUTABLE`, `MAVEN_EXECUTION_REPO_PATH`,
  `MAVEN_EXECUTION_NETWORK`, the Java selection (inherited or `--jenv` with its
  root) and a digest of the variables of the Maven child that Maven can read
  (only the digest is stored; see [Environment in the classpath key](#environment-in-the-classpath-key)).
  It is reused instead of running Maven only
  while the project fingerprint (see [Project index cache](#project-index-cache))
  is identical, every resolution input is unchanged, and every classpath entry
  still exists. The resolution inputs are `~/.m2/settings.xml`,
  `~/.m2/toolchains.xml`, `~/.m2/extensions.xml`, `~/.mavenrc`, `/etc/mavenrc`,
  the Maven installation's `conf` and `lib/ext` directories (of `MAVEN_EXECUTABLE`,
  or of every Maven Wrapper distribution below
  `${MAVEN_USER_HOME:-~/.m2}/wrapper/dists`), the jenv version files
  (`$JENV_ROOT/version` and `.java-version` in the project and its ancestors),
  the POM beside every repository artifact on the classpath, and — followed
  transitively from the reactor POMs and those artifact POMs — every parent POM
  (a reactor POM's `relativePath` and the repository copy) and every BOM imported
  through `dependencyManagement`, including the imports of every profile. A
  parent or import whose version Maven decides (a property, a range, a SNAPSHOT)
  stamps every version of that artifact in the repository. When a parent or
  import cannot be identified (a groupId or artifactId that needs other
  properties, an unparsable POM, no known repository), the classpath is not
  stored and every process resolves it through Maven.

### Environment in the classpath key

MCP hosts start the server with per-session variables (for example
`CLAUDE_CODE_SESSION_ID`, `CLAUDE_PID`, `VSCODE_IPC_HOOK`, `SSH_AUTH_SOCK` or
`PWD`). They do not change what Maven resolves, so they are not part of the key
and a restarted host reuses the stored classpath. Only variables that the
[Maven child receives](project-execution.md#maven-child-environment) can take part. Of those, these
classes do, by name and value, together with the list of names that are set:

- Maven launcher and Java: `HOME`, `PATH`, `JAVA_HOME`, `JAVA_TOOL_OPTIONS`,
  `JDK_JAVA_OPTIONS`, `M2_HOME`, and every `MAVEN_*` variable (`MAVEN_OPTS`,
  `MAVEN_ARGS`, `MAVEN_CONFIG`, `MAVEN_USER_HOME`, `MAVEN_HOME`,
  `MAVEN_PROJECTBASEDIR`, `MAVEN_SKIP_RC`, ...);
- Maven Wrapper and jenv: every `MVNW_*` and `JENV_*` variable (`JENV_ROOT`,
  `JENV_VERSION`, ...);
- proxies: every variable ending in `_PROXY` or `_proxy` (`HTTP_PROXY`,
  `https_proxy`, `NO_PROXY`, ...);
- referenced variables: every `NAME` used as `${env.NAME}` (or as an `env.NAME`
  profile activation property) in the reactor POMs, `.mvn/maven.config`,
  `.mvn/jvm.config`, `~/.m2/settings.xml`, `~/.m2/toolchains.xml` and the Maven
  installation's `conf/settings.xml` and `conf/toolchains.xml`, and every shell
  variable (`$NAME`, `${NAME}`) in `/etc/mavenrc`, `~/.mavenrc` and
  `.mvn/jvm.config`. XML character and predefined entity references are decoded
  first, as Maven's XML parser does (`${env.A&#95;B}` reads `A_B`).

The server's own settings (`MAX_*` limits, `MAVEN_TIMEOUT_SECONDS`,
`MAVEN_ALLOW_ARBITRARY_EXECUTION`, `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST`,
`MAVEN_MCP_*`, `RUST_LOG`) never take part; no Maven child receives them. When one of the scanned files exists but cannot be read (or exceeds
16 MiB) or uses an XML entity declared in a DTD, the references are unknown and
every other variable of the Maven child takes part, so an unseen reference never reuses a
stale classpath.

The parent POMs (local `relativePath` parents outside the reactor and repository
parents), imported BOMs and dependency POMs are known only after Maven resolved
the classpath, so their `${env.NAME}` references are not part of the key.
Instead, the stored classpath records the names those POMs reference and a
digest of their values, and it is reused only while every recorded variable is
unchanged; a changed, added or removed one resolves the classpath through Maven
again. A variable that only a plugin or another script reads is not detected:
after changing it, call `refresh_maven_project`. Because the key depends on the
environment, `run_maven`, `run_maven_lifecycle`, `run_maven_test` and
`refresh_maven_project` forget every stored classpath of the project, whatever environment it was resolved with.

So a new or edited POM, parent or imported BOM, a deleted classpath artifact, a
changed setting or Maven-relevant environment variable resolves the classpath
through Maven again, and a modified JAR or reactor output re-reads only that entry; every other
valid record is reused. The resolution inputs are stamped as Maven returns the
classpath and must all have been at least two seconds old when Maven started, and
they must still carry those stamps when the classpath is stored; otherwise the
classpath is used but not stored, because Maven may have read an older version of
a file that changed during the run or the index build. Likewise, files modified
less than two seconds before a build are indexed but not persisted, because a
coarse filesystem clock could hide a second change with the same stamp.
`run_maven`, `run_maven_lifecycle` and `run_maven_test` also forget the project's
stored classpaths (records stay valid by their stamps), and `refresh_maven_project` additionally
re-reads every archive of the project and replaces its stored records.

Location and lifecycle:

- Directory: `MAVEN_MCP_CACHE_DIR` when set (must be absolute), otherwise
  `$XDG_CACHE_HOME/maven-mcp/index` or `~/.cache/maven-mcp/index`. The directory
  is made `0700` and the SQLite database `index-v11.sqlite3` is `0600`; it contains
  local paths, class and entry names and the names (never the values) of the
  variables the model POMs reference, never source content. The file name carries
  the cache format, so an older or newer binary with another format never reads it.
- File system: the database uses SQLite's write-ahead log, so
  `index-v11.sqlite3-wal` and `-shm` files can appear beside it. Keep the directory
  on a local file system; network file systems whose locking or shared memory is
  unreliable are not supported.
- Disable with `MAVEN_MCP_INDEX_CACHE=false`; every process then starts cold, as
  before. With no known location (neither variable nor `HOME`) the cache is off.
- Size: `MAX_INDEX_CACHE_BYTES` (default 1 GiB) bounds the stored entry bytes;
  after each write the least recently used entries are evicted. A budget smaller
  than an entry keeps nothing and only costs the cache's benefit. The use of an
  entry is recorded at most once per hour, so a warm start of an unchanged project
  writes little or nothing. The data of evicted or forgotten entries is freed in
  small steps after the write, and by a later write when the database is busy. The
  database file gives freed space back gradually, at most 1024 pages (4 MiB) per
  write, so it can stay larger than the stored entries for a while.
- Sharing: processes do not block each other's reads. When another process keeps
  the database busy for more than 5 seconds, or holds its lock file for more than
  10 seconds, the request leaves the cache alone: it logs one warning ending in
  `skipping persistence` (`error_kind` `sqlite_busy` or `cache_lock_timeout`),
  builds what it could not read from the archives or through Maven, and stores
  nothing. When a `refresh_maven_project` or a Maven run cannot delete the
  project's stored classpaths, that server process does not reuse them: its next
  build asks Maven, and it deletes them before it writes to the cache again. Other
  processes can reuse them until then.
- Deletion: the cache is derived data. Delete the directory at any time, also
  while servers run; the next build recreates it.
- Integrity: each build's entries are written in one SQLite transaction, so a
  crashed or killed process, or two processes building the same project at once,
  never expose a partial entry. Every payload is a zlib stream whose checksum is
  verified on read; a record's stream follows a 16-byte header. A missing, unreadable, corrupt or incompatible database is
  deleted and rebuilt automatically, and a damaged or mismatching entry is a miss
  that is rebuilt; none of these is ever served as a result. Rebuilding a damaged
  database is serialized between processes by an exclusive lock on the private
  `index-v11.sqlite3.lock` file, which counts the rebuilds: a process deletes the
  database only when no other process rebuilt it since its own diagnosis, and
  creates the new schema before releasing the lock, so concurrent recoveries never
  delete each other's new database or its journal. A failed cache write only loses
  the cached copy: the search still answers from the index it built.

`maven-mcp stats` reports per process how many builds reused a stored classpath
(`persisted_classpath_hits`) and how many records were reused or read from their
archives (`persisted_record_hits`, `persisted_record_misses`).

## Explicit refresh

`refresh_maven_project` (input: `project_path` only) is the manual counterpart of
the automatic invalidation above, for changes the stamps cannot see (a parent POM
outside the project, `settings.xml`, a dependency re-resolved by another tool).
It requires the same trusted canonical `project_path` as every other project
operation and then, for that project only:

1. drops the cached model and index and abandons a running index build, so a build
   that started earlier can never publish (the project gets a new generation);
2. re-discovers the runner (POMs, reactor modules, Maven Wrapper or `mvn`
   selection, `.mvn` configuration);
3. rebuilds the index from every archive, without reusing persisted records,
   and replaces the project's entries in the
   [persistent index cache](#persistent-index-cache). This **starts Maven**
   (`dependency:build-classpath`) through the shared execution permit, so it waits behind a running Maven
   process like any cold request and uses the same Java selection, timeout and
   output limits. It never touches any other project's cached state.

The refresh itself never deletes, purges or rewrites local Maven repository
content. Its classpath goal follows the same network policy as a cold request:
by default it runs `--offline` and only reads artifacts already in the
repository; with `MAVEN_EXECUTION_NETWORK=true` Maven may download missing
artifacts into the configured repository (`MAVEN_EXECUTION_REPO_PATH` or
`$HOME/.m2/repository`), exactly as any cold request would.

An MCP client starts a refresh with a regular `tools/call` request. Replace
the `project_path` with the absolute root of a project inside
`MAVEN_TRUSTED_PROJECT_DIRECTORIES`:

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "tools/call",
  "params": {
    "name": "refresh_maven_project",
    "arguments": { "project_path": "/home/me/projects/my-service" }
  }
}
```

The call returns only after the new index exists. Its `structuredContent` holds
the outcome flags and the statistics of the rebuilt index; the counts depend on
the project:

```json
{
  "status": "refreshed",
  "invalidated": true,
  "model_reloaded": true,
  "index_rebuilt": true,
  "index": {
    "jar_count": 42,
    "source_jar_count": 17,
    "class_count": 18250,
    "unique_class_count": 18113,
    "artifact_count": 42,
    "skipped_classes": 0,
    "skipped_oversized_classes": 0,
    "duplicate_entries": 0,
    "unaddressable_entries": 0,
    "stale_reactor_outputs": false
  }
}
```

`tests/mcp_project_cache.rs` runs this example against the real server binary,
so the request and the response fields stay accurate. Failures come in two kinds:

- A `project_path` that fails validation (relative, missing, not a Maven project,
  or outside `MAVEN_TRUSTED_PROJECT_DIRECTORIES`) is a plain MCP error raised
  before anything is invalidated; no cache state changes.
- Any failure after the invalidation (a Maven or classpath failure, an
  unindexable classpath entry, a project that keeps changing) is an MCP error
  whose message starts with "the project cache was invalidated but the refresh
  did not complete"; the project then stays invalidated and the next request
  retries, so an invalidation is never reported as a refresh.

Concurrent cold requests for one project share a single Maven classpath run and
index build and receive the same result or the same error; after a failure the
next request retries. If the project is invalidated, or its files change, while a
build is running, that build is discarded and the request is served from a fresh
one (up to four attempts, then an error asks the client to retry).

The cache is bounded three ways: `MAX_PROJECT_INDEXES` indexes, four times that
many runners, and `MAX_PROJECT_INDEX_BYTES` of estimated memory for runners,
indexes and running builds together. The least recently used idle index (then
runner) is evicted first; the project being served is never evicted for its own
request. An evicted index that a request still holds stays counted until that
request finishes; the same holds for an evicted or replaced runner. A runner is
charged a fixed share plus the estimated size of its last focused-test result. A
cancelled request does not keep its project's build marker or runner alive past
these limits. Evicting a runner also forgets that project's last focused-test
failures.

A running index build is charged artifact by artifact. Before it collects the
entry names of a JAR or class directory, it claims an upper bound derived from
the entry count and name bytes that the archive preflight counted; after it has
read the artifact, the claim becomes the measured size of what stays in the
index, and class facts and provider declarations are claimed as they accumulate.
An artifact reused from the on-disk cache is claimed before its cached record is
decoded. A claim evicts idle entries like any other. When it still does not fit, the build fails with an
invalid-params error that names `MAX_PROJECT_INDEX_BYTES`, so a huge classpath
is rejected while it is read, not after it has filled the memory. Whether a
project fits does not depend on `MAX_INDEX_WORKERS`: a build that runs out of
budget with several workers is repeated with one. A finished index whose size
together with its file stamps exceeds the whole budget serves its requester but
is not retained. The buffers that the first worker reads one JAR or decodes one
cached record with are not charged.

The sizes are estimates of retained heap, not allocator measurements;
`maven-mcp stats` reports them next to the process RSS, which also holds the
code, thread stacks, buffers and memory that the allocator has not returned to
the system. A test keeps the index estimate within 10% of the measured heap
allocation of a synthetic 3000-class index.

Index builds and the tools that search indexes or read JARs and other local files
run as bounded heavy jobs on blocking threads, so a long build or search never
occupies the async runtime that answers `initialize`, `tools/list` and the light
project inspection tools. At most `MAX_HEAVY_JOBS` jobs run and
`MAX_QUEUED_HEAVY_JOBS` more wait for a slot; a job that finds both full fails at
once with an "overloaded" MCP error naming both variables instead of growing a
queue, and the request can be retried. A project-index build is one heavy job
that reads its JARs on up to `MAX_INDEX_WORKERS` threads; cancelling it stops
every one of them. Short work does not use these slots: the
validation of a cached index against its classpath artifacts and the in-memory
class name lookup of `search_classes` run on a separate pool of four threads, so
`search_classes` on a cached index answers while long scans and builds occupy
every heavy slot. Cancelling a request, EOF, SIGINT, SIGTERM or SIGHUP cancels the job:
long loops of the index build and of the source, content, class member, type
hierarchy and class reference searches stop at their next checkpoint, which frees
the slot, a cancelled build is never published to the cache, and a
job that cannot be interrupted (for example one blocked in a system call) keeps
its slot until it returns, but never delays shutdown by more than a couple of
seconds. A retry of a cancelled index build waits until that build's blocking
work has stopped, so one project generation never has two builds running. Maven
runs are unchanged: one Maven process at a time across the server.

## Classpath resolution failures

When an index-dependent tool cannot resolve or index the classpath, the MCP error
ends with `Category: <category>. Next step: <sentence>`. These failures are not
caused by the request arguments, so their JSON-RPC code is `-32603` (internal
error). A rejected `project_path` (relative, not a Maven project, or outside
`MAVEN_TRUSTED_PROJECT_DIRECTORIES`) stays `-32602` (invalid params). So does the
memory budget error of an index build, which is not one of these categories: it
has no category and names `MAX_PROJECT_INDEX_BYTES`. An archive limit (see
[Environment Variables](../README.md#environment-variables)) has no category and is
`-32602` too. An index build that fails for another reason has no category
either.

| Category | Cause | Next step |
| --- | --- | --- |
| `offline_artifact_missing` | Maven ran with `--offline` and an artifact or plugin is not in the local repository. | For a trusted project, set `MAVEN_EXECUTION_NETWORK=true` and restart the server, or run `dependency:go-offline` online. |
| `unresolved_reactor_sibling` | A reactor module depends on a sibling module that is not installed, and the [second run behind `test-compile`](tool-behavior.md#unbuilt-sibling-modules) failed too. | Call `run_maven` with `["install","-DskipTests"]`. |
| `output_truncated` | The classpath output reached `MAX_MAVEN_OUTPUT_BYTES`. | Raise `MAX_MAVEN_OUTPUT_BYTES`. |
| `malformed_output` | A module's classpath is missing or unreadable, or holds a relative path (see [Structured Maven runs and the classpath](project-execution.md#structured-maven-runs-and-the-classpath)). | Inspect the output of `dependency:build-classpath` through `run_maven`, and check that no POM configures an `outputFile` for that goal and that no `-q` option hides Maven's goal lines. |
| `timeout` | Maven reached `MAVEN_TIMEOUT_SECONDS`. | Raise `MAVEN_TIMEOUT_SECONDS`. |
| `runner_error` | No usable Maven executable, or Maven could not be started or supervised. | Check the Maven Wrapper or `MAVEN_EXECUTABLE` and the Java selection. |
| `maven_error` | Any other Maven failure. | Fix the reported error; `run_maven` shows the full output. |
| `mixed_repositories` | The classpath names more than one local repository. | Set `MAVEN_EXECUTION_REPO_PATH`. |
| `no_indexable_entries` | No entry is a local repository JAR or a reactor output. | Declare dependencies, or set `MAVEN_EXECUTION_REPO_PATH` for an unrecognized repository. |
| `unindexable_entries` | Some selected entries cannot be indexed; the message counts the reasons. | Depends on the first reason, for example build the missing files. |

The suggested `run_maven` arguments need no network or repository flag, because
the server adds them; a step that has to download, such as
`dependency:go-offline`, is then suggested outside the server. Under
`MAVEN_ALLOW_ARBITRARY_EXECUTION=true` `run_maven` adds no flag, so a suggested
argument list carries `--offline` when the server runs offline, except for the
steps that must write or download (`install`, `dependency:go-offline`), and asks
for `-Dmaven.repo.local` when `MAVEN_EXECUTION_REPO_PATH` is set.

A Maven-backed tool that gets an unknown `module` is not an MCP error: it reports
`runner_error`, and the message lists the available module selectors (at most
`MAX_RESULTS`). `explain_dependency_resolution` reports it as
`build.outcome: "runner_error"` with `status: "resolution_failed"` and repeats the
message in `error`. `list_maven_test_classes` starts no Maven process and answers
an unknown `module` with `-32602`.
