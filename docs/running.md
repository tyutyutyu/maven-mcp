# Running and installing the server

## Native STDIO startup

```bash
cargo build --release --locked --bin maven-mcp
```

Alternatively, run the release build through Task from the repository root:

```bash
task dev:build-release
```

`task dev:build` creates a debug binary under `target/debug/` instead.

For day-to-day use, install a release archive (see
[Getting started](../README.md#getting-started)) or a verified, versioned local copy instead
of pointing an MCP host at the source worktree (see
[Versioned local installation](#versioned-local-installation)). Configure the
MCP host to run the installed binary and pass request `project_path` values in
tool calls. The host owns process startup, shutdown, and STDIO; there is no port,
URL, daemon, health endpoint, Docker image, or manual server lifecycle, and there
are no start or stop tasks. Startup is lightweight because no repository index is
built before initialization finishes.

Add `--jenv` to the server command when Maven children must use each project's
jenv-selected Java instead of relying on the MCP host's inherited `JAVA_HOME`
and `PATH`.

Runtime diagnostics are available without starting an MCP transport:

```bash
maven-mcp --version
maven-mcp stats
maven-mcp stats --json
```

`--version` prints the package version and the source commit embedded at build
time, for example `maven-mcp 0.1.0 (commit <40-hex commit>)`, or
`(commit unknown)` for a build made without the installation flow. The stats
command reads user-private runtime status files for live host-managed STDIO
instances; see [Runtime statistics](#runtime-statistics) for its fields, freshness
and liveness rules.

For local source-tree inspection, the bundled helper builds the binary and lets
MCP Inspector start it over STDIO:

```bash
scripts/run-inspector.sh
scripts/run-inspector.sh --cli --method tools/list
```

### Runtime statistics

`maven-mcp stats` prints one human-readable block per live instance of the
current user, and `maven-mcp stats --json` prints the same data as a versioned
document. Neither starts an MCP transport. The report goes to stdout. Exit code
`0` means a report was printed, including the empty report
(`No live maven-mcp instances.`, or `"instances": []` in JSON). Exit code `1`
means the report could not be produced, for example without a mounted procfs;
the reason goes to stderr. Exit code `2` is a command-line usage error. The
human-readable text is not a stable interface. Parse the JSON instead:

```json
{
  "schema_version": 1,
  "instances": [
    {
      "schema_version": 1,
      "binary_version": "0.1.0",
      "build_commit": "<40-hex commit or null>",
      "executable": "/home/me/.local/share/maven-mcp/versions/<id>/maven-mcp",
      "pid": 4242,
      "process_start_ticks": 81234,
      "started_unix_ms": 1767225600000,
      "updated_unix_ms": 1767225660000,
      "memory": { "rss_bytes": 52428800, "peak_rss_bytes": 73400320 },
      "config": {
        "max_results": 100,
        "max_source_bytes": 1048576,
        "max_project_indexes": 4,
        "max_project_index_bytes": 1073741824
      },
      "cache": {
        "entries": 1, "hits": 12, "misses": 1, "evictions": 0, "invalidations": 0,
        "retained_bytes": 3145728, "max_bytes": 1073741824, "runners": 2,
        "persisted_classpath_hits": 0, "persisted_record_hits": 0,
        "persisted_record_misses": 0
      },
      "projects": [
        {
          "project_path": "/work/app",
          "last_used_unix_ms": 1767225655000,
          "state": "ready",
          "index": {
            "jar_count": 41, "source_jar_count": 3, "class_count": 9120,
            "unique_class_count": 9050, "artifact_count": 41, "skipped_classes": 0,
            "skipped_oversized_classes": 0, "duplicate_entries": 0,
            "unaddressable_entries": 0, "stale_reactor_outputs": false
          },
          "estimated_bytes": 3080192,
          "classpath_entries": 43,
          "build_duration_ms": 1840
        },
        {
          "project_path": "/work/lib",
          "last_used_unix_ms": 1767225650000,
          "state": "not_indexed",
          "index": {
            "jar_count": 0, "source_jar_count": 0, "class_count": 0,
            "unique_class_count": 0, "artifact_count": 0, "skipped_classes": 0,
            "skipped_oversized_classes": 0, "duplicate_entries": 0,
            "unaddressable_entries": 0, "stale_reactor_outputs": false
          },
          "estimated_bytes": 0,
          "classpath_entries": null,
          "build_duration_ms": null
        }
      ]
    }
  ],
  "unknown_instances": 0
}
```

- `process_start_ticks` is the kernel start time of the process (field 22 of
  `/proc/<pid>/stat`). Together with `pid` it identifies the process. Process
  age is the difference between now and `started_unix_ms`. The human report
  shows it as `age_s`.
- `memory` is process-level RSS and peak RSS (`VmRSS`, `VmHWM`), or `null` when
  the kernel does not expose them. It is not divided among projects.
- `projects` lists every active canonical project: one with a cached Maven
  model, a running build, or a retained index. `state` is `ready` when an index
  is retained, `building` while a build without a retained index runs, and
  `not_indexed` when only the model is cached because the index was never built,
  was invalidated or was evicted. When the request of a running build is
  cancelled, the status is written again as soon as the build's remaining
  blocking work stops, so it does not stay `building`. `index`, `estimated_bytes`,
  `classpath_entries` and `build_duration_ms` describe the retained index. They
  are zero or `null` unless `state` is `ready`.
- `estimated_bytes` is an estimate of the heap retained by the index and its
  artifact stamps, not an allocator measurement. `cache.retained_bytes` adds
  the runners, running builds and pending index cache writes, which are charged
  against `MAX_PROJECT_INDEX_BYTES`.
- `classpath_entries` counts the JARs and class directories the index was built
  from. `build_duration_ms` is the wall-clock time from the start of classpath
  resolution (Maven, or a stored classpath) to the publication of the index.
- `unknown_instances` counts status files whose process could be proven neither
  live nor gone. They are kept and not listed.

Status files live in `MAVEN_MCP_RUNTIME_DIR`, by default
`$XDG_RUNTIME_DIR/maven-mcp` or `$HOME/.cache/maven-mcp/runtime`. The directory
has mode `0700` and each `<pid>.json` file has mode `0600`. Every instance writes
only its own file and replaces it atomically, so concurrent instances cannot
corrupt one another's status. Runner discovery, index builds, evictions and
invalidations are written immediately. Cache hits only change the counters and
the last-use time, so an instance writes them at most once per second. The file
therefore lags behind cache hits by at most one second, and a burst of hits
costs one write instead of one per hit. An instance removes its file on EOF,
SIGINT, SIGTERM and SIGHUP.

Runtime statistics are diagnostic only. When the status file cannot be created,
because the directory is not writable or not owned by you, or because none of
`MAVEN_MCP_RUNTIME_DIR`, `XDG_RUNTIME_DIR` and `HOME` is set, the server does not
fail. It logs one `warn` event on stderr, `runtime status unavailable`, with an
`error_kind` (never the path), and serves every request without publishing a
status file. `maven-mcp stats` then does not list that instance, exactly as for an
instance that has stopped. Set `MAVEN_MCP_RUNTIME_DIR` to a directory you own and
restart the session to restore the statistics.

Liveness is decided from Linux procfs. `maven-mcp stats` deletes a status file
only when its process is proven gone: `/proc/<pid>` does not exist, or the PID
now belongs to a process with a different start time (a reused PID). The file is
first moved to a private name and read again there, and it is deleted only while
it still holds the dead instance. A status that a new instance with the reused
PID published in the meantime is put back without overwriting a newer one. An access
error, an unexpected `/proc` entry or an unreadable start time leaves liveness
unknown. Such a file is kept and counted in `unknown_instances`. A status file
that is not valid JSON, or whose `pid` does not match its file name, is skipped
and kept. Without a mounted procfs the command fails instead of treating every
instance as gone. A status file written by an older version has no
`process_start_ticks`. It is identified by PID only, so it is listed while any
process holds that PID. Only the Linux targets under
[Supported Platforms](../README.md#supported-platforms) are supported. Other operating
systems do not build.

### Versioned local installation

`scripts/local-install.sh` (wrapped by the `install:*` tasks) installs immutable,
commit-identified release binaries outside the source worktree and selects them
through explicit aliases:

```bash
task install:candidate               # verify, build and install the clean HEAD
task install:status                  # show aliases and installed versions
task install:promote                 # stable -> candidate, previous -> old stable
task install:promote ID=0.1.0+0123456789ab
task install:rollback                # swap stable and previous
```

`install:candidate` refuses a worktree with uncommitted changes, runs the full
`scripts/test-pyramid.sh` gate, builds `cargo build --release --locked` with
`MAVEN_MCP_BUILD_COMMIT` set to the `HEAD` commit, takes the executable path from
Cargo's JSON artifact messages (so `CARGO_TARGET_DIR` or a configured target
cannot leave a stale `target/release` binary in its place), checks that `HEAD`
and the worktree did not change meanwhile and that the binary reports the `HEAD`
commit, and copies it with `verified=true` in `BUILD-INFO`. Builds without an
embedded commit (plain `cargo build`) are rejected.
`scripts/local-install.sh install --unverified <binary>` installs an already
built, commit-identified binary without the clean-tree check, the gate, or the
commit match, and records `verified=false`; `install:status` shows the flag of
every version. The install root is
`MAVEN_MCP_INSTALL_ROOT`, by default `${XDG_DATA_HOME:-$HOME/.local/share}/maven-mcp`,
and must be outside the source worktree:

```text
<root>/versions/<id>/maven-mcp    immutable copy of one identified binary
<root>/versions/<id>/BUILD-INFO   id, version, commit, verified, sha256, installed_at
<root>/candidate -> versions/<id>
<root>/stable    -> versions/<id>
<root>/previous  -> versions/<id>
```

The installation `<id>` is `<package version>+<first 12 commit characters>`, the
same value the server reports as MCP `initialize` `serverInfo.version`. An
installed version is never overwritten: reinstalling identical content is a
no-op, and different content under the same id is an error. Promotion and
rollback verify the target's SHA-256 and reported commit against `BUILD-INFO`,
then switch the symlinks atomically. Rollback swaps `stable` and `previous`, so
running it twice restores the original state. Hosts that are already running keep
their binary; a new host session starts the newly selected one. Installing a
candidate locally does not publish a release.

Point MCP hosts at `<root>/stable/maven-mcp` for everyday use, or at
`<root>/candidate/maven-mcp` while trying a candidate. Check the running version
with the host's server information, `maven-mcp stats`, or `--version` on the
alias path.
