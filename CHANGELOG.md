# Changelog

All user-facing changes to `maven-mcp` are recorded in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions
follow the beta [versioning rules](docs/releases.md#versioning-and-compatibility). Every pull request with a user-facing change adds an entry under
`Unreleased`; a release moves those entries into a dated version section, which
becomes the GitHub Release notes.

## [Unreleased]

### Changed

- A multi-module project whose sibling modules are not built, such as a fresh
  clone, can now be indexed offline. Only after the classpath goal failed with
  `unresolved_reactor_sibling`, the index build runs it once more behind
  `test-compile` and asks Maven to skip compilation and resource processing.
  Every index-backed response names the modules that the index lacks in
  `unbuilt_modules` and marks a partial result. This run executes the other
  plugins that the project binds up to `test-compile`, and plugins may still
  compile or write under `target/`. See
  [Unbuilt sibling modules](docs/tool-behavior.md#unbuilt-sibling-modules).
- Index builds no longer create `target/maven-mcp/` in the project: Maven writes
  their temporary classpath files into a private directory below the temporary
  directory of the server. `get_maven_classpath` is unchanged.
- **Behavior change:** `explain_dependency_resolution` no longer answers an
  unknown `module` or a malformed Maven dependency tree with invalid params
  (`-32602`). An unknown `module` is a result with `status: "resolution_failed"`
  and `build.outcome: "runner_error"`, like in the other Maven-backed tools. A
  malformed tree is a result with `status: "invalid"`, `incomplete: true`, `error`
  and the explanations of the parsed lines. A rejected `coordinate_filter` stays
  `-32602`.

### Fixed

- `get_class_source`, `get_declaration_source` and the captured stdout and stderr
  of a successful Maven run no longer return U+FFFD when `MAX_SOURCE_BYTES` or
  `MAX_MAVEN_OUTPUT_BYTES` falls inside a multibyte UTF-8 character. The text
  ends at the previous character boundary.
- The output schema of `get_jacoco_coverage` and `get_jacoco_coverage_gaps` and
  the [coverage guide](docs/project-execution.md#coverage-reports) now describe a
  JaCoCo report as `stale` when it is older than a file below the module's
  `target/classes` or `target/test-classes`. A source edit that was not compiled
  is not detected. The staleness check itself is unchanged.

## [0.1.0] - 2026-12-27

### Added

- While a tool call with a progress token runs, the server sends
  `notifications/progress` at once and then every 15 seconds, so a host that
  resets its request timeout on progress no longer aborts long Maven runs and
  first index builds. See [Troubleshooting](README.md#troubleshooting).
- Host configuration examples for Claude Code (`.mcp.json` and `claude mcp
  add`), Cursor (`.cursor/mcp.json`) and VS Code (`.vscode/mcp.json`). See
  [Host configuration](README.md#host-configuration).
- The `get_declaration_doc` tool returns the Javadoc or KDoc comment of a class,
  field or method from the sources JAR, addressed like
  `get_declaration_source`. Without a sources JAR, a class is documented by the
  text of its page in the `-javadoc.jar`. See
  [Declaration documentation](docs/tool-behavior.md#declaration-documentation).

### Security

- Redaction also covers private-key blocks, Stripe, Slack, Google API, npm and
  GitLab tokens, incoming webhook URLs, and values that follow a flag such as
  `--password`, `--token` or `--secret` after a space. `maven-agent-log` covers
  the same token formats.
- Maven output that is cut to its end no longer starts within a line, which could
  show a secret value whose key was cut off.
- After a private-key begin marker, a line that starts like key material is
  redacted completely, so no end of such a line remains.
- Text that is attached to a secret value, such as to its closing quote, is
  redacted with the value, also when it follows a delimiter as in
  `password="a",user=b` or a `<redacted>` placeholder as in
  `password=<redacted>;secret`.

### Fixed

- Maven no longer keeps running after the server was killed (`SIGKILL`, out of
  memory) or crashed: the kernel stops Maven's process group. See
  [Maven processes after an abrupt server end](docs/project-execution.md#maven-processes-after-an-abrupt-server-end)
  for the limits.
- `SIGHUP` stops the server and its Maven processes like `SIGTERM`.
- A damaged class file on which the classfile parser stops, such as one with a
  descriptor that is not UTF-8, is skipped and counted in `skipped_classes`
  instead of failing every request that needs the index.
- Redacting already redacted text no longer changes it: the delimiter after a
  redacted value and the URL of an XML element stay intact.
- `get_declaration_source` no longer reports an `end_line` past the last line for
  a truncated source that ends inside a text block or raw string.
- A timestamped SNAPSHOT file such as `foo-1.0-20240101.123456-1.jar` in the
  `1.0-SNAPSHOT` directory is indexed under `1.0-SNAPSHOT`, instead of failing
  the request as not being in the Maven repository layout.
- A JAR with data after its ZIP end record is indexed when that data and the
  archive comment take at most 65,550 bytes, instead of being skipped.
- JAR entry names with a backslash, which were listed with `/`, can be read with
  `get_jar_entry`, `describe_class`, `search_source` and the other tools that
  read entries.
- A class directory with a file name that is not UTF-8 is no longer skipped as a
  whole.
- The index statistics have the new `duplicate_entries` and
  `unaddressable_entries` fields (`index_stats`, `refresh_maven_project`,
  `maven-mcp stats --json`). They count JAR entries that a later entry of the same
  name replaces, and entries whose name cannot be addressed. The on-disk index
  cache format changed, so the first build after the upgrade reads every JAR
  again.
- The index and `get_maven_classpath` work for large reactors. Each module now
  writes its classpath to a temporary file in `target/maven-mcp/` of the project
  root, so the classpath no longer has to fit into `MAX_MAVEN_OUTPUT_BYTES`.
  The `stdout` of `get_maven_classpath` therefore no longer lists the classpath.
- Colored Maven output no longer breaks the dependency, classpath and build
  result parsing. Structured Maven runs add `-Dstyle.color=never`, also when
  `.mvn/maven.config` or `MAVEN_ARGS` force colors.
- `compiler_diagnostics` keep the indented lines that continue a compiler error,
  such as `symbol:` and `location:`.
- `outcome` is `test_failure` for any non-zero `Failures` or `Errors` count of a
  `Tests run:` summary line, and no longer for other output that contains
  `failures: 1` or `errors: 1`.
- The offline `policy_notice` also appears for the `The repository system is
  offline` wording of older resolvers.
- One unusual `<module>` no longer makes every tool fail for the whole project.
  A module outside the project root is read when it is inside a trusted
  directory tree, a `<module>` may name a POM file, and a module that is missing
  or outside every trusted directory tree is skipped.
  `inspect_maven_project` lists the skipped ones in the new `skipped_modules`
  field (`path`, `reason`: `missing` or `outside_trusted_directory`).
- Modules that profiles declare are now part of the reactor model, with the new
  `profile` field, instead of failing with `unknown reactor module`. Their test
  and coverage reports are read too. Profiles are not activated for Maven runs.
- `MAX_PROJECT_INDEX_BYTES` now bounds what an index build retains. A build
  claims the estimated size of each JAR as it reads it, starting with an upper
  bound from its entry count and name bytes, instead of the size of the
  classpath files, so a huge classpath fails with the budget error while it is
  read instead of exhausting the memory. A project whose index is larger than
  the budget now fails with that error, although its JAR files would have fit.
- The reported `estimated_bytes` of an index is now close to its heap
  allocation; it was about 20% too low, so the same index reports more bytes.
- Index-backed tools no longer fail with `the project changed repeatedly` while
  an IDE keeps rewriting a reactor class directory such as `target/classes`.
  After one retry the index is published and marked with the new
  `stale_reactor_outputs` statistics field (`index_stats`,
  `refresh_maven_project`, `maven-mcp stats --json`), and the next request
  builds it again. An index is still never published when a classpath JAR, a POM
  or the Maven configuration changed during its build. A discarded build is now
  repeated after 500 ms.
- `search_source` no longer stops at the first sources JAR that exhausts the
  aggregate scan budget: every selected sources JAR gets a share of it, and unused
  budget passes to the others. Each result has a new `incomplete` field that says
  whether its sources JAR was searched completely.
- Classes whose names differ only in letter case are each listed once by
  `search_classes`, counted in `unique_class_count`, and addressable by their
  exact name. `describe_class`, `get_class_source` and `get_declaration_source`
  use an exactly spelled name first and fail with an `ambiguous class_name`
  invalid-params error that lists the candidates when `class_name` matches
  several spellings and none exactly. `describe_class` no longer fails for a
  name that differs from the only indexed spelling in letter case.
- The project root, execution repository and home directory are replaced only at
  path-component boundaries, so a home of `/home/u` no longer changes
  `/home/user2`, and a `HOME` of `/` or another single component is not replaced.

### Changed

- `README.md` is now a short entry document. The detailed sections moved to
  linked documents under `docs/`, listed in its
  [Documentation](README.md#documentation) section. The crates.io package
  includes `docs/*.md`; a release archive still holds `README.md` without the
  `docs/` documents.
- **Behavior change:** a Maven run that exits while another process still holds
  its output open, such as after `spring-boot:start`, no longer ends as `timeout`
  after `MAVEN_TIMEOUT_SECONDS`. Two seconds after Maven's exit the server stops
  Maven's process group and returns Maven's own `status` and `exit_code`, with
  the new `output_cut_short` field set to `true`. Every Maven run result has this
  field. Processes that Maven leaves behind are not kept running.
- **Breaking:** the server now checks `MAVEN_EXECUTABLE` and
  `MAVEN_EXECUTION_REPO_PATH` at startup and stops with a message that names the
  variable, also when no project needs it. `MAVEN_EXECUTABLE` must be the
  absolute path of an executable file, and `MAVEN_EXECUTION_REPO_PATH` the
  absolute path of an existing, writable directory. Correct the value or remove
  the variable; a relative repository path, which was accepted before, must
  become absolute.
- **Breaking:** a project whose `mvnw` lacks the executable bit, with
  `.mvn/wrapper/maven-wrapper.properties` present, now fails with an error that
  asks for `chmod +x mvnw`, instead of silently running `MAVEN_EXECUTABLE`,
  which may be another Maven version. Run `chmod +x mvnw`.
- **Breaking:** an archive limit violation (such as `MAX_JAR_ENTRIES` or
  `MAX_JAR_INFLATED_BYTES`, or an entry larger than its declared size) is now a
  JSON-RPC invalid-params error (`-32602`) instead of an internal error
  (`-32603`); `compare_artifact_api` already used it. Clients that matched the
  code must accept `-32602`. The message names the archive file, the limit and
  the observed value, for example
  ``archive `big.jar` exceeds `MAX_JAR_ENTRIES` (250000 > 200000)``.
- The first index-backed answer no longer waits for the index cache to be
  written: the server writes it in the background and, when it stops, waits at
  most two seconds for it. The pending data counts against
  `MAX_PROJECT_INDEX_BYTES`, and what does not fit is not cached. A tool that
  runs Maven, and `refresh_maven_project`, wait for the pending writes.
- **Behavior change:** `search_source` now ignores letter case by default, for
  substrings and regular expressions, like the other searches. Set the new
  `case_sensitive` argument to `true` for the previous exact matching.
- A project index is built on several threads, so a cold first query answers
  sooner on a multi-core machine, and each JAR's central directory is read once.
  The new `MAX_INDEX_WORKERS` variable (default: the available CPU cores, at
  most 4; `1` restores one JAR at a time) sets the threads of one build. The
  index is the same for every value. The peak memory of a build grows with it,
  so further threads reserve their buffers from the free part of
  `MAX_PROJECT_INDEX_BYTES`, and a build with too little left uses fewer.
- Cancelling `search_class_members`, `search_type_hierarchy` or
  `search_class_references` stops the search and frees its `MAX_HEAVY_JOBS` slot
  instead of letting it run to the end.
- The validation of a cached project index and `search_classes` on a cached index
  no longer wait for a heavy-job slot, so they answer while long scans or index
  builds run.
- `search_class_references` and `search_type_hierarchy` are faster and allocate
  memory for the returned results only.
- The `tail` output of a successful run and the truncated output of a failed run
  contain only whole lines, so they can be shorter than the byte limit, or empty
  when the last line alone exceeds it.
- An archive entry that decompresses past the size its archive declares is now an
  explicit error naming the archive file, also during project-index construction,
  instead of a skipped class. `search_class_members` fails on an archive limit
  instead of leaving the affected classes out of its results, and
  `diagnose_artifact` fails when a JAR manifest exceeds a decompression limit
  instead of omitting `skipped_oversized_classes`.
- The persistent index cache uses a new format (`index-v10.sqlite3`), so the first
  project index after the upgrade is built from the archives.
- The persistent index cache keeps entry metadata apart from the stored data and
  uses SQLite's write-ahead log: the cost of recording use and evicting no longer
  grows with the size of the stored data, a process writing to the cache does not
  block another one reading it, and the use of an entry is recorded at most once
  per hour. A cache that stays busy or locked is skipped for that request with a
  warning instead of being waited for without limit; a refresh or a Maven run that
  finds it busy still makes that process resolve the classpath through Maven again.
  The database file shrinks gradually after eviction.
- `describe_class` takes the `visibility` and `modifiers` of a nested class from
  its `InnerClasses` attribute, so a `protected` or `private` nested class is no
  longer reported as `public` or `package_private`, and a static one is marked
  `static`.

### Added

- `inspect_maven_project` reports `maven_executable_kind`: `wrapper` when the
  project's Maven Wrapper runs, `configured` when `MAVEN_EXECUTABLE` does.
- `MAX_JAR_INFLATED_BYTES` (default 2 GiB) and `MAX_INDEX_INFLATED_BYTES`
  (default 8 GiB) bound the bytes decompressed from one archive and by one
  project-index build or `compare_artifact_api` call.
- `describe_class` reports the class `kind`, `record_components`,
  `permitted_subclasses`, `nest_host`, the declared member classes
  (`inner_classes`) and the `throws` clauses of methods and constructors.
- `compare_artifact_api` reports visibility, `static`, `final` and `abstract`
  changes, changed `permits` lists and changed `throws` clauses in the new
  `changes` list of a changed class. See
  [API changes](docs/tool-behavior.md#api-changes).
- `index_stats`, the statistics of `refresh_maven_project`,
  `maven-mcp stats --json` and, per binary JAR, `diagnose_artifact` report
  `skipped_oversized_classes`: the class files above `MAX_SOURCE_BYTES`.
- `index_stats`, the statistics of `refresh_maven_project` and
  `maven-mcp stats --json` report `skipped_classes`: the class files that could
  not be read or parsed and are therefore missing from hierarchy, reference and
  service provider search. Each affected JAR logs one `skipped_class` warning
  instead of dropping them silently. The on-disk index cache format is now 6
  (`index-v6.sqlite3`), so existing caches are rebuilt once on first use.
- Native STDIO MCP server for request-scoped Maven project inspection. Every
  repository- or project-dependent tool takes an explicit absolute
  `project_path`; Maven-backed operations require its canonical project root to
  be inside a trusted directory tree from `MAVEN_TRUSTED_PROJECT_DIRECTORIES`.
- Class, JAR, JAR entry, JAR content, source, declaration source, class member,
  type hierarchy, class reference, service provider, artifact version, artifact
  POM, artifact diagnosis, and exact local API comparison tools.
- Opt-in Maven execution tools with serialization, timeouts, output limits,
  redaction, and process-group cleanup, plus request-scoped jenv Java selection
  (`--jenv`).
- Persistent, incrementally refreshed on-disk index cache and explicit project
  refresh.
- `maven-mcp --version` and `maven-mcp stats` runtime diagnostics, and the
  `maven-agent-log` and `maven-benchmark` command-line tools.
- Versioned local installation with candidate, stable, and previous aliases.
- Native Linux release archives for `x86_64-unknown-linux-gnu` and
  `aarch64-unknown-linux-gnu` with SHA-256 checksums, and the crates.io package.
- Documented index lifecycle (startup, first request, reuse, change detection,
  refresh and restart) and the beta maturity, compatibility, deprecation, and
  support policy.
- `maven-mcp stats` reports every active project with its index `state`
  (`ready`, `building`, `not_indexed`), `classpath_entries` and
  `build_duration_ms`, plus the process start time and an `unknown_instances`
  count (additive `stats --json` fields). Cache hits update the owner-only status
  file at most once per second. SIGTERM also removes the file. A status file is
  deleted only when its process is proven gone; an access error or an unknown
  liveness keeps it.
- `RUST_LOG=maven_mcp=debug` logs one correlated start and finish event per
  `tools/call` (internal `call_id`, known tool name, `outcome`, `duration_ms`),
  project runner and index cache hits, misses, builds and evictions, runtime
  status publication, and the Maven child lifecycle (operation category, permit
  wait, run time, status, exit code, timeout, truncation and redaction count).
  The default `maven_mcp=info` events are unchanged. Warnings and debug events
  never quote paths, archive or class names, coordinates or error messages; they
  carry stable `reason` and `error_kind` categories. stderr is colored only when
  it is a terminal.
- Oversized tool results are pageable: a `tools/call` result whose complete
  serialization exceeds `MAX_MCP_RESPONSE_BYTES` (default `12288`) is kept in
  process memory and returned as an object-rooted `deferred_result` marker, and
  the new `read_tool_result_page` tool returns its JSON in cursor-linked pages
  that each fit the limit and rebuild the original byte for byte. Stored results
  are bound to the canonical project, limited to 16 results and
  `MAX_MCP_RESULT_CACHE_BYTES` (default 64 MiB), and expire after 300 seconds; a
  result above that budget is an explicit MCP error. Results within the limit
  are unchanged. Every tool's `outputSchema` now allows the optional
  `deferred_result` marker as an `anyOf` alternative to its required fields.
- Integration tests are first-class in the structured test tools.
  `run_maven_test` takes an optional `kind` (`unit`, the default, or
  `integration`); `integration` runs `verify` with `-Dit.test=<selector>`, so
  Failsafe runs the selected test after `pre-integration-test`, and skips the
  Surefire unit tests. `run_maven_lifecycle` accepts the new `test` phase, and
  its `test` and `verify` results carry `report_status`, `report_sources`,
  `summary`, `failures` and `report_error` from the Surefire and Failsafe
  reports of the run. Every test failure names its report set in `source`
  (`surefire` or `failsafe`), and `run_maven_test` results list the read sets in
  `report_sources`. See [Test reports](docs/project-execution.md#test-reports).
- `run_maven_test` accepts Surefire selector patterns in `test_class`: wildcards
  (`*IT`, `com.acme.*Test`, `Outer$*`), `?`, `[`/`]`, `Class#method` and
  comma-separated lists; `test_method` accepts patterns too. Whitespace, path
  separators, NUL, `-` and every other character stay rejected. See
  [Test selectors](docs/project-execution.md#test-selectors).
- A focused test run that executed no test is no longer a silent success:
  `run_maven_test` results carry `tests_executed`, `report_status` has the new
  value `no_tests_matched` for a selector without a match, and `report_error`
  names the selector or says that `-DskipTests`, `maven.test.skip` or another
  skip setting is active. A successful run without a report and without a
  logged test goal, for example a quiet build, says that test execution could
  not be confirmed.
- Public contribution, conduct, support, and security governance:
  `CONTRIBUTING.md` (contribution process, required checks, private-data rules,
  and MIT inbound=outbound terms without a CLA or DCO), `CODE_OF_CONDUCT.md`,
  `SUPPORT.md`, and `SECURITY.md` (GitHub Private Vulnerability Reporting, the
  latest beta on the supported Linux targets, and best-effort response goals
  without an SLA). GitHub bug report and feature request issue forms, an issue
  chooser configuration with the private security reporting link, and an
  extended pull request template ask for version, platform, and minimal
  reproduction data while rejecting credentials, Maven settings, raw logs, and
  full local paths. `README.md` links every governance document.
- One English terminology across the public documentation and the client-facing
  MCP text: `README.md` gains a documentation map, an architecture and security
  model, and a terminology table (native STDIO, `project_path`, canonical
  project root, trusted directory tree, lazy project index, partial result,
  deferred result), and `AGENTS.md` records the documentation language and
  terminology rule. The server instructions, the `project_path` descriptions,
  and the `index_stats`, `inspect_maven_project`, `run_maven`,
  `run_maven_lifecycle`, `list_maven_test_classes`,
  `get_last_maven_test_failures`, `refresh_maven_project`, `search_source`, and
  `search_jar_content` descriptions use these terms.
- The server instructions now describe Maven execution, the offline default and
  `MAVEN_EXECUTION_NETWORK`, the trusted directory tree opt-in, the
  `deferred_result` / `read_tool_result_page` pattern, and that returned
  dependency content is third-party data. Every enum in a tool `outputSchema`
  and the `status`, `outcome`, `report_status`, `incomplete`, `truncated` and
  `timed_out` fields carry a description. `reactor_summary[].status` is now a
  documented closed enum (`success`, `failure`, `skipped`) with the same string
  values.
- Every tool publishes MCP tool annotations in `tools/list`: `run_maven` is
  destructive and open-world, `run_maven_lifecycle`, `run_maven_test` and
  `refresh_maven_project` are not read-only, and every other tool is read-only.
  The descriptions of `get_artifact_pom`, `get_class_source`,
  `get_declaration_source`, `get_jar_entry`, `search_jar_content`,
  `search_providers` and `search_source` say that the returned content is
  untrusted third-party data. See
  [Tool annotations and untrusted content](docs/tool-behavior.md#tool-annotations-and-untrusted-content).
- Structured test failures carry `exception_type`, a bounded and redacted
  `stack_trace`, the `location` and `module` of the first project frame, and
  `duration_ms`, also when the report has no failure message.
- A scheduled, non-required `Real Maven` GitHub Actions workflow runs the real
  Maven smoke on JDK 17, 21 and 25. The smoke now also builds a two-module
  JUnit 5 project and checks the test, lifecycle, coverage and `run_maven`
  tools against it. See [Hosted CI](docs/development.md#hosted-ci).

### Changed

- Every `project_path` that does not resolve inside a trusted directory tree now
  gets the same `project_path is not a trusted project` error, whether it exists
  or not, so errors no longer reveal what is on the host. A path that reaches a
  tree through a symlink or a directory outside it is rejected, also when a
  configured directory is itself a symlink: pass the real path.
- The project root is checked again after waiting for another Maven run and for
  jenv: a directory replaced meanwhile is refused with `runner_error` instead of
  being run. A Maven Wrapper is started by its canonical path, and the effective
  POM output is only created, read or deleted inside the project.
- **Breaking:** Maven and jenv child processes no longer inherit the whole server
  environment, so credentials in variables outside the allowlist are no longer
  passed to plugins and tests by default. The children receive only `HOME`,
  `USER`, `LOGNAME`, `PATH`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `JAVA_HOME`,
  `JAVA_TOOL_OPTIONS`, `JDK_JAVA_OPTIONS`, `MAVEN_OPTS`, `MAVEN_ARGS`,
  `MAVEN_USER_HOME`, `MAVEN_CONFIG`, `M2_HOME`, `MAVEN_HOME`, `JENV_ROOT`, the
  proxy variables, `TERM` and `CI`. Add others, such as the `${env.NAME}`
  variables of `settings.xml` or `MVNW_REPOURL`, with the new
  `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST` (comma-separated names or `NAME*`
  prefixes), or set `MAVEN_MCP_CHILD_ENVIRONMENT=inherit` to restore the earlier
  behavior. Invalid values of either variable stop the server at startup. The
  persisted classpath identity now covers only variables that the Maven child
  receives. See
  [Maven child environment](docs/project-execution.md#maven-child-environment).
- **Breaking:** `run_maven` no longer passes every argument unchanged. The new
  `MAVEN_ALLOW_ARBITRARY_EXECUTION` setting is `false` by default: the server
  adds `--offline` (unless `MAVEN_EXECUTION_NETWORK=true`) and
  `-Dmaven.repo.local` (when `MAVEN_EXECUTION_REPO_PATH` is set) and rejects
  arguments that select another POM, settings, toolchains, local repository,
  Maven extension, Maven user home or working directory, the Maven 4 options
  file (`-af`, `--at-file`), quoted arguments, and `exec`, `antrun`,
  `install:install-file` and deploy goals. Set
  `MAVEN_ALLOW_ARBITRARY_EXECUTION=true` to restore the earlier pass-through, or
  `MAVEN_EXECUTION_NETWORK=true` if only downloads are needed. See
  [Arbitrary Maven goals and arguments](docs/project-execution.md#arbitrary-maven-goals-and-arguments).
- **Breaking:** while `MAVEN_EXECUTION_NETWORK` is not `true`, a Maven Wrapper
  whose distribution is not cached now fails the call instead of downloading it.
  Run `./mvnw --version` in the project once while online, or set
  `MAVEN_EXECUTION_NETWORK=true`. See
  [Maven Wrapper bootstrap](docs/project-execution.md#maven-wrapper-bootstrap).
- **Behavior change:** `list_maven_test_classes` reads the compiled classes in
  `target/test-classes` when a module has them: it lists nested classes
  (`Outer$Inner`), Kotlin tests under their declared names and only the classes
  that match the Surefire default includes and hold JUnit or TestNG tests, so
  helper classes are gone. Other modules are still listed from their test source
  files. The tool takes optional `module`, `query` and `limit` arguments, is
  capped by `MAX_RESULTS`, and its result adds `source` (`classes`, `files` or
  `mixed`), `truncated` and, when something could not be read, `skipped_entries`;
  an unreadable entry no longer fails the call. See
  [Test class listing](docs/project-execution.md#test-class-listing).
- **Behavior change:** test and JaCoCo reports are read only from the `target`
  report directories of the root project and its reactor modules, no longer from
  every directory below the project root. Reports in a relocated build or output
  directory are not found. See [Report locations](docs/project-execution.md#report-locations).
- **Behavior change:** more than 4096 report files no longer make the test
  reports `invalid` or the coverage result fail. The newest 4096 files of a
  report set are read, and the result carries `incomplete` and
  `skipped_reports`. Stale test reports of earlier runs do not count towards the
  limit.
- **Behavior change:** JaCoCo coverage counts every class once. Unit and
  integration reports of a module are merged per source line and per class, and
  an aggregate report replaces the own reports of the modules that it covers.
  See [Coverage reports](docs/project-execution.md#coverage-reports).
- A named pipe at a report location is waited for at most 10 seconds per report
  set and then counts as unreadable.
- Test report discovery and parsing run outside the async runtime, so other
  requests are answered while large report sets are read.
- **Behavior change:** one unreadable or malformed report file no longer makes
  the whole run `invalid`. `run_maven_test` and `run_maven_lifecycle` keep the
  results of the other files and list the failed ones in the new
  `report_errors` field; `invalid` now means that no report could be read. A
  `TEST-*.xml` file whose root element is not `testsuite` is one of the failed
  files.
- **Behavior change:** `run_maven_test` drops the cached project index, re-reads
  the reactor model and forgets the project's stored classpaths afterwards, like
  `run_maven` and `run_maven_lifecycle`, because it compiles into `target`. The
  next index-dependent request rebuilds the index.
- **Behavior change:** `run_maven_test` keeps the `timeout`, `runner_error` or
  `compilation_error` outcome when the reports of the run contain failures,
  instead of replacing it with `test_failure`.
- **Breaking:** a classpath resolution failure of an index-backed tool (a missing
  or unusable Maven executable, a failed, timed-out or unstartable Maven run,
  truncated or malformed classpath output,
  mixed repositories, or unindexable entries) is now a JSON-RPC internal error
  (`-32603`) instead of invalid params (`-32602`). Clients that matched the code
  must accept `-32603`; a rejected `project_path` stays `-32602`. The message now
  ends with `Category: <category>. Next step: <sentence>`, which names, for
  example, `MAVEN_EXECUTION_NETWORK`, `dependency:go-offline`,
  `MAX_MAVEN_OUTPUT_BYTES` or the `run_maven` call that builds an unbuilt sibling
  module. See
  [Classpath resolution failures](docs/index-lifecycle.md#classpath-resolution-failures).
- The `unknown reactor module` message of the Maven tools lists the available
  module selectors.
- **Behavior change:** Maven-backed tools (`run_maven`, `run_maven_lifecycle`,
  `run_maven_test`, `get_effective_pom`, `get_dependency_tree`,
  `get_maven_classpath`, `explain_dependency_resolution`) return only the last
  4096 bytes of `stdout` and `stderr` of a successful run by default, and
  `stdout_truncated`/`stderr_truncated` report the shortening. Failures,
  timeouts and runner errors keep the full bounded output. The new optional
  `output` request field (`none`, `tail`, `full`) selects the amount; `full`
  restores the earlier output.
- Tool results list their fields in declaration order instead of alphabetical
  order (`serde_json` `preserve_order`), and `build.run` lists `stdout` and
  `stderr` after its status fields, so a paged Maven-backed result shows
  `report_status`, `summary` and `failures` before raw output. Parsed JSON is
  unaffected.
- A `deferred_result` marker carries an optional `preview` object (outcome,
  status, summary and array counts), and every successful `read_tool_result_page`
  call extends the result's expiry by 300 seconds, up to 1800 seconds after it
  was stored.

### Fixed

- A runtime status directory that cannot be used (`MAVEN_MCP_RUNTIME_DIR` or
  `XDG_RUNTIME_DIR` not writable or not owned by you, or no `HOME`) no longer panics at
  startup. The server logs one `warn` event with an `error_kind`, names the variables to
  set, and serves requests without publishing `maven-mcp stats` data.
- The project index builds for symlinked, renamed and nested local repository
  locations. The root was the first path component named `repository`, so a symlinked
  `~/.m2/repository`, a repository with another name (`-Dmaven.repo.local=/x/m2`) or
  a parent directory also named `repository` made every entry unindexable or gave
  wrong group IDs. The root is now `MAVEN_EXECUTION_REPO_PATH` when an entry lies below
  it, otherwise the innermost directory named `repository` shared by all entries
  (a group segment called `repository` does not move it), otherwise the common ancestor
  of the entries' group directories, and is canonicalized. A classpath that names two
  different `repository` directories fails with an explicit error. A repository
  that is not named `repository` below a directory that is, a classpath spanning two
  unnamed repositories, and a classpath whose entries all share a group prefix are
  ambiguous: set `MAVEN_EXECUTION_REPO_PATH` there.
- `get_maven_classpath` with `kind: "build"` now returns only the compile-scope
  classpath. It passed `-Dmdep.includeScope`, which `maven-dependency-plugin`
  ignores, so the build classpath also listed test-scope dependencies; it now
  passes the plugin's `-DincludeScope` user property for both kinds. The
  `benchmark.json` shell baselines use the same property.
- `get_class_source` and `get_declaration_source` find the source entry through
  the classfile `SourceFile` attribute before the `{outer}.java` / `{outer}.kt`
  class-name convention, also below any leading directory prefix such as
  `commonMain/` or `commonMain/kotlin/`. Kotlin classes declared in a
  differently named file, Kotlin file facades (`UtilsKt`, `@file:JvmName`),
  secondary top-level Java classes, and Kotlin Multiplatform sources JARs now
  return their source. A class name that
  differs from the binary name only in letter case returns the same source, and
  results report the indexed binary name instead of the query spelling.
  `get_declaration_source` lists the declarations of a class whose sources JAR
  lacks its entry in `unresolved` with the new `reason` `source_entry_missing`
  instead of returning nothing. This raised the on-disk index cache format to 2
  (`index-v2.sqlite3`), so existing caches are rebuilt once on first use.
- Source tools find the sources of classifier JARs. A classified JAR such as
  `artifact-1.0-jakarta.jar` used to look only for
  `artifact-1.0-jakarta-sources.jar` and returned no source when Maven published
  the plain `artifact-1.0-sources.jar`; it now prefers the classifier-specific
  sources JAR and falls back to the plain one. A `tests` JAR now reads
  `artifact-1.0-test-sources.jar` instead of `artifact-1.0-tests-sources.jar`.
  `-test-sources.jar` and `-{classifier}-sources.jar` archives count as sources
  JARs, not binary JARs, in `index_stats` and the search tools. This raised the
  on-disk index cache format to 3 (`index-v3.sqlite3`), so existing caches are
  rebuilt once on first use.
- A restarted MCP host reuses the persisted classpath instead of running
  `dependency:build-classpath` again. The classpath key digested the whole
  inherited environment, so per-session host variables such as
  `CLAUDE_CODE_SESSION_ID`, `VSCODE_IPC_HOOK`, `SSH_AUTH_SOCK` or `PWD` forced a
  new Maven run after every restart. The key now covers only the variables Maven
  can read: `HOME`, `PATH`, `JAVA_HOME`, `JAVA_TOOL_OPTIONS`, `JDK_JAVA_OPTIONS`,
  `M2_HOME`, every `MAVEN_*`, `MVNW_*`, `JENV_*` and proxy variable, and every
  variable the reactor POMs, `.mvn` configuration, settings, toolchains or
  `mavenrc` files reference (see
  [Environment in the classpath key](docs/index-lifecycle.md#environment-in-the-classpath-key)).
  A stored classpath also records the variables its parent, imported BOM and
  dependency POMs outside the reactor reference as `${env.NAME}`, and is
  resolved again when one of them changes. `run_maven`, `run_maven_lifecycle`
  and `refresh_maven_project`
  forget every stored classpath of the project. This raised the on-disk index
  cache format to 4 (`index-v4.sqlite3`), so existing caches are rebuilt once on
  first use.
