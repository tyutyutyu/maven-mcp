# Releases

`maven-mcp` is in **beta**. Releases are native Linux builds for the
[supported targets](../README.md#supported-platforms) and are published to two channels:

| Channel | What it contains | Install |
| --- | --- | --- |
| [GitHub Releases](https://github.com/tyutyutyu/maven-mcp/releases) | one archive per target, `maven-mcp-<version>-x86_64-unknown-linux-gnu.tar.gz` and `maven-mcp-<version>-aarch64-unknown-linux-gnu.tar.gz`, each with a `.sha256` checksum file | download, verify, extract ([below](#upgrade-and-rollback)) |
| [crates.io](https://crates.io/crates/maven-mcp) | the source package | `cargo install maven-mcp --version <version> --locked` |

Every beta release is marked as a GitHub pre-release. A release archive holds
the commit-identified `maven-mcp` server binary plus `LICENSE`, `README.md`,
and `CHANGELOG.md`, and nothing else. The binary is the native STDIO MCP
server; a release is not an OCI image, and no container image is published.
There is no in-app self-update: upgrades are explicit user actions.

The mandatory integrity artifact is the SHA-256 checksum of each archive.
Releases are not signed, and no SBOM or build-provenance attestation is
published, because no channel or user requirement exists for them yet. The
archives are reproducible instead: rebuilding the release tag with the pinned
toolchain (`task release:archive` on the tag checkout) produces the same
SHA-256 (see [Creating a release](#creating-a-release)).

## Versioning and compatibility

- The `version` in `Cargo.toml` is the only version source. `Cargo.lock`, the
  `CHANGELOG.md` section, the `v<version>` Git tag, the archive names,
  `maven-mcp --version`, and the MCP `initialize` `serverInfo` (name
  `maven-mcp`, version `<version>`) all derive from it. Release archives and
  [local installations](running.md#versioned-local-installation) embed the source commit,
  so their `serverInfo.version` is `<version>+<12-hex commit>` as SemVer build
  metadata; `cargo install` builds report the plain `<version>` and
  `(commit unknown)`. `tests/mcp_interface.rs` and `scripts/release.sh check`
  fail when these sources disagree.
- Versions follow [Semantic Versioning 2.0.0](https://semver.org/). The beta
  is the `0.y.z` series, starting with `0.1.0`. While the major version is `0`,
  a minor bump (`0.1.x` to `0.2.0`) may contain breaking changes, and a patch
  bump (`0.1.0` to `0.1.1`) contains only backward-compatible fixes and
  additions. A pre-release suffix such as `0.2.0-rc.1` marks a candidate.
  `1.0.0` ends the beta; from then on, only a major bump may break the public
  interface.
- The public interface is: MCP tool names, their input schemas, `outputSchema`
  and structured response shapes, and error semantics; the `maven-mcp`,
  `maven-agent-log`, and `maven-benchmark` commands and flags, including the
  `stats --json` fields; the [environment variables](../README.md#environment-variables);
  and the supported platforms. Adding an optional input or an additive JSON
  output field is backward compatible. Not public: the Rust library API of the
  `maven_mcp` crate, human-readable text and log output, runtime status files,
  and the on-disk index cache format, which is derived data and is rebuilt when
  it changes.

## Maturity, support and deprecation

- **Maturity.** `maven-mcp` is beta software. In the `0.y.z` releases, the
  documented features work and are tested, but the public interface above can
  still change between minor versions. GitHub marks every beta release as a
  pre-release.
- **Supported platforms.** Only the Linux targets in
  [Supported Platforms](../README.md#supported-platforms) are supported. They are the only
  targets that get release archives, CI coverage and fixes. Removing a supported
  target is a breaking change. Adding a target needs a separate decision and its
  own CI job. The minimum supported Rust version (1.89) applies to crates.io
  builds. During the beta it is raised only in a minor release, and the raise is
  listed under `Changed` in the changelog.
- **Compatibility promise.** A patch release (`0.y.z` to `0.y.z+1`) never breaks
  the public interface. A minor release (`0.y` to `0.y+1`) may break it. From
  `1.0.0` on, only a major release may break it.
- **Breaking changes.** A breaking change is any of these:
  - a removed or renamed tool, input field, output field, command, flag,
    `stats --json` field or environment variable;
  - an optional input that becomes required;
  - a changed type or meaning of a field;
  - a stricter accepted input;
  - a changed default that alters results;
  - a change between an empty success and an MCP error;
  - a removed supported platform.

  Every breaking change ships in a minor release (a major one after `1.0.0`). Its
  changelog entry starts with **Breaking:** and says what to change.
- **Deprecation.** A part of the public interface that has a replacement is
  deprecated before it is removed. The deprecation appears in four places:
  - an entry in the changelog's `Deprecated` group that names the replacement;
  - a note in the README or its linked documents;
  - for MCP tools and fields, a description that starts with `Deprecated:`;
  - for CLI flags and environment variables, a warning on stderr.

  A deprecated part keeps working unchanged until it is removed. During the beta,
  removal comes no earlier than the next minor release after the deprecation was
  released. From `1.0.0` on, removal comes only in a major release. The removal
  is a `Removed` changelog entry marked **Breaking:**. A part without a
  replacement, or a change forced by a security problem, can skip the
  deprecation step. It still follows the versioning rules: a minor release during
  the beta, a major release after it.
- **Support period.** During the beta, only the latest release is supported.
  Fixes, including security fixes, ship only as a new release of the newest
  `0.y` series. They are never backported to older series. Report a problem only
  after you reproduce it on the latest release; see [SUPPORT.md](../SUPPORT.md),
  and report vulnerabilities privately as described in
  [SECURITY.md](../SECURITY.md). Older archives stay downloadable.
  A broken crates.io version may be yanked. There is no long-term support line.
  The support period for stable versions will be published with `1.0.0`.

## Changelog and release notes

[`CHANGELOG.md`](../CHANGELOG.md) follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Every pull request
with a user-facing change adds an entry under `## [Unreleased]`, in the `Added`,
`Changed`, `Deprecated`, `Removed`, `Fixed`, or `Security` group. A user-facing
change is anything in the public interface above, a default or limit, the
platform support, the packaging, or documented behavior; a breaking change
starts with **Breaking:**. Changes with no user-visible effect (internal
refactors, tests, CI) need no entry. The pull request template asks for this
confirmation.

A release moves the `Unreleased` entries into a `## [<version>] - YYYY-MM-DD`
section and leaves an empty `Unreleased` heading. That section, printed by
`scripts/release.sh notes <version>`, is the GitHub Release body. The release
check refuses a tag without a dated, non-empty section for its version.

## Upgrade and rollback

Upgrades and rollbacks only replace the binary that the MCP host starts. A host
session that is already running keeps its binary, so restart the host session
(or its MCP server) afterwards. Configuration is environment variables only,
and no data needs migration: the [persistent index cache](index-lifecycle.md#persistent-index-cache)
keeps the entries of each tool version apart and rebuilds on a format change,
so both upgrading and downgrading reuse or rebuild it safely.

From GitHub Releases, keep each version in its own directory and point the MCP
host at a `current` symlink: the installation in step 2 of
[Getting started](../README.md#getting-started) does exactly that, and checks the archive with
`sha256sum --check`. Configure the host command as `<releases>/current/maven-mcp`.
To upgrade, run the same step with the new version; the previous directory stays
in place. To roll back, point `current` at the previous directory again, for
example
`ln -sfn maven-mcp-0.1.0-x86_64-unknown-linux-gnu "${releases}/current"`.
Verify either step with `"${releases}/current/maven-mcp" --version`, which must
print the selected version and its commit, and with the `serverInfo.version`
the host reports after the restart. From a source checkout,
`scripts/release.sh verify-archive <archive>` (`task release:verify-archive
ARCHIVE=<archive>`) additionally checks the exact archive contents and that the
extracted binary reports the archive's version.

From crates.io, `cargo install` builds the selected version from source with
the locked dependencies into `~/.cargo/bin`:

```bash
cargo install maven-mcp --version 0.1.0 --locked              # install or upgrade
cargo install maven-mcp --version <previous> --locked --force # roll back
maven-mcp --version
```

Add `--bin maven-mcp` to install only the server; otherwise the package's other
binaries (`maven-agent-log`, `maven-benchmark`, and the `maven-eval-fixture`
test helper) are installed too. The crates.io build needs Rust 1.89 (the
minimum supported Rust version) or newer on a
[supported platform](../README.md#supported-platforms).

## Creating a release

Maintainers create a release in three steps; publication needs the approval of
the protected `release` GitHub environment, which holds the
`CARGO_REGISTRY_TOKEN` crates.io API token.

1. On a branch, set the new `version` in `Cargo.toml`, run
   `cargo update --workspace --offline` so `Cargo.lock` records it, move the
   `Unreleased` changelog entries into the dated version section, and check the
   result with `task release:check TAG=v<version>`. Merge the pull request after
   `verify` passes.
2. Tag the merge commit on `main` and push the tag:
   `git tag -a v<version> -m "maven-mcp <version>"` and
   `git push origin v<version>`.
3. The `Release` workflow (`.github/workflows/release.yml`) then runs the
   complete `Verify` workflow on the tag, requires the tag to be on `main`, runs
   `scripts/release.sh check --tag` and `cargo publish --dry-run --locked`, and
   creates a draft GitHub pre-release with the changelog notes. On a native
   runner per target, `scripts/release.sh archive` builds the clean tag with the
   commit embedded, remapped source paths, and `SOURCE_DATE_EPOCH` set to the
   commit time, checks the binary with `scripts/check-linux-binary.sh`, writes
   a deterministic archive (sorted entries, fixed owner, mode, and mtime, and
   `gzip -n`) and its `.sha256`, verifies them, and uploads both. After the
   `release` environment is approved, the workflow runs `cargo publish --locked`
   and publishes the GitHub Release.

`scripts/release.sh check` also checks the crates.io package manifest
(`cargo package --list`), and `verify-archive` checks every archive entry: a
release must not contain private workspace data (`.backlog/`, `.brv/`, private
`docs/` such as `docs/decisions/` and `docs/testing.md`, local agent
configuration), build, test log, or evaluation output (`target/`, Promptfoo
results and reports, MCP test reports, coverage, benchmark results, `*.log`),
or credential files (`.env*`, `.npmrc`, `.netrc`, `credentials*`,
`settings-security.xml`, private keys). The package itself is an allowlist:
`Cargo.toml` `include` admits only `src/**/*.rs`, `Cargo.lock`, `LICENSE`,
`README.md`, `CHANGELOG.md`, and `docs/*.md`.

If a job fails before the crates.io publication, delete the draft release and
the tag, fix the problem on `main`, and tag again. A published crates.io version
is immutable: fix a broken release with a new patch version, and `cargo yank`
the broken one if needed. Creating a local candidate installation never
publishes anything.
