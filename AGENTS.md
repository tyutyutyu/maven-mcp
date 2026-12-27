# AGENTS.md

## Project Overview

`maven-mcp` is a native STDIO MCP server written in Rust 2024. The MCP host owns
the child-process lifecycle. Startup must not scan a local Maven repository or
bind the process to one project; repository- or project-dependent tool requests
must carry an explicit absolute `project_path`.

The primary user documentation is `README.md` with the documents under `docs/`
that it links. This file is the source of agent-specific development rules.

## Technology and Prerequisites

- Rust: the exact toolchain pinned in `rust-toolchain.toml` (rustup selects it
  automatically), using the 2024 edition. The MSRV is `rust-version` in
  `Cargo.toml` (1.89), checked by the separate `MSRV` CI job; do not use language
  or library features newer than the MSRV.
- Cargo; always use the versioned `Cargo.lock` file and the `--locked` flag for
  reproducible commands.
- Supported platforms: Linux `x86_64-unknown-linux-gnu` and
  `aarch64-unknown-linux-gnu` (glibc, mounted `/proc`). Other operating systems
  fail to compile on purpose; see "Supported Platforms" in `README.md`.
- Inspector and agent evaluation require the Node.js version in `.node-version`
  and the npm version in `tools/package.json`. The scripts install the locked
  tools with `npm ci` (`scripts/node-tools.sh`); do not call `npx`.
- The project has no database and no separate build-time code generation step.

## Repository Map

- `src/build_info.rs`: build identity (package name and version from `Cargo.toml`,
  the only version source, and the commit embedded
  through `MAVEN_MCP_BUILD_COMMIT`) for `--version`, `serverInfo.version` and stats.
- `src/config.rs`: environment configuration and request-independent limits.
- `src/utf8.rs`: the cut of byte-limited text at a UTF-8 character boundary.
- `src/index.rs`: the module root of the index layer (Maven layout recognition,
  JAR/ZIP processing, the in-memory index and all search operations); it only
  declares the modules below `src/index/` and names what they share. No file there
  exceeds 800 lines and no function 80 lines.
- `src/index/model.rs`: the public results and arguments of the index operations.
- `src/index/record.rs`: what the index holds of one JAR or class directory.
- `src/index/maven_index.rs`: the `MavenIndex` type, its statistics and the selection
  of its JARs and classes.
- `src/index/build.rs`: index construction: which artifacts are read, on which
  workers, and what is merged.
- `src/index/layout.rs`: Maven repository layout: coordinates, attached JARs and
  containment in the repository.
- `src/index/reactor.rs`: reactor module outputs and the identity of every selected
  classpath entry.
- `src/index/archive.rs`: class archives (JARs and class directories): their budgets,
  entries, the bounded whole-entry read and the multi-release manifest rule.
- `src/index/facts.rs`: the hierarchy, reference and provider facts of one binary JAR.
- `src/index/classfile.rs`: class file parsing and the description of one class.
- `src/index/api_diff.rs`: the public and protected API comparison of two versions.
- `src/index/pom.rs`: the POM descriptor of one artifact.
- `src/index/health.rs`: the files of one artifact version in the local repository.
- `src/index/search/`: the searches and lookups over a built index: `classes.rs` (JAR,
  class and member names, class descriptions), `content.rs` (JAR entries, resource and
  source text), `graph.rs` (type hierarchy, class references, providers), `source.rs`
  (class source entry resolution) and `declarations.rs` (declaration source and
  documentation).
- `src/index/instrumentation.rs`: the counters through which unit tests observe a search.
- `src/index/declaration_source.rs`: locates one declaration and its documentation
  comment in Java or Kotlin source text.
- `src/index/repository_root.rs`: derives the canonical local repository root from the
  classpath entries (configured root, innermost `repository` directory shared by all entries,
  else the common ancestor of the group directories) and rejects a classpath that mixes
  repositories.
- `src/index/archive_scan.rs`: the archive preflight, which loads a JAR's central
  directory once, bounds it, and serves the loaded bytes to the ZIP reader.
- `src/index/entry_names.rs`: the listed names of JAR entries (`/`, CP437,
  duplicates), and the only way to open a JAR entry by such a name. It refuses a
  ZIP reader that selected another central directory than the preflight checked.
- `src/index/index_workers.rs`: the bounded threads of one index build, with results
  in item order.
- `src/index/javadoc_jar.rs`: the class page of a `-javadoc.jar` as tag-stripped text,
  the documentation fallback for artifacts without a sources JAR; read on request
  after the archive preflight, never indexed.
- `src/index/fuzzing.rs`: the entry points of the fuzz targets, built only with the
  `fuzzing` Cargo feature; see "Fuzzing".
- `src/index/memory.rs`: the size estimate of the index, the upper bound of an artifact
  before it is read, and the claims a build makes on the memory budget of its caller.
  Change the estimate together with the containers it models; `tests/index_memory.rs`
  compares it with a measured allocation.
- `src/index/bounded_read.rs`: the archive resource-limit error and the counting reader
  through which every archive entry is read, so a read beyond the budgets fails, whatever
  sizes the archive declares. Index workers share the build total, which they can overshoot
  by at most one read in progress each before the build fails.
- `src/index/persisted.rs`: the persistable, stamp-validated form of one indexed JAR or
  class directory.
- `src/index_cache.rs`: the versioned, user-private on-disk index cache (SQLite): records,
  per-project classpath manifests, entry metadata apart from payloads, atomic writes,
  rebuild on damage, the byte budget, and skipping a busy or locked cache.
- `src/project_cache.rs`: per-project runner and index cache: file fingerprints,
  generations, single-flight index builds, and the shared memory budget.
- `src/server.rs`: the module root of the server layer; it only declares the modules below
  `src/server/`, re-exports the argument types and holds the `MavenMcpServer` state. No file
  there exceeds 800 lines.
- `src/server/requests.rs`: the argument types of the tools, with the shared `ProjectPath`,
  and the response types that only the server defines.
- `src/server/tools_index.rs`: the tools that read the project index or the artifacts of the
  local repository.
- `src/server/tools_maven.rs`: the tools of the Maven project: its model, the Maven runs and
  the reports they leave.
- `src/server/handler.rs`: construction and shutdown, the pools of blocking jobs, the
  combined tool router, the server instructions and the `ServerHandler`.
- `src/server/result_paging.rs`: deferring oversized results and `read_tool_result_page`.
- `src/server/project_index.rs`: the trusted project root, its runner, the lazy index, the
  single build per generation, invalidation and refresh.
- `src/server/classpath_resolution.rs`: the classpath of one build, from the stored manifest
  or Maven, with its repository root and resolution inputs.
- `src/server/index_build.rs`: one index build: classpath checks, artifact stamps, memory
  budget, artifact scan and publication.
- `src/server/index_persist.rs`: what a published build writes to the on-disk cache, and
  forgetting the stored classpaths of a project.
- `src/server/runtime_publish.rs`: publication of the runtime status.
- `src/server/failure.rs`: the MCP errors of failed heavy jobs, reads and lookups.
- `src/server/persistence.rs`: the ordered background writes of the index cache.
- `src/server/classpath_failure.rs`: cause categories of classpath resolution failures,
  their next steps and the internal-error mapping.
- `src/server/tool_call.rs`: the central `tools/call` debug trace (`call_id`,
  known tool name, outcome, duration).
- `src/server/progress.rs`: the progress heartbeat of a running `tools/call`
  that named a progress token.
- `src/server/response_limit.rs`: the bounded structured `Json` output wrapper,
  the complete-result size check, the `deferred_result` marker, result pages and
  the deferrable output schemas.
- `src/server/result_store.rs`: the bounded, project-scoped, process-local store
  of oversized tool results (16 results, byte budget, 300 s sliding TTL up to 1800 s,
  oldest first).
- `src/project.rs`: the module root of the Maven runner layer (project discovery, Maven
  child processes and the structured results of their runs); it only declares the modules
  below `src/project/` and names what they share. No file there exceeds 800 lines and no
  function 80 lines.
- `src/project/model.rs`: the project model and the arguments and raw result of a Maven
  run, with the `output` selector.
- `src/project/build_result.rs`: the classification of a run: outcome, policy notice,
  diagnostics and reactor summary.
- `src/project/discovery.rs`: trusted path resolution, the canonical project root and the
  selection of the Maven executable.
- `src/project/runner.rs`: the `MavenRunner` type: its construction, the Maven arguments,
  `run_maven`, redaction and the result of a request that fails before Maven runs.
- `src/project/process.rs`: the Maven and jenv child processes: the permit, spawning,
  bounded output, timeout and process-group cleanup.
- `src/project/test_runs.rs`: lifecycle and focused test runs and the test class listing.
- `src/project/focused_test.rs`: the focused test selector and what the Maven output says
  about the executed tests.
- `src/project/test_results.rs`: the public results of the structured test runs.
- `src/project/surefire.rs`: parsing of the Surefire and Failsafe XML reports.
- `src/project/effective_pom.rs`: the effective POM: its run, output file and parsing.
- `src/project/dependencies.rs`: the dependency tree and the explanation of dependency
  resolution.
- `src/project/classpath.rs`: the classpath goal and the coordinates of its entries.
- `src/project/jacoco.rs`: JaCoCo report parsing, the coverage summary and the gaps.
- `src/project/reactor_modules.rs`: reactor module discovery from the POMs:
  relative, POM-file and profile modules, and the skipped ones.
- `src/project/classpath_output.rs`: the per-module classpath files of one run, below
  `target/maven-mcp` or, for an index build, in a private temporary directory, their
  containment and removal.
- `src/project/console_output.rs`: reads Maven's console output: ANSI removal,
  compiler diagnostics with their continuation lines and test failure counters.
- `src/project/argument_policy.rs`: the arguments that `run_maven` rejects unless
  arbitrary execution is allowed.
- `src/project/wrapper_distribution.rs`: whether the Maven Wrapper can start
  without a download while the network is disabled.
- `src/project/report_files.rs`: finds the Surefire, Failsafe and JaCoCo reports in the
  conventional `target` locations of the reactor modules.
- `src/project/coverage_selection.rs`: decides which JaCoCo reports count for which module
  and merges the unit and integration reports of a module per source line and class.
- `src/project/test_classes.rs`: lists test classes from the compiled
  `target/test-classes` of a module, else from its test source files.
- `src/project/orphan_protection.rs`: the parent-death signal and lifeline pipe that
  stop Maven when the server ends without cleanup.
- `src/project/run_trace.rs`: debug events of the Maven child lifecycle, keyed by
  a closed operation category.
- `src/project/stack_frames.rs`: matches the stack frames of test failures against the
  source roots of the reactor modules.
- `src/log_safety.rs`: stable `error_kind` categories so log events never quote
  error messages or paths.
- `src/main.rs`: STDIO transport, EOF, SIGINT, SIGTERM, and SIGHUP
  lifecycle.
- `tests/support/mod.rs`: deterministic temporary Maven fixture repository and a
  real child-process STDIO test server.
- `tests/support/project.rs` and `tests/support/requests.rs`: the project
  fixtures, queries and assertions, and the in-flight requests and bounded waits,
  that several `mcp_*` targets share.
- `tests/fixtures/classfiles/`: checked-in `javac --release 8, 17, 21, 25` and
  Kotlin output (sources, class files, one JAR per set), plus two versions of a
  small API (`api-v1`, `api-v2`) for comparisons, that the unit and STDIO
  tests index; `support::install_classfile_corpus` puts the JARs into the fixture
  repository. Regenerate with `scripts/compile-classfile-corpus.sh` (JDK 25 or
  newer, optionally `kotlinc`) after changing a source; CI never compiles it.
- `tests/unit/`: unit test modules loaded through `#[cfg(test)]` and `#[path]`
  from their production modules; test bodies stay outside the coverage denominator.
  The `*_properties.rs` modules hold the property tests. The tests of `index` and
  `project` are split by topic into `tests/unit/index/` and `tests/unit/project/`,
  which `tests/unit/index.rs` and `tests/unit/project.rs` load together with the
  helpers the topics share.
- `fuzz/`: the `cargo-fuzz` crate with its own workspace and `Cargo.lock`; see
  "Fuzzing".
- `tests/mcp_interface.rs`: integration contract for the public MCP tool catalog,
  its schemas and terminology, the build identity and error semantics.
- The other STDIO behavior of the server is split by topic:
  - `tests/mcp_maven_execution.rs`: `run_maven` and its argument policy, child
    environment, jenv, trust, lifecycle runs, timeouts and serialization;
  - `tests/mcp_test_reports.rs`: request-scoped test reports, report limits and
    credential redaction;
  - `tests/mcp_project_tools.rs`: inspection, trust and symbolic link boundaries,
    effective POM, dependencies, test classes and coverage;
  - `tests/mcp_classpath.rs`: classpath resolution and the scope of the index,
    local repository layouts, reactor outputs and classpath failures;
  - `tests/mcp_class_tools.rs`: class, source and archive tools on indexed JARs,
    the classfile corpus and archive limits;
  - `tests/mcp_project_cache.rs`: reuse, invalidation, refresh and eviction of the
    in-memory project index;
  - `tests/mcp_heavy_work.rs`: overload, cancellation and responsiveness while
    heavy jobs are blocked;
  - `tests/mcp_index_persistence.rs`: the on-disk index cache across processes;
  - `tests/mcp_response_paging.rs`: deferred results, result pages and the
    `output` selector;
  - `tests/mcp_measurements.rs`: the `measure_*` cost tests with their relative
    thresholds.
- `tests/mcp_repository_tools.rs`: STDIO happy path and error or boundary cases of
  each repository and project inspection tool it lists in its header table.
- `tests/support/calls.rs`: the tool call and result assertion helpers that the
  STDIO test targets share.
- `tests/startup.rs`: the table of invalid settings that stop startup; add the
  invalid values of a new variable there.
- `tests/limit_boundaries.rs`: exact-limit and one-over STDIO cases of
  `MAX_RESULTS`, `MAX_SOURCE_BYTES` and `MAX_MAVEN_OUTPUT_BYTES`.
- `tests/scenarios/maven_search.yaml`: human-readable search examples.
- `tests/mcp_scenarios.rs`: scenario interpretation, semantic validation,
  snapshots, and Markdown report generation. It has its own harness
  (`harness = false`, `libtest-mimic`) that makes each scenario a test.
- `tests/snapshots/`: reviewable public MCP response contracts.
- `scripts/`: full verification, Inspector, agent-evaluation, real Maven smoke,
  versioned local installation (`local-install.sh`, tested by
  `tests/local_install.rs`), and multi-project dogfood smoke
  (`dogfood-smoke.sh`, driving the ignored `tests/dogfood_smoke.rs`) entry points.
  Dogfood manifests and results are private and stay outside the repository.
- `scripts/release.sh`, `.github/workflows/release.yml`, `tests/release.rs`:
  native versioned releases (version identity, changelog notes, package and
  archive privacy checks, reproducible archives); see "Releases" in `docs/releases.md`.
- `CHANGELOG.md`: user-facing changes; add an `Unreleased` entry for every
  user-facing change.

## Important Architectural Contracts

- Do not build a complete local repository index at startup. Project-scoped
  repository indexes are created from explicit request context only.
- The on-disk index cache is derived, deletable data: a stored record or classpath is
  reused only when every stamp, identity and setting it was derived from is unchanged,
  writes are single SQLite transactions, damage or incompatibility rebuilds instead of
  failing, and the Maven repository is never written. Bump `INDEX_CACHE_FORMAT` when a
  stored shape or record derivation changes. Integration tests use a private cache per
  `TestServer` and enable persistence only with `support::PERSISTENT_INDEX_CACHE`.
- Request project identity is explicit: every repository- or project-dependent
  MCP request requires an absolute `project_path`, which must canonicalize to a
  directory containing `pom.xml`.
- Multiple project contexts may be interleaved in one STDIO process. Cache,
  runner, and last-test state must be keyed by canonical project root.
- Runner and index validity is shared per project: POM/wrapper/`.mvn` stamps and
  classpath artifact stamps are checked on every request, the tools that run
  caller-selected goals or a lifecycle phase (`run_maven`, `run_maven_lifecycle`
  and `run_maven_test`) invalidate after every run, whatever its outcome, while
  the fixed diagnostic goals (effective POM, dependency tree, classpath) do not,
  only one index build runs per project generation, and a build from an older
  generation must never publish. A build during which the project model or a
  classpath archive changed is discarded; one that only saw reactor class
  directories change is retried once, then published with
  `stale_reactor_outputs` set, and the next request builds it again. An
  incomplete classpath, including a selected
  entry that cannot be indexed, must never produce a cached index; it is an
  explicit error. The one exception is a missing `target/classes` or
  `target/test-classes` of a discovered reactor module, which is not built: it is
  left out, stamped as absent and named in `unbuilt_modules`, while every other
  unindexable entry remains an error. Reactor outputs (JARs and class directories
  below a module `target`) are indexed under the module coordinate, and evicted
  runners or indexes still held by requests stay counted in the memory budget.
- Whatever an index build retains is claimed from that budget before or as it is
  allocated, and compressed cache payloads are claimed while they are held. The
  request that builds an index never waits for its cache write: it runs after
  publication, outside the heavy-job pool.
- An index build hands its cancellation token to its index workers explicitly
  (`blocking::current_token()`): code on a worker thread must not rely on
  `blocking::checkpoint()`, which observes nothing there. What the workers build is
  merged in path order, so the index never depends on `MAX_INDEX_WORKERS`.
- A search that scans a whole index calls `blocking::checkpoint()` in its loops
  and builds result DTOs (`JarSummary` included) only for the results it returns.
- Maven coordinates use the format
  `groupId:artifactId:version[:classifier]`.
- Treat `-sources.jar` artifacts as source archives, not binary class JARs.
- Deduplicate classes from multi-release JARs. Source lookup for inner classes
  must resolve to the enclosing class source. Single-class lookups resolve the
  query to an indexed binary name: the exact spelling first, otherwise the only
  spelling that matches case-insensitively, else an explicit ambiguity error (see
  "Class names and letter case" in `docs/tool-behavior.md`). Class names that differ only in
  letter case are separate classes. Source lookup then selects the sources JAR entry
  through the recorded classfile `SourceFile` attribute before the
  `{outer}.java`/`{outer}.kt` convention (see "Source entry resolution" in
  `docs/tool-behavior.md`).
- Searches are case-insensitive, and `limit` is capped by `MAX_RESULTS`. Keep
  result ordering deterministic so snapshots do not become flaky.
  `search_source` is case-insensitive by default, for substrings and regular
  expressions alike; its `case_sensitive` flag is the explicit opt-out.
- A search with an aggregate read budget over several sources JARs gives every JAR
  a share and passes unused budget on; one large JAR never ends the scan.
- The root of an MCP `outputSchema` must be an object. The public shape of
  list-like responses is `{ "results": [...] }`; do not restore root-level
  arrays.
- No match is a successful empty structured response. Invalid arguments or an
  unknown tool are MCP errors. Do not conceal an actual source-reading failure
  as a missing result.
- `MAX_SOURCE_BYTES` limits source size, and responses must preserve whether
  content was truncated.
- Every archive entry is read through `BoundedEntryReader` with a `take(limit + 1)`
  bound. An archive limit is never a skipped class or JAR: it fails the build or the
  tool call with an invalid-params error that names the archive file (never its
  path), the limit and the observed value.
- Tool handlers return `server::Json<T>` (not rmcp's wrapper), so serialization is
  bounded by `MAX_MCP_RESULT_CACHE_BYTES` before any buffer is built. A complete
  `tools/call` result above `MAX_MCP_RESPONSE_BYTES` is stored in memory for the
  call's canonical project root and replaced by a `deferred_result` marker with a small
  `preview`; results within the limit keep their shape. `serde_json` is built with
  `preserve_order`, so every object serializes in struct declaration order: keep
  summary fields before `build`, and `stdout`/`stderr` last in `MavenRunResult`. Each
  successful page read extends the result's expiry by the TTL, never beyond the
  1800 s maximum lifetime. Maven-backed tools take the `output` selector (`none`,
  `tail` by default, `full`); the selector never changes derived fields.
  `read_tool_result_page` pages must fit the
  limit, cut only at UTF-8 boundaries, and rebuild the stored JSON exactly. Unknown,
  expired, evicted and other-project result IDs share one invalid-params error.
  Stored results never reach logs, disk or the runtime status file.

## Configuration and Local Execution

No startup project or repository path is required. Variables and the optional
Java-selection flag are:

- `MAX_RESULTS`, default: `100`; must be a positive integer.
- `MAX_SOURCE_BYTES`, default: `1048576`; must be a positive integer.
- `MAX_PROJECT_INDEXES`, default: `4`; must be a positive integer. Runners are
  retained at four times this count.
- `MAX_PROJECT_INDEX_BYTES`, default: `1073741824`; must be a positive integer.
  Budget for estimated retained memory of runners, indexes, running builds and
  pending index cache writes.
- `MAX_HEAVY_JOBS`, default: `2`; must be a positive integer. Maximum number of
  heavy index, archive and file jobs that run at the same time. Cache validation
  and the `search_classes` name lookup run on a separate fixed pool.
- `MAX_QUEUED_HEAVY_JOBS`, default: `16`; must be a positive integer. Further heavy
  jobs that wait for a running slot; beyond it new jobs fail with an "overloaded"
  MCP error.
- `MAX_INDEX_WORKERS`, default: the available parallelism, at most `4`; range
  1-64. Threads of one project-index build, which is one heavy job. Each thread
  beyond the first needs its buffers to fit into the free part of
  `MAX_PROJECT_INDEX_BYTES`.
- `MAX_XML_BYTES`, default: `16777216`; range 1-67108864. Largest POM, effective
  POM, JaCoCo or Surefire XML file; larger files fail the request, except test
  reports, which are listed in `report_errors`.
- `MAX_JAR_ENTRIES`, default: `200000`; range 1-1000000. Maximum entries in one
  archive.
- `MAX_INDEX_ENTRIES`, default: `20000000`; range 1-20000000. Central-directory
  entries, including directories, counted during project-index construction.
- `MAX_INDEX_NAME_BYTES`, default: `2147483648`; range 1-2147483648. Bytes of
  file and directory names counted during project-index construction.
- `MAX_JAR_INFLATED_BYTES`, default: `2147483648`; range 1-1099511627776. Bytes
  decompressed from one archive by its indexing or by one tool call.
- `MAX_INDEX_INFLATED_BYTES`, default: `8589934592`; range 1-1099511627776. Bytes
  decompressed from all archives by one project-index build or API comparison.
- `MAX_MAVEN_OUTPUT_BYTES`, default: `1048576`; must be a positive integer.
  Separate limit for Maven stdout and stderr.
- `MAVEN_TIMEOUT_SECONDS`, default: `300`; must be a positive integer. Maximum
  runtime of one Maven child process.
- `MAVEN_EXECUTABLE`, optional absolute path of an executable Maven binary,
  checked at startup; required only when the project has no Maven Wrapper (`mvnw`
  with `.mvn/wrapper/maven-wrapper.properties`). A wrapper without the executable
  bit is an error, never a fallback to this binary.
- `MAVEN_EXECUTION_REPO_PATH`, optional existing writable Maven local repository
  for Maven execution and exact artifact inspection (artifact inspection
  otherwise reads `$HOME/.m2/repository`), given as an absolute path and checked
  at startup.
- `MAVEN_EXECUTION_NETWORK`, default `false`; when `true`, Maven-backed tools omit
  `--offline` and the Maven Wrapper may download its distribution.
- `MAVEN_ALLOW_ARBITRARY_EXECUTION`, default `false`; `true`, `false`, `1` or `0`.
  When `true`, `run_maven` passes its arguments unchanged: nothing is rejected
  and neither `--offline` nor `-Dmaven.repo.local` is added.
- `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST`, optional comma-separated variable names
  or `NAME*` prefixes that Maven and jenv children receive in addition to the
  default ones (see "Native Runtime Security").
- `MAVEN_MCP_CHILD_ENVIRONMENT`, default `allowlist`; `allowlist` or `inherit`.
- `MAX_MCP_RESPONSE_BYTES`, default: `12288`; must be a positive integer large
  enough for a `deferred_result` marker and a one-character page (startup check).
- `MAX_MCP_RESULT_CACHE_BYTES`, default: `67108864`; must be a positive integer.
  Retained-byte budget of stored oversized results and the largest serialized result.
- `MAVEN_TRUSTED_PROJECT_DIRECTORIES`, optional platform path-list of existing
  absolute directory trees. Maven-backed project operations are disabled when
  unset; a canonical `project_path` must be equal to or below one configured
  directory.
- `MAVEN_MCP_INDEX_CACHE`, default `true`; `false` disables the on-disk index cache.
- `MAVEN_MCP_CACHE_DIR`, optional absolute on-disk index cache directory; default
  `$XDG_CACHE_HOME/maven-mcp/index` or `~/.cache/maven-mcp/index`.
- `MAX_INDEX_CACHE_BYTES`, default `1073741824`; must be a positive integer.
- `MAVEN_MCP_RUNTIME_DIR`, optional user-private directory for `maven-mcp stats`
  runtime status files.
- `--jenv`, optional STDIO-server flag that resolves Java per canonical request
  project through `JENV_ROOT/bin/jenv`; `JENV_ROOT` defaults to `$HOME/.jenv` and
  must be absolute when set explicitly.
- `RUST_LOG`, recommended default: `maven_mcp=info`.

Run locally:

```bash
cargo run --locked
```

The binary speaks MCP JSON-RPC on stdout and writes diagnostics to stderr. There
is no port or health endpoint. The process becomes ready without a Maven scan;
requests select trusted Maven projects through `project_path`.

When `--jenv` is enabled, resolve Java before every Maven child from that
request's canonical project root. Ignore inherited `JENV_VERSION` and `JENV_DIR`,
validate the absolute selected home and executable `bin/java`, and modify
`JAVA_HOME`/`PATH` only on the Maven child. When disabled, the Maven child gets
the server's `JAVA_HOME` and `PATH`.

`maven-mcp --version` prints the package version and embedded commit. Install
verified, versioned copies with `scripts/local-install.sh` (`task install:*`);
there are no MCP start/stop tasks because the MCP host owns the lifecycle.

Inspect live host-managed instances without starting MCP transport:

```bash
cargo run --locked -- stats
cargo run --locked -- stats --json
```

## Development Rules

- Keep logic in the appropriate layer: indexing and search in the `index`
  module, protocol adapters and schemas in the `server` module, and process
  startup in the `main` module.
- Use precise domain names, small single-purpose functions, and early
  validation.
- Use deterministic ordering for returned collections and `BTreeMap` for maps
  when needed.
- Propagate expected runtime failures with `Result` and useful
  `anyhow::Context` messages. Do not use `unwrap`/`expect` in production code
  without a proven invariant; focused messages are acceptable in tests.
- Do not log source code, repository contents, secrets, or unnecessarily
  complete local paths. A malformed individual JAR must not stop indexing the
  entire repository when it can be skipped safely.
- Before adding a dependency, check whether the standard library or an existing
  crate already solves the problem. Update and version `Cargo.lock` after a
  dependency change.
- Do not edit generated content under `target/` manually.

Formatting and static analysis:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features --locked -- -D warnings
```

## Documentation Language and Terminology

- English is the primary and authoritative language of every public document:
  `README.md`, this file, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SUPPORT.md`,
  `SECURITY.md`, `CHANGELOG.md`, `docs/`, the `.github/` issue and pull request
  templates, MCP tool and schema descriptions, server instructions, error
  messages, and code comments. Write every change to them in English.
- Translations are optional and not maintained in the repository today. A
  translation may be added only as a separate file that is marked as
  non-authoritative, links to its English source, and is updated or removed in
  the same pull request that changes the source. No public document may depend
  on a translation.
- Use the terms defined under "Terminology" in `README.md` with exactly that
  meaning: native STDIO, `project_path`, canonical project root, trusted
  directory tree, lazy project index, partial result, and deferred result. Do
  not introduce synonyms such as "trusted tree", "opt-in project", "configured
  project", or "startup index". A new shared term is added to that table in the
  same change that first uses it.
- Keep the tool descriptions in `src/server/tools_*.rs` and
  `src/server/result_paging.rs`, the tool list in `README.md`,
  and the guides (including `docs/`) consistent; `tests/mcp_interface.rs` and
  `tests/public_governance.rs` check the shared terms and every relative
  Markdown link.
- Public documents must be complete on their own. Planning notes, private test
  notes, decision records, and workspace data stay outside the repository, are
  never committed or packaged, and are never linked or required as references.

## Checklist for MCP Tool Changes

When adding a tool or changing a public tool contract, update all of the
following together:

1. The request type in `src/server/requests.rs`, the output type, and the tool
   description and annotations in `src/server/tools_index.rs` or
   `src/server/tools_maven.rs`, using the README terminology. A description of a tool that
   returns third-party artifact content says that the content is untrusted.
2. The indexing or search logic and its unit tests.
3. The expected tool-name list and `outputSchema` checks in
   `tests/mcp_interface.rs`, and the behavior and lifecycle checks in the
   `tests/mcp_*.rs` target of the tool's topic.
4. At least one relevant YAML scenario when the behavior can be expressed as a
   user-facing search example.
5. Snapshots, but only after manually reviewing the diff.
6. The tool list in `README.md` and the relevant usage guidance there or in the
   `docs/` document of the topic.

A change to a public response shape is an API change. Document it in
`README.md` or the `docs/` document of the topic.

## Testing

Fast targeted runs:

```bash
cargo test --lib --locked
cargo test --test mcp_interface --locked
cargo test --test mcp_repository_tools --locked
cargo test --test mcp_scenarios --locked
cargo test --test 'mcp_*' --locked
```

`mcp_scenarios` names one test after every scenario `id`, so
`cargo test --test mcp_scenarios --locked -- --exact <id>` runs one scenario; a
failing one does not stop the others. Its report covers the scenarios that ran.

No test file exceeds 2,000 lines: put a new test into the target or unit module
of its topic, and add a new one when none fits.

A test waits for a marker file, a debug log event or a process state, not for a
fixed time; a fixed pause is left only where the server leaves no such trace or
the passing time is what is tested. `support::wait_for_blocked_fifo_readers` and
`support::wait_for_blocked_openers` read the Linux wait channel of the server's
threads (`/proc/<pid>/task/*/wchan`), whose values `wait_for_partner` and
`__break_lease` are kernel function names, not a stable interface: if these waits
time out on a new kernel, check the names first.

A `measure_*` test prints its figures with `-- --nocapture` and either enforces a
threshold relative to another cost of the same run, stated in its doc comment, or
is `#[ignore]`d. Never add an absolute time limit to one.

`cargo test --lib --locked` includes the property tests (`proptest`) of the
declaration-source lexer and descriptor matching, redaction and result paging.
Each property runs a small, bounded number of random cases; set
`PROPTEST_CASES` (for example `PROPTEST_CASES=100000`, best with `--release`)
after changing one of these parsers. No regression seed file is written: keep a
counterexample as an ordinary example test.

The real Maven smoke is opt-in and needs a JDK 17, 21 or 25 and network access
for its first run:

```bash
scripts/real-maven-smoke.sh
```

It runs the `#[ignore]` tests of `tests/real_maven_smoke.rs`, which the gate
compiles but does not execute. `tests/fixtures/real_maven/` is the compiled
two-module JUnit 5 project that they build; its POM files pin every plugin and
library that the offline run may resolve, and the script prepares its repository
again when they change. The scheduled, non-required `Real Maven` workflow
(`.github/workflows/real-maven.yml`) runs the script on JDK 17, 21 and 25; see
"Hosted CI" in `docs/development.md`. Run the smoke after changing how the server invokes
Maven or parses its output and reports.

The complete pre-handoff verification gate is:

```bash
scripts/test-pyramid.sh
```

It runs formatting, warning-as-error Clippy, and every Cargo test target under
`cargo llvm-cov`, then requires at least 80% aggregate Rust line coverage
(unrounded covered/total lines of `src/`, child-process binaries included, no
module exclusions; checked by `scripts/check-coverage.py`). Prerequisites: the
`llvm-tools-preview` component (part of the `rust-toolchain.toml` pin),
`cargo install cargo-llvm-cov --version 0.9.0 --locked`, and `python3`; a
missing tool fails the gate. Reports
are in `target/coverage/` (`html/index.html`, `summary.json`). The
integration, lifecycle, scenario, and snapshot targets all start the production
binary through a real child-process STDIO MCP client.

### Fuzzing

The archive and classfile parsers have `cargo-fuzz` targets in `fuzz/`. They are
run on demand, not by the gate or CI, and need a nightly toolchain
(`rustup toolchain install nightly`) and
`cargo install cargo-fuzz --version 0.13.2 --locked`:

```bash
task dev:fuzz TARGET=preflight_archive -- -max_total_time=60
```

| Target | Input | Runs |
| --- | --- | --- |
| `preflight_archive` | JAR bytes | the central directory preflight |
| `read_jar_index` | JAR bytes | the preflight and the entry index |
| `collect_jar_facts` | JAR or class file bytes | the index facts of the classes and provider descriptors |
| `describe_class` | JAR or class file bytes | the class descriptions of an API comparison |

The seed corpus is `tests/fixtures/classfiles/jars` and `compiled`; new inputs
collect in `fuzz/corpus/<target>` and findings in `fuzz/artifacts/<target>`, both
ignored by Git. Reproduce a finding with
`cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<file>` (prefix
`ASAN_OPTIONS=detect_leaks=0` for the two classfile targets), then keep it as a
unit test. The entry points are `src/index/fuzzing.rs`; `cargo clippy
--all-features` compiles them in the gate.

Two known defects of `cafebabe` 0.9.0 shape the classfile targets:

- It panics on some damaged class files. `parse_class` and the constant pool
  iteration in `collect_jar_facts` turn that into a skipped class, and the targets
  let those panics unwind. A finding that reports "panic in a function that cannot
  unwind" is such a panic outside both places.
- Constant pool entries that refer to each other leak a few hundred bytes per
  parse, so `task dev:fuzz` turns leak detection off for these two targets.

Test modification rules:

- Keep unit test bodies under `tests/unit/`, including index cases in
  `tests/unit/index/`; use a `#[cfg(test)]` path declaration in the production
  module so test code is excluded from coverage without excluding production code.
- Always validate the public protocol through a real child-process STDIO MCP
  client; do not rely only on direct Rust method calls.
- Integration tests must use a temporary fixture repository. They must not
  depend on the developer's `~/.m2` contents or a network port.
- YAML scenario `id` values must be unique and stable because they also become
  test and snapshot names.
- Scenario expectations must target public results through `result_count`,
  partial recursive `contains`, or exact `equals`.
- For intentional snapshot changes, use the `cargo insta review` workflow.
  Never accept a snapshot blindly just to make a test pass.
- The generated human-readable report is
  `target/mcp-test-report/report.md`; inspect it when needed, but do not commit
  it.

Manually inspect MCP behavior with the fixture repository:

```bash
scripts/run-inspector.sh
scripts/run-inspector.sh --cli --method tools/list
```

## Native Runtime Security

- STDIO is the only supported transport; do not add a listening socket or
  daemon lifecycle without a separately approved architecture decision.
- stdout is protocol-only. Logging and diagnostics must remain on stderr.
- Project execution is selected per request through explicit `project_path`, but
  authorization is granted only by `MAVEN_TRUSTED_PROJECT_DIRECTORIES`. Never
  infer trust from the client working directory or the requested path itself.
- The canonical project root must be equal to or nested below a configured
  trusted directory; use component-aware path containment after canonicalizing
  both sides, so symlinks cannot escape the directory tree.
- A reactor module may lie outside the project root: its directory and POM must
  be inside the project root or a trusted directory tree
  (`src/project/reactor_modules.rs`), and its sources, build outputs and reports
  are read there. POM content must not reveal anything about other paths:
  resolve a module path like a request path, and report a symbolic link that
  does not resolve as outside. Read from a module directory only while it still
  resolves to itself or after the model was revalidated.
- Decide trust before reporting anything about a path: resolve a request path
  only with `resolve_trusted_path`, which looks up nothing that is neither
  inside a trusted directory nor on the way to one, and answer every other path
  with `UNTRUSTED_PROJECT`. Do not canonicalize a request path before that.
- After every wait (the permit, jenv, a spawn retry), and immediately before a
  Maven start or a write into the project, require the canonical project root to
  be unchanged. The same holds for the effective POM and classpath outputs, which
  are also checked before they are read or deleted. Another server process may
  run in the same project: classpath file names are unique to a run, and a run
  reads and deletes only its own. Start children with the canonical working
  directory and executable paths.
- One Maven process may run at a time across the whole STDIO server, including
  interleaved trusted project contexts.
- A Maven child must not outlive its server. EOF, SIGINT, SIGTERM and SIGHUP run
  the server's own process-group cleanup. For a killed or crashed server,
  `src/project/orphan_protection.rs` arms two kernel mechanisms in `pre_exec`:
  `PR_SET_PDEATHSIG` (`SIGTERM`, direct child only, with a parent-PID re-check)
  and a lifeline pipe that sends `SIGKILL` to the whole group. There is no
  watchdog process. The parent-death signal follows the spawning thread, so spawn
  Maven only on a thread that lives as long as the child (a Tokio worker thread,
  never a `spawn_blocking` thread that returns before the child ends), and keep
  the `Lifeline` until the run ended: dropping it kills the group. `pre_exec` code
  must be async-signal-safe. Limits: processes that left the group, a group whose
  processes all closed the inherited pipe (only the direct child gets `SIGTERM`),
  processes that changed their user, and the `jenv` child.
- The structured test tools read only the Surefire and Failsafe reports that
  their own run wrote or updated, while holding the Maven permit, and name the
  report set (`surefire` or `failsafe`) of every failure. The lifecycle phases
  stay a closed allowlist (`compile`, `test-compile`, `test`, `verify`).
- Native Maven execution is not a sandbox; plugins and tests run with the local
  user's permissions.
- Maven and jenv children start with a cleared environment plus
  `ChildEnvironment::variables()` (`src/config.rs`): `HOME`, `USER`, `LOGNAME`,
  `PATH`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `JAVA_HOME`, `JAVA_TOOL_OPTIONS`,
  `JDK_JAVA_OPTIONS`, `MAVEN_OPTS`, `MAVEN_ARGS`, `MAVEN_USER_HOME`,
  `MAVEN_CONFIG`, `M2_HOME`, `MAVEN_HOME`, `JENV_ROOT`, `*_PROXY`, `*_proxy`,
  `NO_PROXY`, `no_proxy`, `TERM`, `CI` and the
  `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST` entries.
  `MAVEN_MCP_CHILD_ENVIRONMENT=inherit` is the operator's escape hatch. The
  server-only settings are never passed on. A new child process, and code that
  predicts what a child sees (the wrapper offline check, the classpath identity),
  must use the same function. Widening the default list is a security decision.
- `run_maven` accepts an exact ordered `arguments` array and passes each string
  directly to the shared runner without shell parsing; only NUL bytes are invalid
  OS arguments. Empty arrays and empty strings are valid. Its response is
  `MavenRunResult`, not the lifecycle-specific `MavenLifecycleResult`.
- Every Maven child gets the operator's network and execution-repository
  settings. Without `MAVEN_ALLOW_ARBITRARY_EXECUTION=true`, `run_maven` puts them
  before the caller's arguments and rejects, as invalid params, arguments that
  change the resolution roots, run programs or publish
  (`src/project/argument_policy.rs`). A new spelling that Maven accepts for a
  rejected option or goal is a policy bypass. With the opt-in, the arguments are
  forwarded unchanged.
- While the network is disabled, a Maven Wrapper starts only when it needs no
  download (`src/project/wrapper_distribution.rs`), checked at runner discovery
  and before every start.
- The general tool must retain trust authorization, shared serialization, Java
  selection, timeout, output limits/redaction and process-group cleanup. The
  argument policy is not a sandbox; directory trust authorizes startup and does
  not confine subsequent execution.
- Batch mode, `--no-transfer-progress` and `-Dstyle.color=never` belong to the
  existing structured tools. Output parsers still ignore ANSI sequences.
- EOF, SIGINT, SIGTERM, and SIGHUP must stop the server and every active Maven
  process group without leaving an orphan.
- `MAVEN_TIMEOUT_SECONDS` bounds Maven itself. Once Maven exited, its status is
  final: the output pipes get 2 more seconds, then the process group is killed and
  the result has `output_cut_short`. Keep reading the pipes while Maven runs, and
  keep the captured bytes outside the reader futures, so a pipe that never ends
  cannot discard them.

## Documentation and Handoff

- Update `README.md` or the `docs/` document of the topic when user-visible
  behavior, tools, configuration, or run commands change.
- `README.md` is the short entry document and stays under 800 lines: overview,
  getting started, host configuration, tool list, environment variables,
  troubleshooting and supported platforms. Details go into `docs/`, linked from
  the README: `tool-behavior.md`, `index-lifecycle.md`, `project-execution.md`
  (trust, Maven runs, test reports, redaction, logging), `running.md` (startup,
  runtime statistics, local installation), `releases.md`, `development.md`,
  `platforms.md`, `agent-log-analyzer.md`, `benchmark.md` and
  `dependency-maintenance.md`. The
  crates.io package ships `docs/*.md`; a release archive holds only the README.
- Before handoff, run checks proportionate to the change risk. The mandatory
  final gate for public MCP or broad changes is `scripts/test-pyramid.sh`.
- At the end of every task, after the required verification and before handoff,
  rebuild the release executable with `cargo build --release --locked`. This is
  mandatory even when an earlier command already built or tested another Cargo
  profile.
- Do not commit, push, or accept snapshots without a specific user request.
