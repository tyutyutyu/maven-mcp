# Development

## Taskfile Command Interface

The project provides a modular [go-task](https://taskfile.dev/) command
interface. Running `task` without arguments displays the same functional menu as
`task --list`; development commands intentionally appear only in the complete
list:

```bash
task
task --list
task --list-all
```

Main user workflows:

```bash
task agent-log:analyze INPUT="$HOME/.codex/sessions" -- \
  --format markdown --category maven
task agent-log:discover -- --format terminal

task benchmark:run PROJECT_PATH=/absolute/path/to/maven-project
task benchmark:run PROJECT_PATH=/absolute/path/to/maven-project \
  SPEC=my-benchmark.json OUTPUT=target/custom-results.json ITERATIONS=10 WARMUP=2

task install:candidate
task install:status
task install:promote
task install:rollback

task dogfood:smoke MANIFEST=/private/dogfood.json OUTPUT=/private/dogfood-results

task release:check
task release:check TAG=v0.1.0
task release:notes VERSION=0.1.0
task release:archive                       # OUTPUT=target/dist by default
task release:verify-archive ARCHIVE=target/dist/maven-mcp-0.1.0-x86_64-unknown-linux-gnu.tar.gz
```

The `install` tasks are described in
[Versioned local installation](running.md#versioned-local-installation),
`dogfood:smoke` in [Multi-project dogfood smoke](#multi-project-dogfood-smoke),
and the `release` tasks in [Releases](releases.md#releases). They wrap
`scripts/release.sh`; none of them tags, uploads, or publishes.

The repository includes a default `benchmark.json` specification for common
Maven inspection commands, parameterized with `${PROJECT_PATH}`; the project
must declare `org.slf4j:slf4j-api` on its test classpath for the bundled cases.
`PROJECT_PATH` is required and is passed as `--project-path`
(see [Shell–MCP Benchmark CLI](benchmark.md#shellmcp-benchmark-cli)).

The other benchmark variables can be overridden. Defaults are `SPEC=benchmark.json`,
`OUTPUT=target/benchmark-results.json`,
`MCP_COMMAND=target/debug/maven-mcp`, `ITERATIONS=5`, `WARMUP=1`,
`TIMEOUT_SECONDS=300`, and `MAX_OUTPUT_BYTES=1048576`. Arguments following `--`
are forwarded unchanged by the `agent-log` and `benchmark` tasks.

Development tasks can be invoked directly without cluttering the default
business menu:

```bash
task dev:build
task dev:format
task dev:lint
task dev:test
task dev:verify
task dev:inspector -- --cli --method tools/list
PROMPTFOO_PROVIDER="openai:responses:gpt-5-mini" task dev:agent-eval
```

`dev:verify` runs the complete existing `scripts/test-pyramid.sh` gate. The
Inspector and agent-eval tasks require the Node.js and npm versions pinned in
`.node-version` and `tools/package.json`. They install the locked tools with
`npm ci`, and both launch the MCP binary directly over STDIO.

## Local Development

```bash
cargo test --locked
cargo run --locked
```

Unit tests cover Maven coordinate recognition, search, pagination, classifier
and multi-release JAR handling, source filtering, truncation, and malformed
JARs. Integration tests start the real binary as a child-process STDIO MCP
server and use a real MCP client. They can also be run separately:

```bash
cargo test --test mcp_interface --locked
cargo test --test 'mcp_*' --locked
```

`mcp_interface` holds the public tool catalog and error contract, and the other
`mcp_*` targets cover the server's behavior by topic. Every search scenario of
`tests/scenarios/maven_search.yaml` is a test of its own in `mcp_scenarios`.

The tests also index a checked-in corpus of real compiler output in
`tests/fixtures/classfiles/`: `javac --release 8, 17, 21 and 25` sets (records,
sealed types, nested and anonymous classes, lambdas, generics, annotations,
`module-info`) and a Kotlin set. They check that every corpus class is listed,
described and linked in hierarchy and reference search, and that no class is
skipped. No compiler is needed to run them. After changing a corpus source,
regenerate the class files and JARs with JDK 25 or newer (and `kotlinc` for the
Kotlin set):

```bash
scripts/compile-classfile-corpus.sh
```

See [the corpus README](../tests/fixtures/classfiles/README.md) for its layout.

The integration contract verifies that all project-dependent tools require
`project_path`, Maven-backed operations require a host-configured trusted
directory tree, and execution occurs through a real STDIO MCP client. Each
independent public contract (the tool catalog, each output schema rule, each
error class, and each project tool) is its own test, so a failure names the
broken contract. Lifecycle tests ensure EOF, SIGTERM and SIGHUP stop the process,
EOF and SIGTERM also while index work is blocked, and stdout contains JSON-RPC
only.

There are four separate verification levels:

| Level | Command | When | Network, credentials |
| --- | --- | --- | --- |
| Deterministic gate | `scripts/test-pyramid.sh` | before every handoff and in the required `verify` check | none; synthetic fixtures and fake Maven wrappers, no Maven, JDK or `~/.m2` |
| Real Maven smoke | `scripts/real-maven-smoke.sh` | on demand, and weekly in the non-required `Real Maven` workflow | network once to prepare a pinned Maven, plugins and test libraries; then offline |
| Multi-project dogfood smoke | `scripts/dogfood-smoke.sh` | on demand, with an installed binary | the user's own trusted Maven projects, JDK and Maven repository |
| Agent eval | `scripts/run-agent-eval.sh` | only when separately decided | a model provider account; usually paid |

The gate runs neither the smokes nor the agent eval, and its result does not
cover them.

Run the complete test pyramid—unit tests, real child-process STDIO MCP
integration and lifecycle tests, YAML scenarios, JSON snapshots, and a Markdown
report—with one command:

```bash
scripts/test-pyramid.sh
```

The gate also measures Rust line coverage of the production code and fails
below 80%. The metric is covered lines divided by all measurable lines across
`src/` (including the binaries under `src/bin/`), checked on the unrounded
value. Every Cargo test target contributes, including the tests that start the
production binaries as child processes; `cargo-llvm-cov` instruments those
binaries. The gate clears previous coverage data before each test run so only
the current run contributes to the result. Dependencies and files under `tests/`
are not counted, and no production module is excluded. Unit test modules live
under `tests/unit/` and are included through `#[cfg(test)]` declarations in their
production modules, so their test bodies also stay outside the denominator.
Prerequisites (no silent
skip; the script stops with a message if they are missing):

```bash
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --version 0.9.0 --locked
```

`python3` is also required. The reports are written to:

```text
target/mcp-test-report/report.md
target/coverage/html/index.html
target/coverage/summary.json
```

Branch coverage is not measured: `cargo llvm-cov --branch` requires a nightly
Rust toolchain, and the project pins stable Rust. The `branches` totals in
`summary.json` are therefore zero; they are not a branch coverage result.

### Real Maven Smoke

The deterministic fixtures are complemented by an opt-in smoke test that runs a
real Apache Maven:

```bash
scripts/real-maven-smoke.sh            # prepare once, then run offline
scripts/real-maven-smoke.sh --prepare  # only prepare, without running the tests
scripts/real-maven-smoke.sh --refresh  # re-download and re-prepare first
```

It pins Apache Maven `3.9.9` (verified by SHA-512), `maven-dependency-plugin`
`3.8.1` and `maven-help-plugin` `3.5.1`, and accepts a JDK with major version
17, 21 or 25 from `JAVA_HOME` or `PATH` (with jenv: `jenv exec
scripts/real-maven-smoke.sh`). Prerequisites are `curl`, `sha512sum`, `tar` and
Cargo. A one-time online step resolves the pinned plugins and the dependencies
of the compiled project into `target/real-maven-smoke/` with an empty
`<settings/>` file; it runs again when the script or one of that project's POM
files changes. Each run then copies that repository into a temporary directory,
adds synthetic artifacts, and runs Maven offline, never reading `~/.m2` or the
user's Maven settings or `~/.mavenrc`.

The ignored Cargo tests in `tests/real_maven_smoke.rs` check that real Maven
reproduces the versioned `tests/fixtures/dependency_tree.txt` capture and that
the server's dependency, classpath, class search and effective-POM tools work
against real Maven over STDIO, including that the `build` classpath omits a
`test` scope dependency that the `test` classpath includes, and that a
multi-module project whose sibling SNAPSHOT is not built is indexed offline
without a `target/` directory being created, and that the sibling is indexed
after `compile`. A synthetic reactor of 40 modules with 250 dependencies each, whose
classpaths exceed `MAX_MAVEN_OUTPUT_BYTES`, checks that the classpath and the
index are still built, also when `.mvn/maven.config` forces colored output.

They also build the two-module project in `tests/fixtures/real_maven/`, which
uses JUnit 5 (`@Nested` and `@ParameterizedTest`), Surefire and JaCoCo and has
one test that fails on purpose. On it they check the structured results of
`run_maven`, `get_maven_classpath`, `run_maven_lifecycle` with `verify`,
`get_jacoco_coverage`, `get_jacoco_coverage_gaps`, `list_maven_test_classes` and
`run_maven_test`. Every tool call of these tests on the server, with its result,
is written to `target/mcp-test-report/real-maven-smoke.md`.

`target/real-maven-smoke/` is a local
cache; do not commit it.

### Multi-project dogfood smoke

The opt-in dogfood smoke runs an installed binary against real Maven projects
that you choose and trust:

```bash
scripts/dogfood-smoke.sh --manifest /private/dogfood.json --output /private/dogfood-results
scripts/dogfood-smoke.sh --manifest /private/dogfood.json --output /private/dogfood-results \
  --binary "$HOME/.local/share/maven-mcp/stable/maven-mcp"
```

The binary defaults to `<install root>/candidate/maven-mcp` and must not be a
build output inside the source worktree. The manifest and the output directory
must be outside the repository; both are private, so never commit or package the
project list, paths, logs or results. Manifest format:

```json
{
  "schema_version": 1,
  "server_arguments": ["--jenv"],
  "server_environment": { "MAVEN_EXECUTION_REPO_PATH": "/private/maven-repository" },
  "reuse_repetitions": 10,
  "projects": [
    {
      "id": "single",
      "layout": "single_module",
      "path": "/absolute/path/to/project",
      "class_query": "org.slf4j.Logger",
      "source_class": "org.slf4j.Logger",
      "focused_test": { "test_class": "com.example.FooTest" }
    },
    {
      "id": "reactor",
      "layout": "multi_module",
      "path": "/absolute/path/to/reactor",
      "class_query": "org.slf4j.Logger",
      "lifecycle": { "phase": "compile", "module": "core", "also_make": true }
    }
  ]
}
```

Each project gets a freshly started STDIO server (no cache from earlier
projects; the [persistent index cache](index-lifecycle.md#persistent-index-cache) is off unless the
manifest's `server_environment` sets `MAVEN_MCP_INDEX_CACHE`) whose
`MAVEN_TRUSTED_PROJECT_DIRECTORIES` is exactly that project. The
ignored Cargo test `tests/dogfood_smoke.rs` checks `initialize` (the reported
`serverInfo.version` must equal the binary's installation id), `tools/list`,
`inspect_maven_project` against the declared layout, the cold first
`search_classes` (classpath resolution plus index build), `reuse_repetitions`
cached repeats, `index_stats`, `get_class_source`, `get_dependency_tree`, the test
`get_maven_classpath`, `get_effective_pom`, the Maven and JDK versions through
`run_maven --version`, `list_maven_test_classes`, and the optional focused test
(`run_maven_test`) and lifecycle phase (`run_maven_lifecycle`). It records each
step's result and duration plus the server RSS after initialization, after the
cold query, and at the end (current and peak) in
`<output>/dogfood-<id>-<unix ms>.json`, then fails if any step failed.
Structured tools run offline unless `MAVEN_EXECUTION_NETWORK=true` is in
`server_environment`, so prepare the projects' dependencies first. Native Maven
execution is not a sandbox: plugins and tests run with your permissions.

### Hosted CI

GitHub Actions runs the same verification gate in the `Verify` workflow
(`.github/workflows/verify.yml`) for pushes to `main` and pull requests targeting
`main`. Every job uses the committed `Cargo.lock` and installs the Rust
toolchain pinned in `rust-toolchain.toml`, except `MSRV`:

- `Gate (x86_64-unknown-linux-gnu)` runs `cargo deny` and
  `scripts/test-pyramid.sh`, including the same 80% line coverage gate. The
  `target/coverage/` report is uploaded as the `rust-coverage-report` artifact
  even when the gate fails.
- `Platform (<target>)` builds the release binary natively for every
  [supported target](../README.md#supported-platforms) and checks it with
  `scripts/check-linux-binary.sh`. On `aarch64-unknown-linux-gnu`, it also runs
  every Cargo test target.
- `MSRV` runs `cargo check --locked --all-targets --all-features` with the
  `rust-version` from `Cargo.toml`.
- `Node tools` installs the pinned Node.js, runs `npm ci` for the locked tools,
  and lists the server's tools through the MCP Inspector CLI. No model provider
  is called.
- `verify` passes only when every job above passed. It is the required status check.

The `Verify` workflow has read-only repository permissions, does not persist
checkout credentials, and uses no dependency cache.

The `Real Maven` workflow (`.github/workflows/real-maven.yml`) runs the
[real Maven smoke](#real-maven-smoke) every Monday at 04:43 UTC and on demand
(`workflow_dispatch`), with Apache Maven `3.9.9` on Temurin JDK 17, 21 and 25.
It does not run for pushes or pull requests and is not a required check, so its
failures never block a merge. It has read-only repository permissions, and it
caches `target/real-maven-smoke/` (the pinned Maven and the plugin repository).

To read a failed run, open the `Real Maven smoke (JDK <major>)` job; the other
JDKs run to the end as well. A failure in `Prepare Maven and the plugin
repository` is a download problem or a broken pin. A failure in `Run the real
Maven smoke` names the failed test and assertion in the log. The
`real-maven-smoke-jdk-<major>` artifact (kept for 14 days) holds
`real-maven-smoke.md`, with every tool call, its arguments and its result,
including the Maven output; the last entry is usually the one that the failed
assertion read. To reproduce, run `scripts/real-maven-smoke.sh` with the same
JDK.

A pushed `v<version>` tag starts the separate `Release` workflow
(`.github/workflows/release.yml`), which runs this complete `Verify` workflow
first and then builds and publishes the release (see
[Creating a release](releases.md#creating-a-release)). Only its `prepare`, `artifacts`, and
`publish` jobs get write access to repository contents, and only `publish`
uses the `release` environment and its crates.io token.

The active default-branch ruleset requires a pull request and a successful,
up-to-date `verify` check before merging. It requires zero approving reviews for
the single-maintainer workflow, blocks deletion and force pushes, and requires
linear history. Use a short-lived branch, open a pull request to `main`, wait
for `verify`, then squash merge. The repository deletes the branch after merging.

### Dependency Maintenance

Renovate opens grouped update pull requests, including the pinned Rust
toolchain, Node.js version, and locked npm tools. The required `verify` check runs
`cargo deny` for advisories, licenses and sources on every pull request and push
to `main`; the `Dependency policy` workflow also scans daily. See
[docs/dependency-maintenance.md](dependency-maintenance.md) for the policy,
exception register and alert handling.

### Agent and LLM Evaluation

Above the deterministic Rust test pyramid, a separate, optional Promptfoo
evaluation checks whether an MCP-capable model selects the correct tool and essential
arguments for positive, ambiguous, and no-result natural-language requests, and
then avoids inventing artifacts, versions, JARs, or classes absent from the
fixture.

```bash
export PROMPTFOO_PROVIDER="openai:responses:gpt-5-mini"
export OPENAI_API_KEY="..." # or the standard environment secret for your provider
scripts/run-agent-eval.sh
```

The script runs the Promptfoo version locked in `tools/package-lock.json`, regenerates a marker-protected,
request-scoped project fixture under `target/promptfoo/fixture` from Rust,
configures its trusted directory tree and local execution repository, and
passes the generated absolute `project_path` to every MCP request. Promptfoo
starts the local server over STDIO, runs the evaluation with caching disabled,
and exits non-zero on a failed test.
The reviewable HTML is written to `target/promptfoo/report.html`, and the complete
machine-readable JSON to `target/promptfoo/results.json`. The provider/model is
configured only through `PROMPTFOO_PROVIDER`, while authentication comes from
the provider's standard environment variable; never put secrets in YAML. The
report may contain complete model output, configuration and local paths, so
keep it local: do not commit it, attach it to issues or pull requests, or
upload it as a CI artifact.

Neither `scripts/test-pyramid.sh` nor the `Verify` workflow runs this evaluation;
only the offline check of its configuration file is part of the gate. It calls
a real, usually paid model provider, so run it only when that cost is
intentionally accepted. Without `PROMPTFOO_PROVIDER`, or without Node.js of the
pinned major version and exactly the pinned npm version, the script stops with
exit code 2 before building anything.

Start MCP Inspector with the fixture repository:

```bash
scripts/run-inspector.sh
```
