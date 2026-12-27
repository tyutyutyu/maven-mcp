# Opt-in Project Execution

Project execution requires both a host-configured trusted directory tree and a
request `project_path` whose canonical project root is inside that tree. Set `MAVEN_TRUSTED_PROJECT_DIRECTORIES` to a
platform path-list of existing absolute directories; the server canonicalizes the
directories at startup. A configured directory can contain Maven projects at any
depth, and may itself be a Maven project root. Without this variable, all
Maven-backed project operations are unavailable. The client-supplied
`project_path` validates the selected project; it never grants trust itself.

Pass the real path of the project (`realpath` prints it). The server resolves
`..` segments and symlinks only along paths that lead into a trusted directory
tree or lie inside one, so a path through a symlink or a directory elsewhere is
rejected, even when it would end inside a tree. This also applies when a
configured directory is itself a symlink: pass the path below its target. Every
rejected path gets the same error, whether it exists or not.

The server checks the project root again after a request has waited for another
Maven run and for the jenv Java selection. When the directory was meanwhile
replaced, for example by a symlink, Maven is not started and the result has
`runner_error` with the same message. A Maven Wrapper is started by its
canonical path, so a symlinked `mvnw` sees its target as `$0`. These checks do
not protect against a process that keeps changing the tree while Maven starts.

For example, on Unix:

```bash
export MAVEN_TRUSTED_PROJECT_DIRECTORIES="/work/trusted-projects:/srv/build-roots"
```

Then the client may select a Maven project below either directory:

```json
{
  "tool": "inspect_maven_project",
  "arguments": {
    "project_path": "/work/trusted-projects/team-a/service"
  }
}
```

The project is writable because Maven creates `target/` files. The execution
repository, when configured, must be a separate, dedicated writable directory.
Every Maven-backed tool runs Maven offline by default (`--offline`); set
`MAVEN_EXECUTION_NETWORK=true` to let Maven resolve dependencies and plugins.
`MAVEN_EXECUTION_REPO_PATH` selects the local repository of every run. The one
exception is `run_maven` under `MAVEN_ALLOW_ARBITRARY_EXECUTION=true`, which
passes the requested argument list exactly (see
[Arbitrary Maven goals and arguments](#arbitrary-maven-goals-and-arguments)).
All tools run at most one Maven process at a time across the entire STDIO server,
apply time and output limits, and redact paths and common credential patterns.
For focused tests, serialization covers the report snapshot, Maven execution,
report parsing and saving the last result. Concurrent requests therefore report
only their own updated test reports; `get_last_maven_test_failures` returns the
last completed focused test for the requested project. Effective POM requests
hold the same permit through output preparation, execution, parsing and cleanup.
Previous effective POM output is cleared before execution, and temporary output
is removed on success, failure, timeout or request cancellation.
Native execution is not a sandbox: Maven plugins and tests run with the local
user's permissions.

## Processes that Maven leaves behind

A plugin or a test can leave a process running after Maven has exited, for
example a server that `spring-boot:start` or a Docker plugin started, or a forked
daemon. Such a process usually keeps Maven's `stdout` or `stderr` open. The
server waits 2 seconds for both streams to end, then stops Maven's process group
and returns the result:

- `status` and `exit_code` are those of Maven, so a failed build stays a
  `build_failure` and a successful one stays `success`.
- `output_cut_short` is `true` (`build.run.output_cut_short` in the results that
  have a `build` object). `stdout` and `stderr` hold what was written until then.

These 2 seconds are added after Maven's exit, also when `MAVEN_TIMEOUT_SECONDS`
passes meanwhile. A Maven process that does not exit still ends as `timeout`.
The next Maven run can start as soon as the result is final.

Long-lived child processes are not supported: every process that is left in
Maven's process group is stopped when the run ends. Start a server that must
outlive the build outside the MCP server. A process that leaves the process group
(for example through `setsid`) is not stopped.

## Maven processes after an abrupt server end

On EOF, SIGINT, SIGTERM and SIGHUP the server stops Maven's process group itself.
A server that is killed with `SIGKILL` or by the out-of-memory killer, or that
crashes, runs no cleanup. The Linux kernel then stops Maven, so that a new server
does not start a second Maven next to an orphaned one:

- The whole Maven process group gets `SIGKILL`. The group inherits the read end
  of a pipe whose write end only the server holds, and the kernel signals the
  group when that end closes.
- The direct child, the Maven Wrapper or Maven executable, also gets `SIGTERM`
  as its parent-death signal.

Limits of this protection:

- A process that left the process group (for example through `setsid`) is not
  stopped.
- The group is signalled only while one of its processes still holds the
  inherited pipe. Maven keeps it; processes that Java starts do not inherit it,
  but are members of the group. If a wrapper script or program closes all
  inherited descriptors before it runs Maven, only the direct child gets
  `SIGTERM`, which it can handle or ignore, and its descendants keep running.
- A process that changed its user, such as a set-user-ID program, may not receive
  the signal.
- `SIGKILL` leaves Maven no time for shutdown hooks, so files in `target` can be
  incomplete.
- The protection covers Maven runs, not the short `jenv` lookup of `--jenv`.

## Structured Maven runs and the classpath

Every Maven run that the server builds itself, that is every Maven-backed tool
except `run_maven`, adds `--batch-mode`, `--no-transfer-progress` and
`-Dstyle.color=never`. The last one overrides colors that `.mvn/maven.config` or
`MAVEN_ARGS` force, and terminal escape sequences that plugins still write are
ignored when the output is read. `run_maven` passes its arguments as described in
[Arbitrary Maven goals and arguments](#arbitrary-maven-goals-and-arguments).

An index build of a multi-module project with
[unbuilt sibling modules](tool-behavior.md#unbuilt-sibling-modules) also runs
`test-compile` before the classpath goal and asks Maven to skip compilation and
resource processing. The other plugins that the project binds up to that phase
run with the local user's permissions, and plugins may still compile or write
under `target/`.

`get_maven_classpath` and the index-backed tools do not read the classpath from
Maven's output, so a large reactor is not limited by `MAX_MAVEN_OUTPUT_BYTES`.
`dependency:build-classpath` writes one file per module (`-Dmdep.outputFile`,
with `-Dmdep.outputAbsoluteArtifactFilename=true`). `get_maven_classpath` puts
the files into `target/maven-mcp/` of the project root, and that directory stays.
An index build puts them into a new directory below the temporary directory of
the server (`TMPDIR`, else `/tmp`), which only the user can access and which is
removed after the run, so that it writes no file of its own into the project. The
server reads the files of its own run and removes them while it holds the Maven
permit.
A module that runs the goal without leaving a readable file makes the classpath
incomplete, for example when its POM configures another `outputFile` for the
goal. It is also incomplete when Maven's log does not show which modules ran the
goal, for example with `-q` in `.mvn/maven.config` or `MAVEN_ARGS`. When the
directory cannot be used (`target/maven-mcp/` is not writable or `target` is a
symbolic link that leads outside; for an index build, the temporary directory is
not writable), or the plugin ignores the property, the classpath is read from
Maven's output as before.
`maven-dependency-plugin` releases older than 2.0 are not supported.

## Maven child environment

MCP hosts often carry API keys, cloud credentials and tokens in their
environment, and every Maven plugin, test and program that a build starts could
read them. The Maven child therefore receives only these variables of the server
process, and so does the jenv child that selects Java with `--jenv`:

- `HOME`, `USER`, `LOGNAME`, `PATH`, `TERM`, `CI`, `TMPDIR`;
- `LANG`, `TZ` and every `LC_*` variable;
- `JAVA_HOME`, `JAVA_TOOL_OPTIONS`, `JDK_JAVA_OPTIONS`;
- `MAVEN_OPTS`, `MAVEN_ARGS`, `MAVEN_CONFIG`, `MAVEN_USER_HOME`, `MAVEN_HOME`,
  `M2_HOME`, `JENV_ROOT`;
- `NO_PROXY`, `no_proxy` and every variable ending in `_PROXY` or `_proxy`
  (`HTTP_PROXY`, `https_proxy`, ...).

No other variable is passed on, including the server's own
`MAVEN_TRUSTED_PROJECT_DIRECTORIES`, `MAVEN_EXECUTABLE` and
`MAVEN_EXECUTION_*`.

To add variables, set `MAVEN_CHILD_ENVIRONMENT_ALLOWLIST` in the MCP server
environment to comma-separated names or `NAME*` prefixes, and restart the server:

```text
MAVEN_CHILD_ENVIRONMENT_ALLOWLIST=NEXUS_USERNAME,NEXUS_PASSWORD,MVNW_*
```

Names and prefixes consist of ASCII letters, digits and underscores, do not start
with a digit and are case-sensitive; spaces around an entry are ignored. An empty
or otherwise invalid entry, including a bare `*`, stops the server at startup.
Common additions are:

- the variables that `settings.xml`, a POM or `.mvn` configuration reads as
  `${env.NAME}`, such as repository credentials. A missing one makes Maven fail,
  or leaves the literal `${env.NAME}` in the value, for example as an unresolved
  property or a rejected repository login;
- `MVNW_REPOURL`, `MVNW_USERNAME` and `MVNW_PASSWORD` (or `MVNW_*`) for a Maven
  Wrapper that downloads from a mirror;
- `MAVEN_SKIP_RC`, `SSH_AUTH_SOCK` or whatever else a plugin or test of the
  build needs.

`MAVEN_MCP_CHILD_ENVIRONMENT=inherit` passes the whole server environment to the
children again; the default is `allowlist`, and any other value stops the server
at startup. In both modes the server's own settings (`MAX_*` limits,
`MAVEN_TIMEOUT_SECONDS`, `MAVEN_ALLOW_ARBITRARY_EXECUTION`,
`MAVEN_CHILD_ENVIRONMENT_ALLOWLIST`, `MAVEN_MCP_*`, `RUST_LOG`) are never passed
on.

The allowlist limits what a build finds in its environment. It is not a sandbox:
Maven still runs with your permissions and can read your files, including
`~/.m2/settings.xml`.

## Maven executable selection

The server runs one of two executables for a project, and the
`maven_executable_kind` field of `inspect_maven_project` says which:

- `wrapper`: the project has both `mvnw` and
  `.mvn/wrapper/maven-wrapper.properties` in its root. The wrapper is always used
  then. When `mvnw` lacks the executable bit, every Maven-backed tool fails and
  asks for `chmod +x mvnw`; `MAVEN_EXECUTABLE`, which may be another Maven
  version, is never used instead.
- `configured`: the project lacks one of the two files, so `MAVEN_EXECUTABLE` is
  used. Maven is never looked up on `PATH`.

Only the project root is searched for the wrapper. A wrapper in a parent
directory is not supported: use the directory that holds it as `project_path`,
add a wrapper to the project root, or set `MAVEN_EXECUTABLE`.

The server checks `MAVEN_EXECUTABLE` and `MAVEN_EXECUTION_REPO_PATH` when it
starts, also when no project needs them, and stops with a message that names the
variable when one is unusable.

## Maven Wrapper bootstrap

The Maven Wrapper downloads its Maven distribution before Maven starts, so
`--offline` cannot stop that download. While `MAVEN_EXECUTION_NETWORK` is not
`true`, the server therefore starts a project's wrapper only when nothing has to
be downloaded, and otherwise fails the call with an error that says so:

- The script-only wrapper needs its unpacked distribution,
  `wrapper/dists/<name>/<URL hash>` with `bin/mvn` (`bin/mvnd.sh` for mvnd)
  below `MAVEN_USER_HOME` (default `~/.m2`; the scripts of wrapper 3.2.0 and
  3.3.0 always use `~/.m2`).
- A wrapper that runs `maven-wrapper.jar` needs
  `.mvn/wrapper/maven-wrapper.jar` and the distribution archive stored in the
  directory named after its URL, below `zipStoreBase`/`zipStorePath`
  (`<name>/<URL hash>/<archive>`), and must not set `alwaysDownload=true`.
- A `file:` `distributionUrl` without a host also works when the file it names
  exists (unless `MVNW_REPOURL` rewrites it).

With `MVNW_REPOURL` set, the distribution must be cached for the mirrored URL,
except for jar wrappers older than 3.2.0, which store it under the original URL.
A layout that the server cannot verify counts as not cached: for example the
cache of the older Takari wrapper, or `maven-wrapper.properties` entries of a
jar wrapper that are not plain `name=value` lines.

This also applies to `run_maven` with arbitrary execution allowed, and to the
tools that only read the project model, because the project's runner cannot be
selected. The guarantee does not cover arguments under
`MAVEN_ALLOW_ARBITRARY_EXECUTION=true`: the check does not read them, and
`-Dmaven.user.home` or `-Duser.dir` can make a jar wrapper look elsewhere and
download. To fill the cache, run `./mvnw --version` in the project once while
online, with the same `MAVEN_USER_HOME` and `MVNW_REPOURL` as the server.
The wrapper receives `MVNW_REPOURL` only when it is added to the
[Maven child environment](#maven-child-environment); the check reads the same
variables as the wrapper.
`MAVEN_EXECUTABLE` is not used as a replacement for such a wrapper. The check
reads the wrapper's configuration; it does not restrict what a changed `mvnw`
script does, which is project code like any build script.

## Test class listing

`list_maven_test_classes` lists the test classes of the root project and its
reactor modules without starting Maven:

```json
{
  "tool": "list_maven_test_classes",
  "arguments": {
    "project_path": "/work/trusted-projects/team-a/service",
    "module": "core",
    "query": "order",
    "limit": 20
  }
}
```

```json
{
  "results": [
    "org.example.OrderServiceTest",
    "org.example.OrderServiceTest$Totals"
  ],
  "source": "classes",
  "truncated": false
}
```

| Argument | Meaning |
| --- | --- |
| `module` | An exact selector from `inspect_maven_project.modules`: only that module's own test classes, not those of its child modules. |
| `query` | A case-insensitive substring of the class name. |
| `limit` | The maximum number of classes; defaults to and is capped by `MAX_RESULTS`. |

`results` is in ascending order. `truncated: true` means that more classes match,
so the list is a partial result. Files and directories that cannot be read are
skipped and counted in `skipped_entries`, which is absent when nothing was
skipped.

`source` says where the names come from, decided module by module:

- `classes` – the classfiles in `target/test-classes`. Nested classes use `$`
  (`OrderServiceTest$Totals`), and Kotlin tests have their declared class names.
- `files` – the paths of the `.java` and `.kt` files below `src/test/java` and
  `src/test/kotlin`, used where a module has no compiled test classes. This list
  also holds helper classes, holds no nested class, and names a Kotlin file
  rather than the classes it declares.
- `mixed` – some listed modules have compiled test classes and others do not.

In compiled classes, a class is listed when:

- the name of its outermost class matches a Surefire default include (`Test*`,
  `*Test`, `*Tests`, `*TestCase`), and it is neither abstract nor an interface;
- a top-level class declares or inherits a JUnit 4, JUnit Jupiter or TestNG
  test, has `@Nested` tests, extends JUnit 3's `junit.framework.TestCase`, or is
  a `@RunWith` or `@Suite` class. Inheritance is followed through the compiled
  classes of the reactor only: tests that a class inherits only from a
  dependency class are not recognised. Inherited `@Nested` tests count only when
  the base class is in the module's own compiled test classes;
- a nested class is annotated with `@Nested`, or declares a JUnit 4 or TestNG
  test.

A top-level classfile that cannot be parsed is listed when its name matches.
Tests that only composed (meta-)annotations or other engines mark are not
recognised, and the include and exclude settings of the POM are not evaluated.
The compiled classes are read as they are: run `test_compile` to include new
tests. Removing deleted tests reliably needs a clean test compilation, for
example `run_maven` with the arguments `clean` and `test-compile`. Like [report locations](#report-locations), a
relocated build or test output directory is not found, so the file list is used.

## Test reports

`run_maven_test` takes an optional `kind`:

| `kind` | Maven run | Reports |
| --- | --- | --- |
| `unit` (default) | `test` phase with `-Dtest=<selector>` | `target/surefire-reports` |
| `integration` | `verify` phase with `-Dit.test=<selector>` | `target/failsafe-reports` |

The selector is `test_class`, or `test_class#test_method`. See "Test selectors"
below. An integration run
skips the Surefire unit tests: it passes `-Dsurefire.skip=true` for projects
that map that property, and `-Dtest=MavenMcpNoUnitTest`, a class that does not
exist, for all others. It runs `verify`, so the lifecycle phases before
`integration-test` (such as `pre-integration-test`, where a project starts its
test services) and after it (such as `post-integration-test`) run too. The
project must bind the Failsafe plugin's `integration-test` and `verify` goals;
otherwise no Failsafe report is written and `report_status` is `missing`.

```json
{
  "tool": "run_maven_test",
  "arguments": {
    "project_path": "/work/trusted-projects/team-a/service",
    "test_class": "org.example.OrderServiceIT",
    "kind": "integration"
  }
}
```

### Test selectors

`test_class` accepts the part of the Surefire filter syntax that selects tests:

| Example | Selects |
| --- | --- |
| `OrderServiceTest`, `com.acme.OrderServiceTest` | one class |
| `*IT`, `com.acme.*Test`, `Order?Test` | classes that match the pattern |
| `OrderServiceTest$*` | the nested classes of a class |
| `OrderServiceTest#createsOrder`, `OrderServiceTest#creates*` | methods of a class |
| `OrderServiceTest,InvoiceServiceTest#totals` | each item of a comma-separated list |

A class or method name in the selector holds only ASCII letters, digits and
`_ $ . * ? [ ]`; `#` separates the method and `,` the items. `test_method` adds
`#<name>` to `test_class`, which must then be one class name or pattern without
`#` or `,`. Whitespace, `/`, `\`, `-`, exclusions (`!`), `%regex[...]` and every
other character are rejected with a `runner_error` outcome, before Maven starts.
Each of the two fields holds at most 512 bytes.

What a pattern matches is decided by the Surefire or Failsafe version of the
project and its test provider. For example, with JUnit 5 use `Class#method` (or
`Class#method*`) to run every invocation of a parameterized test; an index such
as `method[0]` is a JUnit 4 parameterized name and matches no JUnit 5 test.

### Report fields

`run_maven_test`, and `run_maven_lifecycle` with `test` or `verify`, read the
`TEST-*.xml` files and `failsafe-summary.xml` that the run wrote or updated, and
return the fields below. The reports are looked up only in
`target/surefire-reports` and `target/failsafe-reports` of the root project and
of every reactor module; see [Report locations](#report-locations).

- `report_status` – `available`, `missing` (the run wrote no report),
  `no_tests_matched` (`run_maven_test` only: the selector matched no test) or
  `invalid` (every report of the run is unreadable or malformed);
- `report_sources` – the report sets that were read: `surefire`, `failsafe` or
  both;
- `summary` – the `passed`, `failed`, `errors` and `skipped` counts of all read
  reports;
- `tests_executed` (`run_maven_test` only) – the sum of the `tests` counts of
  the reports, which includes skipped tests; `0` when the run executed no test,
  omitted when that is unknown (for example after a compilation error);
- `failures` – one entry per failed or erroneous test case; see
  [Failure details](#failure-details);
- `report_error` – why the reports are invalid, why no test ran, that test
  execution could not be confirmed, or the failure message that
  `failsafe-summary.xml` records, for example for a crashed test JVM. The counts of a module without `TEST-*.xml` files come from that summary;
- `report_errors` – one entry per report file that could not be read. The counts
  and failures of the other files are kept and `report_status` stays
  `available`, so check this list before reading a run as passed. Omitted when
  every file was read;
- `incomplete` and `skipped_reports` – the run wrote or updated more than 4096
  report files of one report set. The newest 4096 of that set were read,
  `skipped_reports` counts the others, and `summary`, `failures` and
  `tests_executed` cover only the read files. Both are omitted when no file was
  skipped. Older reports that the run did not touch never count towards the
  limit.

A successful Maven run does not mean that a test ran. `run_maven_test` reports a
run without executed tests as follows, with `tests_executed: 0` and a
`report_error` that names the selector:

- `no_tests_matched` – the `surefire:test` goal (for `integration`,
  `failsafe:integration-test`) ran in a successful build and counted no test;
- `missing` – the Maven output says that the tests are skipped, because
  `-DskipTests`, `maven.test.skip` or another skip setting is active, for example
  in `.mvn/maven.config` or the POM.

Both are read from the whole Maven log, also the part that
`MAX_MAVEN_OUTPUT_BYTES` cuts from the returned output. A successful run that
wrote no report and logged no test goal is `missing` without `tests_executed`,
and its `report_error` says that test execution could not be confirmed for the
selector. This happens with a quiet build (`-q` in `.mvn/maven.config`), which
also hides an active skip setting, or when the project does not bind the test
goal.

A failed or erroneous test in the reports makes the outcome `test_failure`, even
when Maven succeeded (`testFailureIgnore`). A `timeout`, `runner_error` or
`compilation_error` outcome is kept, and the result still carries what the reports
say. `run_maven_lifecycle` returns these fields next to `outcome` and `run`, and
omits `report_status` and `summary` for `compile` and `test_compile`.
`get_last_maven_test_failures` covers focused `run_maven_test` runs only.

Both tools drop the cached project index afterwards, like `run_maven`.

#### Failure details

Each entry of `failures` has these fields. A field marked optional is omitted
when the report does not give it.

| Field | Meaning |
| --- | --- |
| `class_name`, `test_name` | The failed test case. |
| `kind` | `failure` (failed assertion) or `error` (unexpected exception). |
| `source` | The report set, `surefire` or `failsafe`. |
| `exception_type` | Optional. The `type` that the report gives the thrown exception. |
| `duration_ms` | Optional. The duration of the test case. |
| `module` | Optional. The reactor module of `location`, `.` for the root project. |
| `location` | Optional. `file` (relative to the canonical project root, starting with `../` for a module outside it) and `line` of the first project frame of the stack trace. |
| `message` | The failure message of the report, or its stack trace when it has no message; at most 2000 characters. |
| `stack_trace` | Optional. The start of the stack trace, at most 64 lines and 8000 characters. |

A project frame is a stack frame whose `.java` or `.kt` source file is in
`src/main/java`, `src/main/kotlin`, `src/test/java` or `src/test/kotlin` of a
reactor module, in the directory of the frame's package. The whole trace is
searched, also the part that `stack_trace` leaves out. When several modules hold
that file, the module whose report it is wins. `module` and `location` are
omitted when no frame matches, for example for generated sources, a source
directory that the POM configures elsewhere, or a Kotlin file whose directory
does not follow its package.

### Report locations

Test and coverage reports are read from fixed locations below the root project
and every discovered [reactor module](tool-behavior.md#reactor-modules).
Nothing else of the project is searched, and a symbolic link below a module
directory is not followed. A named pipe at a report location is read until it
is written and closed, for at most 10 seconds per report set; after that the
file counts as unreadable.

| Report | Location in a module |
| --- | --- |
| Surefire | `target/surefire-reports` |
| Failsafe | `target/failsafe-reports` |
| JaCoCo | `target/site/jacoco-aggregate/jacoco.xml`, `target/site/jacoco/jacoco.xml`, `target/site/jacoco-it/jacoco.xml`, `target/jacoco.xml` |

The server does not evaluate `project.build.directory` or plugin output
directories, so reports that a POM writes elsewhere are not found. A module
that only a profile declares counts as missing coverage only once it has a
`target` directory.

## Coverage reports

`get_jacoco_coverage` and `get_jacoco_coverage_gaps` count every class once:

- A report with `<group>` elements, as `jacoco:report-aggregate` writes it, is
  an aggregate report. Each of its innermost groups is one module, matched by
  `artifactId`. A module that an aggregate report covers is read from that
  report only, and its own reports are ignored. When several aggregate reports
  cover a module, the first one in reactor module selector order counts, the
  root project first.
- A group that matches no module is listed under the group name and replaces
  nothing, also when that name equals the selector of a module.
- A group whose `artifactId` several reactor modules share cannot be assigned to
  one of them. When one of these modules has its own reports, the group is
  ignored and they are read from their own reports; otherwise the groups of that
  name are added up and listed under it.
- Every other module is read from its own reports. When it has several, for
  example `jacoco.xml` of the unit tests and `jacoco-it/jacoco.xml` of the
  integration tests, they are merged:
  - Module lines are united per source file: a line counts once and is covered
    when any report covers it. Without `<line>` data the best line total of the
    reports is used, which is a lower bound.
  - Every other counter is merged per class: the report with the most covered
    items wins, and the module counter is the sum of the merged classes. The
    class counters of the gap list, lines included, are merged the same way.
    The XML does not say which of these items each run covered, so they are a
    lower bound.

  For the exact union of all counters, merge the execution data with
  `jacoco:merge` and write one report from it.

A module is `stale` when one of the reports that count for it is older than a
file below its `target/classes` or `target/test-classes` directory, compiled
classes and copied resources alike. Sources are not compared, so a source edit
that was not compiled is not detected.

With more than 4096 report files, the newest 4096 are read, and the result
carries `incomplete` and `skipped_reports`; `get_jacoco_coverage_gaps` also sets
`incomplete` when its list is cut at the result limit.

## Arbitrary Maven goals and arguments

Use `run_maven` for lifecycle phases, plugin goals, profiles, properties and
Maven options that the structured tools do not offer. Each `arguments` item is
one argument, in order; do not include `mvn` or `mvnw`, and do not add shell quotes around items containing spaces. The server
selects the project's Maven Wrapper or configured Maven executable and starts
it from the canonical trusted `project_path`.

```json
{
  "tool": "run_maven",
  "arguments": {
    "project_path": "/work/trusted-projects/team-a/service",
    "arguments": ["--batch-mode", "clean", "install", "dependency:sources", "-Pdev", "-DskipTests", "-Dmessage=hello world"]
  }
}
```

Arguments are passed directly to the executable without shell interpretation.
An empty list (for a POM's default goal), empty items and repeated options are
accepted. NUL characters and non-string items are invalid MCP parameters. Maven
itself validates its options; unsupported options or failed goals return a
structured execution result rather than an MCP argument error.

A `run_maven` call (like `run_maven_lifecycle` and `run_maven_test`) drops the
cached project index and re-reads the reactor model, so index-backed tools such
as `get_class_source` rebuild it on the next request. Those tools read
`MAVEN_EXECUTION_REPO_PATH` when it is set (otherwise `$HOME/.m2/repository`),
which is also the repository that `run_maven` uses by default.

By default the host's settings apply. The server puts `--offline` (unless
`MAVEN_EXECUTION_NETWORK=true`) and `-Dmaven.repo.local=<path>` (when
`MAVEN_EXECUTION_REPO_PATH` is set) before your arguments, adds no other flag,
and rejects these arguments with an invalid-params error that names the argument:

| Rejected | Examples |
| --- | --- |
| Another POM, settings or toolchains file | `-f`, `--file`, `-s`, `--settings`, `-gs`, `--global-settings`, `-t`, `--toolchains`, `-gt`, and the Maven 4 `-ps`, `-is`, `-it` |
| A file of further options, which could hold any rejected argument | the Maven 4 `-af`, `--at-file` |
| Another local repository or Maven extension | `-Dmaven.repo.local` (also `maven.repo.local.*`), `-Dmaven.ext.class.path` |
| Another place for the Maven Wrapper to look for its distribution | `-Dmaven.user.home`, `-Duser.dir` |
| Goals that run programs or install arbitrary files | `exec:*`, `antrun:*`, `install:install-file`, also with a version (`exec:3.5.0:exec`) or by plugin coordinate |
| Publishing | any goal that starts with `deploy` (`deploy`, `deploy:*`), `site-deploy`, the deploy plugin by coordinate |
| Quoted arguments | an argument that starts or ends with `"`, which Maven would strip and join |

Every spelling that Maven reads as one of these options is rejected, such as an
attached value (`-fpom.xml`), bundled flags (`-Xf`), an abbreviated long option
(`--sett`), `-D` followed by the property as the next argument, or the
wrapper's own `--D` and `--system-prop`. An execution ID (`@id`) does not change
whether a goal is rejected.

Set `MAVEN_ALLOW_ARBITRARY_EXECUTION=true` in the MCP server environment to pass
every argument unchanged. The server then adds no flag at all, so
`MAVEN_EXECUTION_NETWORK` and `MAVEN_EXECUTION_REPO_PATH` do not apply to
`run_maven`: pass `--offline` or `-Dmaven.repo.local=/absolute/cache/path`
yourself when needed, and expect that options such as `-f` and `--settings` may
point outside the selected project and goals such as `deploy` may publish
artifacts.

The [Maven child environment](#maven-child-environment), Maven settings and
`.mvn` configuration still apply. The
rejected list is not a sandbox: other plugins, the project's own build
configuration and tests can still run programs, use the network or write files.
The trusted-directory check authorizes the starting project; it does not confine
Maven's filesystem or network access.

The response is an object with `status` (`success`, `build_failure`, `timeout`
or `runner_error`), optional `exit_code`, `duration_ms`, `timed_out`,
`output_cut_short` (see
[Processes that Maven leaves behind](#processes-that-maven-leaves-behind)),
`stdout_truncated`, `stderr_truncated`, `redaction_count`, `stdout` and
`stderr`. The optional `output` request field (`none`, `tail` by default, or
`full`) selects how much of `stdout` and `stderr` a successful run returns; see
"Raw Maven output". It does
not infer lifecycle-specific diagnostics or `policy_notice`. The existing
`run_maven_lifecycle` and `run_maven_test` tools retain their structured results
and automatic flags.

For structured tools, when an offline Maven run fails because a required remote
plugin or artifact is not cached locally, `build.policy_notice` explains that
the result may reflect an intentional security policy or missing MCP server configuration,
not necessarily a project error. It also names `MAVEN_EXECUTION_NETWORK=true` as
the opt-in setting for trusted projects. The optional field is omitted from
successful runs and failures unrelated to offline artifact resolution.

## Raw Maven output

Every Maven-backed tool (`run_maven`, `run_maven_lifecycle`, `run_maven_test`,
`get_effective_pom`, `get_dependency_tree`, `get_maven_classpath` and
`explain_dependency_resolution`) accepts the optional `output` selector for the
raw Maven `stdout` and `stderr`:

| `output` | Result |
| --- | --- |
| `tail` (default) | A successful run returns the whole lines within the last 4096 bytes of each stream; it is empty when the last line alone is longer. A `build_failure`, `timeout` or `runner_error` run keeps its full output, bounded by `MAX_MAVEN_OUTPUT_BYTES`. |
| `full` | The full bounded output of every run, as before. |
| `none` | Empty `stdout` and `stderr` for every run, including failures. |

The structured fields (`outcome`, `compiler_diagnostics`, `reactor_summary`,
the parsed `dependencies`, `artifacts` or `failures`, `report_status` and
`summary`) are derived from the full output and do not depend on `output`.
`stdout_truncated` and `stderr_truncated` are `true` whenever the returned
stream is partial: it reached `MAX_MAVEN_OUTPUT_BYTES` or the selector
shortened it. Request `output: "full"` to read the complete output of a
successful run. The captured output of a successful run that reached the limit
ends at a UTF-8 character boundary.

This is a **behavior change**: before, every run returned the complete bounded
output, which made almost every Maven-backed result larger than
`MAX_MCP_RESPONSE_BYTES`, so it became a `deferred_result` whose first page was
raw output. Results now list their structured fields before `build`, and
`build.run` lists `stdout` and `stderr` last, so even a paged result shows the
outcome first. Set `output: "full"` to keep the earlier output.

```json
{
  "tool": "run_maven_test",
  "arguments": {
    "project_path": "/work/trusted-projects/team-a/service",
    "test_class": "org.example.OrderServiceTest",
    "output": "tail"
  }
}
```

## Redaction and data minimization

Maven-backed responses pass through one shared redaction step before they are
returned or retained. It protects these fields:

- `stdout` and `stderr` of every Maven run, including the build diagnostics,
  compiler diagnostics and MCP error text derived from them;
- `failures[].class_name`, `failures[].test_name`, `failures[].message`,
  `failures[].exception_type`, `failures[].stack_trace`, `failures[].module`,
  `failures[].location.file`, `report_error` and `report_errors` of
  `run_maven_test` and `run_maven_lifecycle`, and the `failures` returned by
  `get_last_maven_test_failures`;
- `projects[].properties` and `error` of `get_effective_pom`;
- `error` of `explain_dependency_resolution`;
- `descriptor.properties` of `get_artifact_pom`.

The step replaces the complete value of an `Authorization` or
`Proxy-Authorization` header (scheme and credentials through the end of the
line, with any case and spacing) with `<redacted>`. It also replaces values after a
key that contains `password`, `passwd`, `passphrase`, `secret`, `token`,
`credential`, `api key`, `access key` or `private key`. The key forms are
`key=value`, `key: value`, quoted JSON and XML elements. An unquoted value runs
through the next whitespace. Text that is attached to a redacted value, up to the
next whitespace, is redacted with it unless it is only punctuation such as `,`,
`;` or `}`. After a colon without a space, as in compact JSON, only the text that
is attached without such punctuation is redacted. URL user information becomes
`<credentials>`. These formats also become `<redacted>`:

| Format | Matched by |
| --- | --- |
| Private-key block (PEM or PGP) | `-----BEGIN ... PRIVATE KEY-----` through the `END` marker, as one block; without an `END` marker, the following lines that start like key material |
| GitHub token | `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_` |
| `sk-` API key | `sk-` |
| Stripe secret key | `sk_live_`, `sk_test_` |
| Slack token | `xoxa-`, `xoxb-`, `xoxp-`, `xoxr-`, `xoxs-` |
| Google API key | `AIza` |
| npm token | `npm_` |
| GitLab personal access token | `glpat-` |
| AWS access key ID | `AKIA` |
| JSON Web Token | `eyJ`, three dot-separated parts |
| Command-line flag followed by a space | the value after a flag that ends in one of the words above, such as `--password <value>`, `--token <value>`, `--client-secret <value>` or `--api-key <value>`, and after `-p` when a password or passphrase flag stands earlier on the same line |
| Incoming webhook URL | the part after the host and fixed path of Slack (`hooks.slack.com`), Discord and Microsoft Teams webhooks |

Property values whose names contain one of those
words are masked completely; other property values only lose embedded
credentials, so values such as `java.version` stay intact. In Maven output and
test diagnostics, the project root, execution repository and home directory
become `<PROJECT_ROOT>`, `<MAVEN_REPOSITORY>` and `<HOME>`. A path is replaced
only as whole path components, so a home of `/home/u` leaves `/home/user2`
unchanged, and a `HOME` with fewer than two components, such as `/` or `/root`,
is not replaced. `redaction_count`
reports the number of actual replacements. Matching runs on the original UTF-8
text, so arbitrary Unicode output cannot crash a request. Long test failure
messages and stack traces are redacted before they are truncated.

Output that is cut to its end (a run beyond `MAX_MAVEN_OUTPUT_BYTES` or the
`tail` selector) keeps only whole lines, so it never starts after the key of a
value, and it is redacted again after the cut. Where the cut removed the start of
a private-key block or of a sensitive XML element, the rest of it is redacted
too.

Requested content is returned without redaction: `get_class_source`,
`get_declaration_source`, `get_declaration_doc`, `get_jar_entry` and the other
artifact tools do not redact source code or archive entries. Redaction is pattern-based. It does not
recognize a secret without a recognizable key, header or token format, a secret
split across lines, or custom header names. Values next to a sensitive word may
be redacted even when they are not secrets, such as the word after `--token` in
prose.

Diagnostics go only to stderr. MCP errors name archives by file name instead of
their absolute host path; log events do not name them at all. `RUST_LOG` can
raise the verbosity of `maven_mcp`, but MCP transport (`rmcp`) events are always
suppressed at every level, because they can quote complete requests,
notifications, cancellation reasons and responses. A panic logs only
its source file and line, never its payload. See [Debug logging](#debug-logging)
for the events and their privacy limits.

## Debug logging

The default filter is `maven_mcp=info`: startup (`MCP server ready for
request-scoped Maven projects`, `MCP server ready`), `shutdown requested` on
SIGINT, SIGTERM or SIGHUP, and warnings. An unset or invalid `RUST_LOG` falls back to
this default. stderr is never protocol output; stdout carries only JSON-RPC at
every level. Colors are used only when stderr is a terminal and `NO_COLOR` is
unset, so a host log file contains plain `key=value` fields.

To trace one session, set the filter in the host's `env` (or reproduce outside
the host with the same environment):

```bash
RUST_LOG=maven_mcp=debug \
MAVEN_TRUSTED_PROJECT_DIRECTORIES=/home/<user>/work/trusted-projects \
  /home/<user>/.local/share/maven-mcp/releases/current/maven-mcp 2>maven-mcp-debug.log
```

At debug level every `tools/call` request gets one `tool call started` and one
`tool call finished` event:

| Field | Meaning |
| --- | --- |
| `call_id` | Per-process, strictly increasing number assigned by the server; it is not the client's JSON-RPC id. |
| `tool` | The tool name as the router knows it, or `<unknown>` for any other name. |
| `outcome` | Finish only: `success`, `tool_error`, `invalid_params`, `unknown_tool`, `internal_error`, `error` (another MCP error code), `cancelled` (the client cancelled the request) or `dropped` (the call stopped without a result, for example at shutdown). |
| `duration_ms` | Finish only: whole milliseconds from start to finish. |

Every internal event of a call carries the span prefix
`tool_call{call_id=<n> tool=<name>}`, also for work on the blocking index
threads, so `grep 'call_id=7'` selects one call. The internal events are:

- Project access: `project path rejected` (`reason=invalid_project_path` or
  `outside_trusted_directories`), `project runner cache hit`, `project runner
  cache miss` (`reason=absent`, `maven_ran` or `project_changed`), `project
  runner discovered` (`modules`), `project runner discovery failed`.
- Project index: `project index cache hit`, `project index cache miss`,
  `project index invalidated`, `project index build started`, `project index
  build finished` (`result=retained`, `uncached`, `stale`, `invalid_params` or
  `internal_error`; on success also `jar_count`, `source_jar_count`,
  `class_count`, `unique_class_count`, `artifact_count`, `classpath_entries`,
  `persisted_classpath`, `records_reused`, `records_built`), `project index
  build stale; retrying`, `project cache invalidated` (`reason=maven_ran` or
  `refresh`), `project index evicted` (with the running `evictions` count,
  `retained_bytes` and `max_bytes`), and `project runner evicted` (with
  `retained_bytes` and `max_bytes`; runner evictions do not increment
  `evictions`).
- Runtime status: `runtime status published` with the published `entries`,
  `runners`, `hits`, `misses`, `evictions`, `invalidations` and
  `retained_bytes`, or `runtime status not published` with an `error_kind`.
- Maven children: `maven run started` (`operation`, `wait_ms` for the global
  Maven permit, `timeout_ms`) and `maven run finished` (`status=success`,
  `build_failure`, `timeout`, `runner_error` or `abandoned` for a cancelled
  request, `exit_code` when Maven exited, `timed_out`, `wait_ms`, `run_ms`,
  `duration_ms`, `stdout_truncated`, `stderr_truncated`, `redaction_count`, and
  `error_kind=permit`, `executable`, `java_selection`, `spawn`, `wait` or
  `output_read` for a runner error). `wait_ms` is the permit wait, `run_ms` the
  child run after it, and `duration_ms` their sum, the total from the start of
  the permit wait, for every operation. `operation` is `classpath`, `lifecycle`,
  `focused_test`, `effective_pom`, `dependency_tree`, `dependency_resolution` or
  `arguments`; `run_maven` is always `arguments`, because its argument vector is
  arbitrary.
- Lifecycle: `configuration summary` (limits, counts and switches only),
  `STDIO service initialized`, and `STDIO connection closed` (`reason=closed`,
  `cancelled`, `signal` or `join_error`).

Troubleshooting with the debug log:

1. Find the slow or failing call by its `tool call finished` event and note its
   `call_id`, `outcome` and `duration_ms`.
2. Select its internal events with `grep 'call_id=<n>'`. A `project index cache
   miss` followed by `project index build started` is a cold build; a repeated
   request for the same project shows `project index cache hit` instead.
3. In `maven run finished`, a large `wait_ms` means the call waited for another
   Maven run (one runs at a time per server); a large `run_ms` is Maven itself;
   `timed_out=true` reached `MAVEN_TIMEOUT_SECONDS`; truncation flags mean
   `MAX_MAVEN_OUTPUT_BYTES` was reached. The tool response carries the redacted
   output itself.
4. Frequent `project index evicted` events mean that `MAX_PROJECT_INDEXES` or
   `MAX_PROJECT_INDEX_BYTES` is too small for the projects in use.
5. Warnings such as `skipping malformed jar` name a stable `reason` and
   `error_kind`; use `diagnose_artifact` to find the affected artifact.

Privacy limits: no level logs request arguments, response bodies, search
expressions, source code, Maven arguments, Maven stdout or stderr, project or
repository paths, configured directories, Maven coordinates, archive or class
names, or error messages. Errors appear only as a closed `error_kind` category.
A debug log is still local diagnostic data; keep it out of version control and
issue reports unless you have reviewed it.

Local logs, MCP Inspector sessions, `target/promptfoo/`,
`target/mcp-test-report/`, `target/coverage/`, `target/real-maven-smoke/`,
benchmark results and
`maven-agent-log` reports can contain absolute paths, model output or
credentials. Keep them out of version control, issue reports and release
packages; a release contains only the built binaries and the public
documentation.

## Request-scoped jenv Java selection

Start the STDIO server with `maven-mcp --jenv` to resolve Java separately for
every Maven invocation. The server uses `JENV_ROOT` when set, otherwise
`$HOME/.jenv`, and runs that installation's `bin/jenv prefix` without a shell
from the request's canonical `project_path`. Inherited `JENV_VERSION` and
`JENV_DIR` values are deliberately ignored so an unrelated MCP host working
directory or shell override cannot replace the project's `.java-version`
selection.

The returned Java home must be absolute, readable, and contain executable
`bin/java`. Only the Maven child receives the resolved `JAVA_HOME` and a `PATH`
with that JDK's `bin` prepended; the MCP server environment is not mutated. Both
the jenv and the Maven child otherwise receive the
[Maven child environment](#maven-child-environment). A
missing jenv installation, unknown project version, or invalid JDK is returned
as a structured `runner_error`, and Maven is not started. Without `--jenv`, the
Maven child gets the `JAVA_HOME` and `PATH` of the server process.
