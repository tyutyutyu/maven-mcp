# Maven MCP

A native MCP server written in Rust for request-scoped Maven project inspection.
An MCP host such as Claude Code, Codex, GitHub Copilot, Cursor or VS Code starts
the binary as a child process and communicates with it exclusively over STDIO. Startup does not scan
`~/.m2/repository` and does not require a preselected project.

## Documentation

This README is the primary user documentation. Every public document of the
project is written in English, which is the authoritative language; see
[Documentation language](#documentation-language).

- [Getting started](#getting-started): install a release and connect an MCP host.
- [Host configuration](#host-configuration): Claude Code, Codex CLI, GitHub
  Copilot CLI, Cursor and VS Code.
- [Architecture and security model](#architecture-and-security-model): how the
  server runs, what it trusts, and what it does not protect against.
- [Terminology](#terminology): the shared terms of this README, the MCP tool
  descriptions, and the guides.
- [Features](#features), [Tool behavior](docs/tool-behavior.md),
  [Index lifecycle](docs/index-lifecycle.md#index-lifecycle) and
  [Oversized results and paging](docs/tool-behavior.md#oversized-results-and-paging):
  the tools and their results.
- [Opt-in Project Execution](docs/project-execution.md#opt-in-project-execution)
  and
  [Redaction and data minimization](docs/project-execution.md#redaction-and-data-minimization):
  the trust boundary and data handling.
- [Environment Variables](#environment-variables) and
  [Troubleshooting](#troubleshooting): configuration and diagnosis.
- [Supported Platforms](#supported-platforms) and
  [Platform support details](docs/platforms.md): where the server runs.
- [Running and installing the server](docs/running.md): native startup, runtime
  statistics, and versioned local installation.
- [Releases](docs/releases.md#releases): versioning, compatibility, support,
  upgrades, and the release process.
- [Agent Log Analyzer CLI](docs/agent-log-analyzer.md) and
  [Shell–MCP Benchmark CLI](docs/benchmark.md): the two companion commands.
- [Local Development](docs/development.md#local-development): Task commands, test
  commands and verification levels.
- Project governance: [CONTRIBUTING.md](CONTRIBUTING.md),
  [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), [SUPPORT.md](SUPPORT.md),
  [SECURITY.md](SECURITY.md), and [CHANGELOG.md](CHANGELOG.md).
- Contributor reference: [AGENTS.md](AGENTS.md) (architecture contracts and
  development rules for human contributors and coding agents) and
  [docs/dependency-maintenance.md](docs/dependency-maintenance.md).

The documents under `docs/` ship with the repository and the crates.io package. A
release archive holds only this README of them; read them on
[GitHub](https://github.com/tyutyutyu/maven-mcp/tree/main/docs).

## Getting started

These steps take you from a published release archive to an MCP host that starts
`maven-mcp` by itself over STDIO. You never start, stop or expose the server: there
is no daemon, port, URL, Docker image or Compose file. The host starts the binary
when a session needs it and stops it when the session ends.

Releases are published on the
[GitHub Releases](https://github.com/tyutyutyu/maven-mcp/releases) page (see
[Releases](docs/releases.md#releases)). If that page lists no release yet, no version has been
published. In that case, build and install a commit-identified binary from a source
checkout (see [Versioned local installation](docs/running.md#versioned-local-installation)), then
continue at step 3 with `<root>/stable/maven-mcp` as the binary path.

1. **Check the prerequisites.**
   - Linux on `x86_64` or `aarch64` with glibc 2.34 or newer and a mounted `/proc`
     (see [Supported Platforms](#supported-platforms)), plus `curl`, `sha256sum`
     and `tar`.
   - A JDK that your project builds with. Maven needs either the project's
     Maven Wrapper (an executable `mvnw` plus
     `.mvn/wrapper/maven-wrapper.properties`) or an installed Maven, passed as the
     absolute path in `MAVEN_EXECUTABLE`.
   - An MCP host that starts STDIO servers, for example one of the hosts under
     [Host configuration](#host-configuration).

2. **Download, verify and install the archive.** Set `version` to the newest
   release, without the leading `v`, and `target` to your architecture:

   ```bash
   cd "$(mktemp -d)"
   version=0.1.0                      # the release to install
   target=x86_64-unknown-linux-gnu    # or aarch64-unknown-linux-gnu
   archive="maven-mcp-${version}-${target}.tar.gz"
   url="https://github.com/tyutyutyu/maven-mcp/releases/download/v${version}"
   curl -fLO "${url}/${archive}" -fLO "${url}/${archive}.sha256"
   sha256sum --check "${archive}.sha256"

   releases="${XDG_DATA_HOME:-$HOME/.local/share}/maven-mcp/releases"
   mkdir -p "${releases}"
   tar -xzf "${archive}" -C "${releases}"
   "${releases}/maven-mcp-${version}-${target}/maven-mcp" --version
   ln -sfn "maven-mcp-${version}-${target}" "${releases}/current"
   "${releases}/current/maven-mcp" --version
   ```

   `sha256sum --check` must print `OK`. Both `--version` calls must print
   `maven-mcp <version> (commit <40-hex commit>)`. From now on, the host command is
   the absolute path of `${releases}/current/maven-mcp`, for example
   `/home/<user>/.local/share/maven-mcp/releases/current/maven-mcp`. Each version
   keeps its own directory, so [upgrades and rollbacks](docs/releases.md#upgrade-and-rollback) only
   move the `current` symlink.

3. **Choose the trusted directory tree and prepare the project.** Pick an existing
   absolute directory that contains the Maven projects the agent may use, for
   example `/home/<user>/work/trusted-projects`. It becomes
   `MAVEN_TRUSTED_PROJECT_DIRECTORIES` in the host configuration. Without it, every
   project tool is refused (see [Opt-in Project Execution](docs/project-execution.md#opt-in-project-execution)).
   Every tool call names its project by `project_path`: the absolute directory of
   the root `pom.xml`, inside that trusted directory tree. The Maven tools run
   Maven offline by default, so fill the local Maven repository once
   while you are online, from the project directory:

   ```bash
   cd /home/<user>/work/trusted-projects/my-service
   ./mvnw -B dependency:go-offline dependency:sources
   ```

   Use `mvn` instead of `./mvnw` when the project has no wrapper.
   `dependency:sources` downloads the `-sources.jar` files that the source tools
   read; skip it if you do not need sources. If you prefer that Maven downloads
   missing artifacts when it needs them, set `MAVEN_EXECUTION_NETWORK=true` in the
   host configuration instead.

4. **Configure the MCP host.** Add the project-level configuration of
   [Claude Code](#claude-code-project-configuration),
   [Codex](#codex-project-configuration),
   [GitHub Copilot CLI](#github-copilot-cli-configuration),
   [Cursor](#cursor-project-configuration) or
   [VS Code](#vs-code-workspace-configuration) to the repository you open the
   agent in. Set `command` to the absolute binary path from step 2 and
   `MAVEN_TRUSTED_PROJECT_DIRECTORIES` to the trusted directory tree from step 3.
   The examples pass `--jenv`; keep it only if you select Java versions with jenv
   (see
   [Request-scoped jenv Java selection](docs/project-execution.md#request-scoped-jenv-java-selection)).
   Without it, Maven uses the Java environment that the host passes to the
   server; the host sections say which variables that includes.

5. **Verify the connection.** In Claude Code and Codex, `claude mcp list` or
   `codex mcp list`, run in the configured repository, must list `maven-mcp`.
   Copilot CLI loads the workspace server when a session starts in a trusted
   folder. For Cursor and VS Code, see their sections under
   [Host configuration](#host-configuration). Start a new agent session in that
   repository and ask, for example:

   > Use the maven-mcp `inspect_maven_project` tool with `project_path`
   > `/home/<user>/work/trusted-projects/my-service`, then use `search_classes`
   > for `RestController`.

   `inspect_maven_project` answers at once, because it reads only the POMs. The
   first `search_classes` call of a project resolves the classpath through Maven
   and builds the project index. That takes seconds to a few minutes, depending
   on the size of the classpath. Later calls reuse the index, and a new host
   session reuses the [persistent index cache](docs/index-lifecycle.md#persistent-index-cache). If a step
   fails, see [Troubleshooting](#troubleshooting).

## Architecture and security model

- **Native STDIO.** The MCP host starts `maven-mcp` as a child process, speaks
  MCP JSON-RPC with it over stdin and stdout, and stops it when the session
  ends. stdout carries only protocol messages; diagnostics go to stderr. There
  is no port, daemon, container image, or manual server lifecycle. EOF, SIGINT,
  SIGTERM, and SIGHUP stop the server together with every running Maven process
  group; a server that is killed or crashes does not leave Maven running either,
  within the limits in
  [Maven processes after an abrupt server end](docs/project-execution.md#maven-processes-after-an-abrupt-server-end).
- **Request-scoped projects.** Startup reads only the environment: it scans no
  Maven repository and selects no project. Every tool call names its project
  through `project_path`, which the server resolves to the canonical project
  root. Several projects can be used in one process; caches, Maven runners, the
  last focused-test results, and stored oversized results are keyed by the
  canonical project root, so one project's data never answers another
  project's request.
- **Trust boundary.** Only the host grants trust, through
  `MAVEN_TRUSTED_PROJECT_DIRECTORIES`. A canonical project root must be inside
  one of these trusted directory trees; both sides are canonicalized first, so
  a symlink cannot escape a tree. Trust is decided before anything else about
  the path is reported, and it is checked again immediately before Maven starts.
  Neither the requested path nor the client's working directory grants trust.
  [Reactor modules](docs/tool-behavior.md#reactor-modules) may lie outside the project root, but only
  inside a trusted directory tree.
  Without the variable, every project tool is refused (see
  [Opt-in Project Execution](docs/project-execution.md#opt-in-project-execution)).
- **Lazy project index.** The first index-dependent request of a project builds
  its index from that project's Maven classpath only; artifacts elsewhere in the
  local Maven repository are never searched. Later requests reuse the index
  while its stamps are unchanged (see [Index lifecycle](docs/index-lifecycle.md#index-lifecycle)). A
  multi-module project with [unbuilt sibling modules](docs/tool-behavior.md#unbuilt-sibling-modules),
  such as a fresh clone, is indexed without their classes; the responses name
  them in `unbuilt_modules`. The
  [persistent index cache](docs/index-lifecycle.md#persistent-index-cache) is derived, deletable data,
  and the server never writes the local Maven repository itself.
- **Maven execution.** At most one Maven process runs at a time across the
  server. Every run uses the host's network and local repository settings
  (offline by default), and has a timeout, output limits, redaction, and
  process-group cleanup. `run_maven` rejects arguments that change the
  resolution roots or run programs unless the host sets
  `MAVEN_ALLOW_ARBITRARY_EXECUTION=true`. Maven execution is not a sandbox:
  plugins and tests run with the local user's permissions and can reach files
  and networks outside the trusted project (see
  [Arbitrary Maven goals and arguments](docs/project-execution.md#arbitrary-maven-goals-and-arguments)).
- **Bounded, honest results.** Size and count limits bound every response. A
  partial result says so through its `incomplete` or `truncated` field instead
  of looking complete, and a result too large for one MCP response is paged
  (see [Oversized results and paging](docs/tool-behavior.md#oversized-results-and-paging)).
- **Data minimization.** Maven output and diagnostics are redacted, and logs
  never quote requests, source code, paths, or error messages (see
  [Redaction and data minimization](docs/project-execution.md#redaction-and-data-minimization) and
  [Debug logging](docs/project-execution.md#debug-logging)).

Report suspected vulnerabilities privately as described in
[SECURITY.md](SECURITY.md); it also lists what is in and out of scope.

## Terminology

The README, the MCP tool descriptions, and the guides use these terms with one
meaning each:

| Term | Meaning |
| --- | --- |
| native STDIO | The only transport: the MCP host starts the native `maven-mcp` binary as a child process and exchanges MCP JSON-RPC over its stdin and stdout. |
| `project_path` | The request argument that names a project: the absolute directory of the root `pom.xml` (the reactor root of a multi-module build). |
| canonical project root | `project_path` after symlinks and relative components are resolved. Caches, runners, test results, and stored results are keyed by it. |
| trusted directory tree | One directory configured in `MAVEN_TRUSTED_PROJECT_DIRECTORIES` together with everything below it. A canonical project root must be equal to or below one of them. |
| lazy project index | The per-project index of classpath JARs, sources, and classfile facts. It is built by the first index-dependent request (the first query) of a canonical project root, never at startup; a request that has to build it is a cold request. |
| partial result | A successful result that limits or unbuilt reactor modules stopped from being complete, marked by `incomplete: true`, `truncated: true` or a non-empty `unbuilt_modules`. An empty partial result does not prove that something is absent. |
| deferred result | A complete result too large for one MCP response, replaced by a `deferred_result` marker and read with `read_tool_result_page`. It is not a partial result. |

### Documentation language

English is the primary and only maintained language of the public
documentation: this README and the documents under `docs/`, the governance and
contributor guides, the changelog, the issue and pull request templates, and the
MCP tool descriptions.
Translations are not maintained in this repository. The rules for keeping the
language and terminology consistent are in
[AGENTS.md](AGENTS.md#documentation-language-and-terminology).

## Features

Every repository- or project-dependent MCP tool requires a `project_path`
argument containing an absolute Maven project root with `pom.xml`. The server
canonicalizes the path per request; Maven-backed operations accept it only when
it is inside a host-configured trusted directory tree, never because of the
client's current working directory.

The server exposes the following MCP tools:

- `index_stats` – statistics for the request-scoped project index, including
  [`skipped_classes`](docs/tool-behavior.md#skipped-class-files),
  [`duplicate_entries` and `unaddressable_entries`](docs/tool-behavior.md#jar-shapes-and-entry-names) and
  [`stale_reactor_outputs`](docs/index-lifecycle.md#changes-while-an-index-is-built).
- `search_classes` – returns every containing JAR for a partial or fully
  qualified class name.
- `search_jars` – searches JARs by coordinate, artifact, version, filename, or
  relative path.
- `search_jar_entries` – searches file and class entries inside JARs, optionally
  restricted to one JAR.
- `list_jar_classes` – paginated class listing for a selected JAR.
- `get_class_source` – reads Java/Kotlin source from the associated
  `-sources.jar` by fully qualified class name and optional JAR or version; the
  entry is found through the classfile `SourceFile` attribute (see
  [Source entry resolution](docs/tool-behavior.md#source-entry-resolution)).
- `describe_class` – reads classfile hierarchy, modifiers, generic signatures,
  constructors, methods, fields, and annotations without a sources JAR, using a
  `public` or `all` view (see
  [Class descriptions](docs/tool-behavior.md#class-descriptions)).
- `get_jar_entry` – reads one exact entry from one exactly selected JAR;
  distinguishes UTF-8 text from binary bytes and reports size and truncation.
- `get_artifact_pom` – returns parent, packaging, properties, dependencies,
  dependency management, and BOM imports from the local POM of an exact Maven
  coordinate, without resolving the project classpath.
- `diagnose_artifact` – summarizes the POM, binary, classifier, checksum,
  `.lastUpdated`, repository, and corrupt-JAR state of a local artifact without
  resolving the project classpath or exposing absolute paths. Each binary JAR
  that can be read within the archive limits reports
  `skipped_oversized_classes`, its class files above `MAX_SOURCE_BYTES`. A JAR
  whose manifest exceeds a decompression limit fails the call with an error that
  names the archive file.
- `search_class_members` – searches classfile metadata by method, field, or
  annotation name, with an optional JAR filter.
- `search_type_hierarchy` – finds direct or transitive implementations and
  descendants of interfaces and base classes, including relationship type,
  depth, and hierarchy path. A prebuilt parent-to-child
  index serves the walk, so deep or wide hierarchies need no repeated fact
  scans; a class reached through two parents is reported once per parent, and
  cycles end.
- `search_class_references` – searches inbound or outbound class, field, and
  method references from the classfile constant pool; a result is a reference,
  not proof of a runtime call site.
- `compare_artifact_api` – compares the public/protected API of two exact local
  versions of the same artifact at class, member, superclass, and interface
  levels; see [API changes](docs/tool-behavior.md#api-changes).
- `search_jar_content` – searches manifests, `META-INF/services/*`, and UTF-8
  text and configuration entries inside JARs (see
  [Content and source search](docs/tool-behavior.md#content-and-source-search)).
- `search_source` – searches Java/Kotlin sources from local source artifacts by
  substring or regular expression, with line numbers and bounded context;
  `incomplete` is `true` whenever any part of a source was not searched (see
  [Content and source search](docs/tool-behavior.md#content-and-source-search)).
- `get_declaration_source` – returns a focused source excerpt for a class, field,
  or method; overloads are selected by their JVM descriptor, and a declaration
  whose source cannot be proven is reported in `unresolved` (see
  [Declaration source slices](docs/tool-behavior.md#declaration-source-slices)).
- `get_declaration_doc` – returns the Javadoc or KDoc comment of a class, field,
  or method, addressed like `get_declaration_source`; without a sources artifact
  a class is documented by its Javadoc artifact page (see
  [Declaration documentation](docs/tool-behavior.md#declaration-documentation)).
- `search_providers` – returns structured Java ServiceLoader, JPMS
  `uses`/`provides`, `spring.factories`, and Spring `.imports` provider
  declarations.
- `list_artifact_versions` – lists locally available versions of an artifact,
  with an optional `groupId` filter.
- `read_tool_result_page` – returns the next bounded page of a tool result that
  was too large for one MCP response and came back as a `deferred_result`
  marker (see [Oversized results and paging](docs/tool-behavior.md#oversized-results-and-paging)).

Every response built from the project index, also that of
`refresh_maven_project`, has an optional `unbuilt_modules` field: the selectors
of the reactor modules that are not built, so the index lacks their classes and
resources. It is omitted when empty. While it is present, `search_source` and
`search_jar_content` also report `incomplete: true`. Build the modules, for
example with `run_maven_lifecycle` and `compile`, and the next request indexes
them (see
[Unbuilt sibling modules](docs/tool-behavior.md#unbuilt-sibling-modules)).

Project inspection and execution use the same request `project_path`:

- `inspect_maven_project` – models the root project, Maven Wrapper, and recursive
  reactor modules (see [Reactor modules](docs/tool-behavior.md#reactor-modules)). Its
  `maven_executable_kind` field says what runs Maven (see
  [Maven executable selection](docs/project-execution.md#maven-executable-selection)).
- `refresh_maven_project` – explicitly refreshes one project: drops its cached
  model and index, abandons a running index build, re-reads the POMs, wrapper and
  Maven configuration, and rebuilds the index (see [Explicit refresh](docs/index-lifecycle.md#explicit-refresh)).
- `run_maven` – runs Maven phases, plugin goals and options from an exact
  argument list, returning execution status and bounded, redacted output;
  arguments that change the resolution roots or run programs need
  `MAVEN_ALLOW_ARBITRARY_EXECUTION=true`.
- `run_maven_lifecycle` – runs the allowlisted `compile`, `test-compile`,
  `test`, or `verify` lifecycle (the `phase` values are `compile`,
  `test_compile`, `test` and `verify`). Each `reactor_summary[].status` is one of
  `success`, `failure` or `skipped`; `test` and `verify` also return
  [structured test results](docs/project-execution.md#test-reports).
- `list_maven_test_classes`, `run_maven_test`,
  `get_last_maven_test_failures` – test class listing (see
  [Test class listing](docs/project-execution.md#test-class-listing)), focused unit (Surefire) and
  integration (Failsafe) test execution and structured failures (see
  [Test reports](docs/project-execution.md#test-reports)).
- `get_effective_pom`, `get_dependency_tree`, `get_maven_classpath` – structured
  project and dependency diagnostics resolved by Maven.
- `explain_dependency_resolution` – ties selected and omitted dependency
  versions to modules and complete paths, marking `direct`, `nearest`,
  `dependency-management`, `conflict`, or `duplicate` mediation. A malformed
  dependency line gives a result, not an MCP error: `status: "invalid"`,
  `incomplete: true` and `error`, with the parsed lines still explained.
- `get_jacoco_coverage`, `get_jacoco_coverage_gaps` – read-only summaries of
  existing JaCoCo XML reports and the least-covered classes; these tools do not
  start a Maven process. See [Coverage reports](docs/project-execution.md#coverage-reports).

List-like tools use an MCP-compatible structured root object:
`{ "results": [...] }`.

## Host configuration

Every host starts the same native STDIO command with the same arguments and
environment variables; only the configuration file and its keys differ. Use
absolute paths, and replace `<user>`.

### Claude Code project configuration

Add `.mcp.json` to the root of the repository that you open Claude Code in:

```json
{
  "mcpServers": {
    "maven-mcp": {
      "type": "stdio",
      "command": "/home/<user>/.local/share/maven-mcp/releases/current/maven-mcp",
      "args": ["--jenv"],
      "env": { "MAVEN_TRUSTED_PROJECT_DIRECTORIES": "/home/<user>/work/trusted-projects" }
    }
  }
}
```

An interactive session asks you to approve a project server before it uses it;
until then, `claude mcp list` shows it as `Pending approval`. A non-interactive
`claude -p` run loads it without asking. Claude Code passes its own environment
to the server, together with the `env` entries, so the server inherits
`JAVA_HOME` and `PATH` from the shell that started Claude Code. No tool timeout is
needed; if you set `MCP_TOOL_TIMEOUT` below `MAVEN_TIMEOUT_SECONDS`, add
`"timeout": 300000` (milliseconds) to the server entry.

Alternatively, register it as a user server:

```bash
claude mcp add --scope user \
  --env MAVEN_TRUSTED_PROJECT_DIRECTORIES=/home/<user>/work/trusted-projects \
  --transport stdio \
  maven-mcp -- /home/<user>/.local/share/maven-mcp/releases/current/maven-mcp --jenv
```

Keep an option such as `--transport stdio` between `--env` and the server name.
Verify it with `claude mcp get maven-mcp`, `claude mcp list`, or `/mcp` in a
session. Both forms were verified with Claude Code 2.1.356. See the
[official Claude Code MCP documentation](https://code.claude.com/docs/en/mcp).

### Codex project configuration

Add `.codex/config.toml` to the root of the repository that you open Codex in.
Codex reads a project's `.codex/config.toml` only after you trust the project;
it asks the first time you start Codex there. Use absolute paths:

```toml
[mcp_servers.maven-mcp]
command = "/home/<user>/.local/share/maven-mcp/releases/current/maven-mcp"
args = ["--jenv"]
env = { MAVEN_TRUSTED_PROJECT_DIRECTORIES = "/home/<user>/work/trusted-projects" }
tool_timeout_sec = 300
```

`tool_timeout_sec` gives the first index-dependent call of a project (see
[Index lifecycle](docs/index-lifecycle.md#index-lifecycle)) as long as one Maven run may take
(`MAVEN_TIMEOUT_SECONDS`, 300 by default). Codex's default tool timeout is
shorter. Startup itself takes milliseconds, so the default startup timeout is
enough. Codex starts STDIO servers with a reduced environment: only `HOME`,
`LANG`, `LOGNAME`, `PATH`, `SHELL`, `TERM`, `USER` and the `env` entries are
passed on. Without `--jenv`, add `JAVA_HOME` to `env` when Maven must not use the
`java` found on `PATH`.

Alternatively, register the same STDIO command as a user server:

```bash
codex mcp add \
  --env MAVEN_TRUSTED_PROJECT_DIRECTORIES=/home/<user>/work/trusted-projects \
  maven-mcp -- /home/<user>/.local/share/maven-mcp/releases/current/maven-mcp --jenv
```

Verify it with `codex mcp get maven-mcp`, `codex mcp list`, or `/mcp` in a
session, run in the configured repository. A project-level server is listed only
in a trusted project. By default, Codex asks you to approve each MCP tool call; a
non-interactive `codex exec` run with `approval_policy = "never"` fails those
calls unless the server sets `default_tools_approval_mode = "approve"`. See the
[official Codex MCP documentation](https://learn.chatgpt.com/docs/extend/mcp?surface=cli).

### GitHub Copilot CLI configuration

Copilot CLI defaults local commands to STDIO. Add the server as a workspace
server in `.github/mcp.json` (or `.mcp.json`) of the repository that you open
Copilot in:

```json
{
  "mcpServers": {
    "maven-mcp": {
      "type": "local",
      "command": "/home/<user>/.local/share/maven-mcp/releases/current/maven-mcp",
      "args": ["--jenv"],
      "env": { "MAVEN_TRUSTED_PROJECT_DIRECTORIES": "/home/<user>/work/trusted-projects" },
      "tools": ["*"],
      "timeout": 300000
    }
  }
}
```

Claude Code also reads `.mcp.json`, but does not load an entry with
`"type": "local"`. When a repository is used with both hosts, keep the Copilot
entry in `.github/mcp.json`.

Copilot loads workspace servers only in a trusted folder: trust the folder when
Copilot asks at the start of a session, or pass `--trust-folder` to a single
`copilot -p` run. `timeout` (milliseconds) plays the role of Codex's
`tool_timeout_sec` above. Copilot CLI passes its own environment to the server,
together with the `env` entries, so the server inherits `JAVA_HOME` and `PATH`
from the shell that started Copilot.

Alternatively, register it as a user server:

```bash
copilot mcp add \
  --timeout 300000 \
  --env MAVEN_TRUSTED_PROJECT_DIRECTORIES=/home/<user>/work/trusted-projects \
  maven-mcp -- /home/<user>/.local/share/maven-mcp/releases/current/maven-mcp --jenv
copilot mcp get maven-mcp
```

With a [versioned local installation](docs/running.md#versioned-local-installation), use
`<root>/stable/maven-mcp`, or `<root>/candidate/maven-mcp` to try a candidate, as
the command in any host. See the
[official GitHub Copilot CLI MCP documentation](https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers).

### Cursor project configuration

Add `.cursor/mcp.json` to the root of the project that you open in Cursor (or
`~/.cursor/mcp.json` for every project):

```json
{
  "mcpServers": {
    "maven-mcp": {
      "type": "stdio",
      "command": "/home/<user>/.local/share/maven-mcp/releases/current/maven-mcp",
      "args": ["--jenv"],
      "env": { "MAVEN_TRUSTED_PROJECT_DIRECTORIES": "/home/<user>/work/trusted-projects" }
    }
  }
}
```

Check that the server is enabled in Cursor's settings; its log is in the Output
panel under **MCP Logs**. By default, Cursor asks you to approve MCP tool calls.
Cursor's documentation does not say which variables the server inherits, so
without `--jenv`, add `JAVA_HOME` and `PATH` to `env` when Maven needs a specific
Java. This example follows the
[official Cursor MCP documentation](https://cursor.com/docs/context/mcp); it has
not been run in Cursor itself.

### VS Code workspace configuration

Add `.vscode/mcp.json` to the workspace folder. VS Code uses the `servers` key,
not `mcpServers`:

```json
{
  "servers": {
    "maven-mcp": {
      "type": "stdio",
      "command": "/home/<user>/.local/share/maven-mcp/releases/current/maven-mcp",
      "args": ["--jenv"],
      "env": { "MAVEN_TRUSTED_PROJECT_DIRECTORIES": "/home/<user>/work/trusted-projects" }
    }
  }
}
```

A workspace server starts only in a trusted workspace. Run **MCP: List Servers**
from the Command Palette to start it; **Show Output** there opens its log. Without
`--jenv`, add `JAVA_HOME` and `PATH` to `env` when Maven needs a specific Java.
VS Code documents `.vscode/mcp.json` as part of its Local harness, which is
deprecated and announced for removal in February 2027; its Copilot harness reads a
workspace-root `.mcp.json` in the `mcpServers` format instead, such as the
[Claude Code](#claude-code-project-configuration) example. This example follows
the
[official VS Code MCP reference](https://code.visualstudio.com/docs/agents/reference/mcp-configuration);
it has not been run in VS Code itself.

## Environment Variables

Exceeding an archive or XML limit is an error, never a truncated result; see
[Archive and XML limits](docs/tool-behavior.md#archive-and-xml-limits).

| Variable | Default | Meaning |
| --- | --- | --- |
| `MAX_RESULTS` | `100` | Maximum number of items in one tool response. |
| `MAX_SOURCE_BYTES` | `1048576` | Maximum size of one source, exact JAR entry, or processed class/resource; returned content is truncated, while oversized inspection input is skipped or reported as an error. |
| `MAX_XML_BYTES` | `16777216` | Range 1–67108864. Maximum size of one POM, effective POM, JaCoCo, Surefire or Failsafe XML file. Larger files fail the request with an explicit error, except Surefire and Failsafe reports, which are listed in `report_errors`; no file is ever truncated or partially parsed. |
| `MAX_JAR_ENTRIES` | `200000` | Maximum entries in one archive. Range 1–1000000. Checked before ZIP metadata allocation; exceeding it fails the requesting tool call with an MCP error. |
| `MAX_INDEX_ENTRIES` | `20000000` | Range 1–20000000. Counts every central-directory entry, including directories. Reserved before loading records; exceeding it fails the requesting tool call with an MCP error during project-index construction. |
| `MAX_INDEX_NAME_BYTES` | `2147483648` | Range 1–2147483648. Counts names of files and directories before ZIP metadata allocation; exceeding it fails project-index construction with an MCP error. |
| `MAX_JAR_INFLATED_BYTES` | `2147483648` | Range 1–1099511627776. Maximum bytes actually decompressed from one archive (or read from one class directory) while it is indexed, or by one tool call that reads its entries. Only entries that are read count. Exceeding it fails project-index construction or the tool call with an MCP error that names the archive file and this variable. |
| `MAX_INDEX_INFLATED_BYTES` | `8589934592` | Range 1–1099511627776. Maximum bytes actually decompressed from all archives together during one project-index build or one `compare_artifact_api` call. Exceeding it fails the call with an MCP error that names the archive file being read and this variable; with several index workers, the named file can differ between runs. |
| Declared entry size | the archive's own (fixed) | An entry that decompresses past the size its archive declares fails project-index construction or the tool call with an MCP error that names the archive file. |
| Entry name bytes | `4096` (fixed) | Maximum bytes in each archive entry name, including directories; checked before ZIP metadata allocation. Errors name it `MAX_ENTRY_NAME_BYTES`. |
| Central directory bytes | `67108864` (fixed) | Maximum central-directory size per JAR, including extra fields and comments; checked before ZIP metadata allocation. Errors name it `MAX_CENTRAL_DIRECTORY_BYTES`. |
| XML nesting / elements | `128` / `200000` (fixed) | Structural preflight before XML deserialization. |
| XML aggregate bytes / files | `67108864` / `4096` (fixed) | One shared budget per module-discovery or JaCoCo operation, and one per test report set (Surefire or Failsafe) of a run. Report files beyond 4096 are skipped, oldest first, and reported as `incomplete`; see [Report fields](docs/project-execution.md#report-fields). Module traversal also has a depth limit of 128. |
| `MAX_PROJECT_INDEXES` | `4` | Maximum number of canonical project roots whose index is retained in the in-process project-index cache; the number of retained project runners is four times this value. |
| `MAX_PROJECT_INDEX_BYTES` | `1073741824` | Budget for the estimated retained memory of cached runners, indexes, running index builds and pending index cache writes together. Exceeding it evicts least recently used idle entries; a build that cannot fit fails with an error naming this variable. |
| `MAX_HEAVY_JOBS` | `2` | Maximum number of heavy index, archive and file jobs that run at the same time. Cache validation and `search_classes` lookups on a cached index do not count. |
| `MAX_QUEUED_HEAVY_JOBS` | `16` | Maximum number of further heavy jobs waiting for a running slot. When running and queued slots are all taken, new jobs fail immediately with an "overloaded" MCP error. |
| `MAX_INDEX_WORKERS` | available CPU cores, at most `4` | Range 1–64. Threads that one project-index build reads JARs with, one JAR per thread. A build is one heavy job, so at most `MAX_HEAVY_JOBS` × `MAX_INDEX_WORKERS` threads index at once; `1` indexes one JAR at a time. The resulting index does not depend on the value. Each further thread raises the peak memory of a build by what one JAR needs while it is read (its central directory, its ZIP metadata and one class file of up to `MAX_SOURCE_BYTES`). An upper bound of that, taken from the next largest files on the classpath, is reserved from what is free of `MAX_PROJECT_INDEX_BYTES` while the build runs; a build uses only as many further threads as fit, down to one in all, and evicts nothing for them. |
| `MAX_MCP_RESPONSE_BYTES` | `12288` | Positive byte limit of one complete serialized `tools/call` result. A larger result is returned as a `deferred_result` marker and read with `read_tool_result_page`; see [Oversized results and paging](docs/tool-behavior.md#oversized-results-and-paging). Startup fails when the value cannot hold a marker or a one-character page. |
| `MAX_MCP_RESULT_CACHE_BYTES` | `67108864` | Positive byte budget of the in-memory store of oversized results (at most 16, each expiring 300 seconds after it was stored or last read, at most 1800 seconds after it was stored), and the largest serialized result. A result above it fails with an MCP error naming this variable. |
| `MAVEN_TRUSTED_PROJECT_DIRECTORIES` | none | Required for Maven-backed project operations. Platform path-list of existing absolute directory trees; a canonical `project_path` must be equal to or nested below one entry. |
| `MAVEN_EXECUTABLE` | none | Absolute path of an executable Maven binary; required only for a project without a Maven Wrapper (see [Maven executable selection](docs/project-execution.md#maven-executable-selection)). A value that is relative, missing or not executable stops the server at startup. |
| `MAVEN_EXECUTION_REPO_PATH` | none | Optional existing writable Maven local repository for Maven execution and exact artifact inspection. A value that is relative, missing, not a directory or not writable stops the server at startup. Exact artifact inspection otherwise reads `$HOME/.m2/repository`. `run_maven` gets it as `-Dmaven.repo.local`, except under `MAVEN_ALLOW_ARBITRARY_EXECUTION=true`. |
| `MAVEN_EXECUTION_NETWORK` | `false` | When `true`, Maven-backed tools omit `--offline` and the Maven Wrapper may download its distribution (see [Maven Wrapper bootstrap](docs/project-execution.md#maven-wrapper-bootstrap)). `run_maven` under `MAVEN_ALLOW_ARBITRARY_EXECUTION=true` never gets `--offline`. |
| `MAVEN_ALLOW_ARBITRARY_EXECUTION` | `false` | `true`, `false`, `1` or `0`; any other value stops the server at startup. When `true`, `run_maven` passes its arguments unchanged: nothing is rejected and no flag is added (see [Arbitrary Maven goals and arguments](docs/project-execution.md#arbitrary-maven-goals-and-arguments)). |
| `MAVEN_TIMEOUT_SECONDS` | `300` | Maximum runtime of one Maven child process. |
| `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST` | none | Comma-separated variable names or `NAME*` prefixes that the Maven and jenv children receive in addition to the default ones; an invalid value stops the server at startup (see [Maven child environment](docs/project-execution.md#maven-child-environment)). |
| `MAVEN_MCP_CHILD_ENVIRONMENT` | `allowlist` | `allowlist` or `inherit`; any other value stops the server at startup. `inherit` passes the whole server environment, except the server's own settings, to the Maven and jenv children. |
| `MAX_MAVEN_OUTPUT_BYTES` | `1048576` | Separate upper limit for stdout and stderr. |
| `MAVEN_MCP_RUNTIME_DIR` | `$XDG_RUNTIME_DIR/maven-mcp` or `$HOME/.cache/maven-mcp/runtime` | User-private directory for live runtime status files consumed by `maven-mcp stats`. |
| `MAVEN_MCP_INDEX_CACHE` | `true` | `false` (or `0`) disables the [persistent index cache](docs/index-lifecycle.md#persistent-index-cache); every process then builds its first project index cold. |
| `MAVEN_MCP_CACHE_DIR` | `$XDG_CACHE_HOME/maven-mcp/index` or `$HOME/.cache/maven-mcp/index` | Absolute, user-private directory of the persistent index cache; safe to delete. |
| `MAX_INDEX_CACHE_BYTES` | `1073741824` | Positive byte budget of the persistent index cache entries; least recently used entries are evicted after each write. |
| `MAVEN_MCP_BUILD_COMMIT` | none | Build time only, not read at runtime. Full 40-character lowercase commit embedded into `--version`, `serverInfo.version` and stats; set by `install:candidate`. Any other value fails the build. |
| `MAVEN_MCP_INSTALL_ROOT` | `${XDG_DATA_HOME:-$HOME/.local/share}/maven-mcp` | Used only by `scripts/local-install.sh` and `scripts/dogfood-smoke.sh`: absolute versioned installation root outside the source worktree. |
| `JENV_ROOT` | `$HOME/.jenv` | jenv installation root used only when the server starts with `--jenv`; must be an absolute path when explicitly set. |
| `RUST_LOG` | `maven_mcp=info` | Logging level/filter for stderr diagnostics; an invalid filter falls back to the default. `maven_mcp=debug` adds correlated per-call events; see [Debug logging](docs/project-execution.md#debug-logging). MCP transport (`rmcp`) events are always suppressed; see [Redaction and data minimization](docs/project-execution.md#redaction-and-data-minimization). |

## Troubleshooting

First find out which stage fails. **Startup** covers everything up to
`initialize` and `tools/list`: the host cannot run the binary, or the server
rejects its configuration and exits. Startup reads only the environment, so it
takes milliseconds and never waits for Maven. The **first project request** is
the first tool call that names a `project_path`. It checks trust and the project
root, and the first index-dependent call also runs Maven to resolve the classpath
(see [Index lifecycle](docs/index-lifecycle.md#index-lifecycle)). A host that lists the `maven-mcp`
tools has passed startup.

To check startup outside the host, run the configured command with the same
environment and an empty standard input:

```bash
MAVEN_TRUSTED_PROJECT_DIRECTORIES=/home/<user>/work/trusted-projects \
  /home/<user>/.local/share/maven-mcp/releases/current/maven-mcp --jenv </dev/null
```

A valid configuration logs `MCP server ready` on stderr, then exits with
`Error: cannot start STDIO MCP server` and `connection closed: initialize
request`, because no host is connected. An invalid configuration exits before
`MCP server ready` with `Error:` and the variable that is wrong, for example
`MAVEN_TRUSTED_PROJECT_DIRECTORIES contains an unreadable directory`,
`MAVEN_TRUSTED_PROJECT_DIRECTORIES entries must be absolute paths`,
`MAVEN_MCP_CACHE_DIR must be an absolute path`, or
`JENV_ROOT must be an absolute path when --jenv is enabled`.

**Binary access.**

- The host command must be an absolute path to an executable file. Run it with
  `--version`; it must print `maven-mcp <version> (commit <commit>)`. A
  `No such file or directory` usually means that the `current` symlink points at a
  directory that does not exist, or that the host still has an old path.
  `Permission denied` means a missing execute bit (`chmod 755`) or a file system
  mounted `noexec`.
- A loader error that version `GLIBC_2.34` is not found means that the system's
  glibc is older than the [supported minimum](#supported-platforms). On glibc 2.34
  to 2.38, the loader instead prints a warning on stderr at every start, saying
  that the weak version `GLIBC_2.39` is not found. That warning is harmless: the
  binary uses those newer functions only when they exist.
- A running host session keeps the binary it started. After an install, upgrade
  or rollback, restart the session (or its MCP server) and compare the host's
  `serverInfo.version` with `--version`. `maven-mcp stats` lists the
  `executable` of every live instance. Codex does not pass `XDG_RUNTIME_DIR` to
  its servers, so instances that Codex started are listed by
  `env -u XDG_RUNTIME_DIR maven-mcp stats`; setting the same
  `MAVEN_MCP_RUNTIME_DIR` in the host and in your shell also works.
- Claude Code: a `.mcp.json` server that `claude mcp list` shows as `Pending
  approval` still needs your approval in an interactive session.
- Codex: a project-level server that `codex mcp list` does not show belongs to a
  project that Codex does not trust yet. Copilot CLI: workspace servers in
  `.github/mcp.json` or `.mcp.json` load only in a trusted folder.

**Startup and tool timeouts.** Startup never needs a long timeout. A host that
times out while starting the server either could not run the binary or is
waiting for a binary that exited with a configuration error; check both as shown
above. A long first call is the first project index: classpath resolution
through Maven plus reading every classpath JAR, from seconds to a few minutes.
For a call with a progress token, the server sends `notifications/progress` at
once and then every 15 seconds while the call runs, so a host that resets its tool
timeout on progress (Copilot CLI) waits for a Maven run as long as
`MAVEN_TIMEOUT_SECONDS` allows. A host without progress-based reset, or with a
limit on the total time, still needs a tool timeout (Codex `tool_timeout_sec`,
Copilot and Claude Code `timeout`) at least as long as `MAVEN_TIMEOUT_SECONDS`
(300 seconds by default). A Maven run
that reaches `MAVEN_TIMEOUT_SECONDS` is stopped together with its process group
and reported as `Maven failed with outcome Timeout`. Later calls and new sessions
are fast, because they reuse the in-memory index and the
[persistent index cache](docs/index-lifecycle.md#persistent-index-cache).

**Trusted directory tree and project root.** A path that does not resolve inside a
trusted directory tree gets one message, whether it exists or not; the other
messages name the rule that failed:

| Message | Fix |
| --- | --- |
| `project_path is not a trusted project: it must be an existing directory inside a directory configured by MAVEN_TRUSTED_PROJECT_DIRECTORIES` | Check that the directory exists and set `MAVEN_TRUSTED_PROJECT_DIRECTORIES` in the host configuration (it is not read from your shell or from the host's working directory) to a directory that contains it. Pass the real path, as `realpath` prints it: a link inside the tree that points outside it is rejected, and so is a path that reaches the tree through a link elsewhere. |
| `project_path must be an absolute path` | Pass the full path, for example `/home/<user>/work/trusted-projects/my-service`. |
| `project_path must contain a pom.xml` | Pass the directory of the root `pom.xml`; in a multi-module build, that is the reactor root. |
| `MAVEN_EXECUTABLE must be an absolute executable path when no Maven Wrapper is available` | Add the Maven Wrapper to the project (executable `mvnw` and `.mvn/wrapper/maven-wrapper.properties`), or set `MAVEN_EXECUTABLE` to the absolute path of `mvn`. |
| ``the Maven Wrapper `mvnw` in the project root is not executable`` | Run `chmod +x mvnw` in the project root. In a Git checkout, `git update-index --chmod=+x mvnw` records the bit for other clones too. |
| `the Maven Wrapper distribution is not cached` | Run `./mvnw --version` in the project once while online, or set `MAVEN_EXECUTION_NETWORK=true` (see [Maven Wrapper bootstrap](docs/project-execution.md#maven-wrapper-bootstrap)). |
| Maven reports an unresolved `${env.NAME}` property, or a repository login or wrapper mirror stopped working | The Maven child receives only an allowlisted environment. Add the variable to `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST` (see [Maven child environment](docs/project-execution.md#maven-child-environment)). |
| `run_maven rejected the argument` | Drop the argument, or let the host set `MAVEN_ALLOW_ARBITRARY_EXECUTION=true` (see [Arbitrary Maven goals and arguments](docs/project-execution.md#arbitrary-maven-goals-and-arguments)). |

**Java and jenv.** With `--jenv`, Java is selected for each request from the
project's `.java-version`, through `JENV_ROOT/bin/jenv` (default `$HOME/.jenv`).
`configured jenv executable is missing or unreadable` means that jenv is not
installed at that root. `jenv could not resolve Java for project_path` means that
the project's `.java-version` names a version that `jenv versions` does not list.
Without `--jenv`, Maven uses the `JAVA_HOME` and `PATH` of the server process,
which come from the host, not from your interactive shell.

**Maven cache.** The Maven-backed tools, including the classpath resolution
behind the first index, run Maven with `--offline`. A cold or incomplete local
repository therefore fails the first index-dependent call with
`cannot build Maven classpath for project index:` followed by Maven's own
message and `Category: offline_artifact_missing`, for example
`Cannot access central (...) in offline mode and the artifact ... has not been
downloaded from it before`. Fill the repository once online with `./mvnw -B dependency:go-offline` from the project directory (see
[Getting started](#getting-started)), or set `MAVEN_EXECUTION_NETWORK=true`. When
`MAVEN_EXECUTION_REPO_PATH` is set, pass the same directory as
`-Dmaven.repo.local=...` when you fill it. `diagnose_artifact` explains the local
state of one artifact (missing JAR, `.lastUpdated` markers, checksums, corrupt
archives). The server never writes the Maven repository. Its own
[persistent index cache](docs/index-lifecycle.md#persistent-index-cache) is derived data: delete the
directory, or start with `MAVEN_MCP_INDEX_CACHE=false`, to rule it out.

**Permissions.** Maven runs as the user who runs the host, with that user's
permissions; nothing needs root. The project directory must be writable, because
Maven writes `target/`. `MAVEN_EXECUTION_REPO_PATH`, when set, must be an existing,
writable directory. The server creates the persistent index cache
(`MAVEN_MCP_CACHE_DIR`) and the runtime status directory (`MAVEN_MCP_RUNTIME_DIR`)
as user-private directories. When it cannot create the runtime status directory, it logs
`runtime status unavailable` on stderr and keeps serving, but `maven-mcp stats` does
not list that instance (see [Runtime statistics](docs/running.md#runtime-statistics)). When it cannot
write the cache, it logs `index cache is unavailable; building without it` on stderr
and keeps working, but every new session then builds its first index cold.

**Source artifacts.** `get_class_source`, `search_source`,
`get_declaration_source` and `get_declaration_doc` read `-sources.jar` files from
the local repository (`get_declaration_doc` can also describe a class from a
`-javadoc.jar`). An
empty result usually means that the sources artifact is not there;
`get_declaration_source` reports a sources artifact that lacks the class's entry
as `source_entry_missing` instead. To fetch missing sources artifacts, run
`./mvnw -B dependency:sources` (with `-Dmaven.repo.local=...` when
`MAVEN_EXECUTION_REPO_PATH` is set), or call `run_maven` with
`["dependency:sources"]` when the server has `MAVEN_EXECUTION_NETWORK=true`;
offline it can only use what is already in the repository. Under
`MAVEN_ALLOW_ARBITRARY_EXECUTION=true`, `run_maven` adds neither
`-Dmaven.repo.local` nor `--offline`, so pass the directory of
`MAVEN_EXECUTION_REPO_PATH` yourself when it is set. A `run_maven` call drops
the project index, so the next request sees the new files; after downloading
them outside the server, call
`refresh_maven_project`. An unreadable
sources archive is an MCP error, not an empty result. `incomplete: true` from
`search_source` means that `MAX_SOURCE_BYTES`, the scan budget or the result
limit left part of a source or of a sources JAR unsearched.

**Partial diagnostics.** Maven-backed errors quote Maven's own output after
redaction. That output can be partial:

- `stdout_truncated` or `stderr_truncated` is `true` when a stream reached
  `MAX_MAVEN_OUTPUT_BYTES`; raise the limit, or rerun the goal with `run_maven` and
  fewer options.
- `without diagnostic output` means that Maven printed nothing usable, as with a
  timeout or a wrapper that fails before Maven starts. Run the same goal yourself
  from the project directory.
- `build.policy_notice` on an offline failure means that the result may reflect
  the offline policy, not a project error (see
  [Opt-in Project Execution](docs/project-execution.md#opt-in-project-execution)).
- The project index is never built from a partial classpath. Truncated Maven
  classpath output, or a classpath entry that cannot be indexed, fails with
  `the project index was not built because it would be incomplete`; the message
  lists the entries and the reason, or names `MAX_MAVEN_OUTPUT_BYTES` (see
  [Classpath resolution failures](docs/index-lifecycle.md#classpath-resolution-failures)).
- The server's own diagnostics are on stderr, which the host keeps in its MCP
  log. Set `RUST_LOG=maven_mcp=debug` in the host's `env` for correlated
  per-call events; see [Debug logging](docs/project-execution.md#debug-logging).

## Supported Platforms

Linux only, as native binaries for `x86_64-unknown-linux-gnu` and
`aarch64-unknown-linux-gnu`, with a mounted `/proc` and glibc 2.34 or newer. A
container image is not a substitute platform. macOS, Windows, the BSDs, and other
operating systems are not supported, and other Linux targets (for example
musl/Alpine) are untested. Development pins its toolchains in
`rust-toolchain.toml` and `.node-version`. CI coverage, runtime requirements and
toolchain details are in
[Platform support details](docs/platforms.md#platform-support-details).

## Repository, Copyright and Contributions

The public repository is <https://github.com/tyutyutyu/maven-mcp>; its default
branch is `main`.

Copyright (c) 2026 István Földházi. The project is licensed under the
[MIT License](LICENSE).

Contributions are accepted under the same MIT License: by submitting a pull
request you confirm that you have the right to contribute the code and license
it under those terms. No CLA or DCO sign-off is required, and signed commits or
tags are not required.

The maintainer is István Földházi. Project participation is governed by these
documents:

- [CONTRIBUTING.md](CONTRIBUTING.md): how to propose a change, the required
  checks, and the contribution terms;
- [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md): expected behavior and how to report
  a conduct problem;
- [SUPPORT.md](SUPPORT.md): where to ask for help and what a report needs;
- [SECURITY.md](SECURITY.md): private vulnerability reporting through GitHub
  Private Vulnerability Reporting, supported versions, and response
  expectations.

Issues and pull requests use the forms and template under `.github/`. Never
post credentials, Maven settings files, private source code, complete raw logs,
or complete local paths in them; report suspected vulnerabilities only
privately.

## License

This project is licensed under the [MIT License](LICENSE).
