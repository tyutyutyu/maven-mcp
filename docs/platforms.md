# Platform support details

The first release supports Linux only, as native binaries (a container image is
not a substitute platform). Every target below is built and tested natively in
the required `verify` check:

| Target | CI runner | Verified in CI |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | `ubuntu-26.04` | full gate (format, Clippy, every test target, 80% line coverage), release build, binary check |
| `aarch64-unknown-linux-gnu` | `ubuntu-26.04-arm` | every test target, release build, binary check |

Runtime requirements on both targets: a Linux kernel with a mounted procfs at
`/proc`, and glibc 2.34 or newer (for example Ubuntu 22.04, Debian 12, or RHEL
9). That is the newest glibc symbol version the release binaries require; newer
functions such as `pidfd_spawnp` are weak references used only when present.
Both targets link with the `rust-lld` bundled in the pinned toolchain (on
`aarch64-unknown-linux-gnu` through `scripts/cc-rust-lld.sh`, configured in
`.cargo/config.toml`), because GNU ld would turn those weak references into a
hard glibc 2.39 requirement.
The binaries link only `libc`, `libm`, `libgcc_s`, and the dynamic loader;
SQLite is compiled in. `scripts/check-linux-binary.sh` fails CI when a release
binary needs a newer glibc symbol version or links another shared library. The
test suite itself runs on the Ubuntu 26.04 CI runners only. Maven runs in its own process group, which is killed when the
run ends, on timeout, cancellation, EOF, SIGINT, SIGTERM, and SIGHUP, and by the
kernel when the server ends without cleanup; `maven-mcp stats` decides whether an
instance is live from `/proc/<pid>` and its start time in `/proc/<pid>/stat`,
and reads RSS from `/proc/self/status`. It deletes a status file only for a
process proven gone; an unknown liveness keeps the file (see
[Runtime statistics](running.md#runtime-statistics)). Without a mounted procfs,
`maven-mcp stats` exits with an error instead of reporting any instance as live
or stale.

Not supported: macOS, Windows, the BSDs, and other operating systems. The
process-group cleanup and procfs checks above are Linux-specific, so building
for any non-Linux target stops with an explicit `compile_error!` that names
[Supported Platforms](../README.md#supported-platforms) rather than producing a
binary with untested behavior. Linux targets outside the table (for example
musl/Alpine, 32-bit, or other architectures) are untested and have no CI
coverage or release artifacts. A new platform needs a separate product decision
plus its own CI job.

Toolchains:

- Rust: development and CI use the exact toolchain pinned in
  `rust-toolchain.toml` (rustup installs it, with `clippy`, `rustfmt`, and
  `llvm-tools-preview`, on first use). The minimum supported Rust version is
  `rust-version` in `Cargo.toml` (1.89). A separate `MSRV` CI job checks every
  target with that version and the unchanged `Cargo.lock`.
- Node.js (only for MCP Inspector and the Promptfoo agent eval): the version
  pinned in `.node-version`, with the npm version pinned by `packageManager` in
  `tools/package.json`. The scripts reject a different Node.js major version
  and any npm version other than the exact `packageManager` pin; the `Node tools`
  CI job installs exactly that npm version and checks it. The tools are installed only by `npm ci` from
  `tools/package-lock.json`, which verifies every package against its recorded
  integrity hash. The scripts never call `npx`.
- Renovate proposes updates to the Rust toolchain pin, the Node.js version, the
  locked npm tools, Cargo crates, CI Cargo tools, and GitHub Actions on its weekly
  schedule (see [Dependency Maintenance](development.md#dependency-maintenance)). Every update
  must pass `verify`.
