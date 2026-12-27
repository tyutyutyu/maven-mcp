//! Which project root a request may use, and which Maven runs it.

use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use super::{ModuleLocation, WrapperEnvironment, wrapper_distribution};
use crate::config::ChildEnvironment;

/// The one error of every `project_path` that does not resolve inside a trusted directory
/// tree. It is the same whether the path exists or not, so it reveals nothing about the host.
pub const UNTRUSTED_PROJECT: &str = "project_path is not a trusted project: it must be an existing directory inside a directory configured by MAVEN_TRUSTED_PROJECT_DIRECTORIES";

/// Resolves the absolute `path` like `canonicalize`, but returns `None` unless the result is
/// inside a `trusted` directory, and never looks up an entry that is neither inside one nor on
/// the way to one. Otherwise `<outside>/name/../..` would tell whether `name` exists.
pub fn resolve_trusted_path(path: &Path, trusted: &[PathBuf]) -> Option<PathBuf> {
    resolve_within(path, trusted).ok()
}

/// Why [`resolve_within`] cannot resolve a path.
#[derive(Debug)]
pub(super) enum Unresolved {
    /// The path leaves the trusted directories, or a symbolic link in it leads nowhere, so
    /// that where it points stays unknown.
    Outside,
    Missing,
    Unreadable(std::io::Error),
}

/// Like [`resolve_trusted_path`], and tells why a path does not resolve.
pub(super) fn resolve_within(path: &Path, trusted: &[PathBuf]) -> Result<PathBuf, Unresolved> {
    let reachable = |candidate: &Path| {
        trusted
            .iter()
            .any(|directory| candidate.starts_with(directory) || directory.starts_with(candidate))
    };
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            if !resolved.is_dir() {
                return Err(Unresolved::Missing);
            }
            resolved.pop();
            continue;
        }
        resolved.push(component);
        if !reachable(&resolved) {
            return Err(Unresolved::Outside);
        }
        resolved = match resolved.canonicalize() {
            Ok(canonical) => canonical,
            Err(_) if resolved.is_symlink() => return Err(Unresolved::Outside),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(Unresolved::Missing);
            }
            Err(error) => return Err(Unresolved::Unreadable(error)),
        };
        if !reachable(&resolved) {
            return Err(Unresolved::Outside);
        }
    }
    if trusted
        .iter()
        .any(|directory| resolved.starts_with(directory))
    {
        Ok(resolved)
    } else {
        Err(Unresolved::Outside)
    }
}

/// Whether the canonical `directory` still resolves to itself.
pub(super) fn is_in_place(directory: &Path) -> bool {
    directory
        .canonicalize()
        .is_ok_and(|current| current == directory)
}

/// The directories of `locations` outside `root`, each with its spelling from `root`,
/// innermost first.
pub(super) fn outside_directories(
    root: &Path,
    locations: &BTreeMap<String, ModuleLocation>,
) -> Vec<(PathBuf, String)> {
    let mut directories = locations
        .values()
        .map(|location| &location.directory)
        // A filesystem root or a top-level directory would match unrelated paths.
        .filter(|directory| !directory.starts_with(root) && directory.components().count() > 2)
        .map(|directory| {
            let relative = crate::index::relative_slash_path(root, directory);
            (directory.clone(), relative)
        })
        .collect::<Vec<_>>();
    directories.sort_by_key(|(directory, _)| std::cmp::Reverse(directory.components().count()));
    directories.dedup();
    directories
}

/// The project checks of `canonical_project_root` for a `root` that passed the trust check.
/// The root is never replaced by what it resolves to now: unless it still resolves to itself,
/// it is refused with `UNTRUSTED_PROJECT` and nothing is reported about where it leads.
pub fn recheck_project_root(root: PathBuf) -> Result<PathBuf> {
    let is_directory = root.is_dir();
    let has_pom = root.join("pom.xml").is_file();
    // Resolved after the probes, so their answers are only reported for a root still in place.
    if !root.canonicalize().is_ok_and(|current| current == root) {
        bail!(UNTRUSTED_PROJECT);
    }
    if !is_directory {
        bail!("project_path must be a directory");
    }
    if !has_pom {
        bail!("project_path must contain a pom.xml");
    }
    Ok(root)
}

pub fn canonical_project_root(project_path: &Path) -> Result<PathBuf> {
    if !project_path.is_absolute() {
        bail!("project_path must be an absolute path");
    }
    let root = project_path
        .canonicalize()
        .context("project_path must be a readable directory")?;
    if !root.is_dir() {
        bail!("project_path must be a directory");
    }
    if !root.join("pom.xml").is_file() {
        bail!("project_path must contain a pom.xml");
    }
    Ok(root)
}

#[derive(Debug, Clone)]
pub(super) enum MavenExecutable {
    Wrapper(PathBuf),
    System(PathBuf),
}

impl MavenExecutable {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Wrapper(path) | Self::System(path) => path,
        }
    }
}

pub(super) const WRAPPER_NOT_EXECUTABLE: &str = "the Maven Wrapper `mvnw` in the project root is not executable; run `chmod +x mvnw` in that directory";

/// Neither the project's Maven Wrapper nor `MAVEN_EXECUTABLE` yields a Maven to run. Unlike
/// a rejected project path or POM, the request did not cause this.
#[derive(Debug)]
pub struct UnusableExecutable(pub(super) anyhow::Error);

impl std::fmt::Display for UnusableExecutable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for UnusableExecutable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

pub(super) fn select_executable(
    root: &Path,
    configured: Option<&Path>,
    network_enabled: bool,
    environment: &ChildEnvironment,
) -> Result<MavenExecutable> {
    let wrapper = root.join("mvnw");
    if wrapper.is_file() && root.join(".mvn/wrapper/maven-wrapper.properties").is_file() {
        // Never fall back to `MAVEN_EXECUTABLE`, which may be another Maven version.
        if !is_executable(&wrapper)? {
            bail!(WRAPPER_NOT_EXECUTABLE);
        }
        if !network_enabled {
            wrapper_distribution::require_cached(root, &WrapperEnvironment::of_child(environment))?;
        }
        return Ok(MavenExecutable::Wrapper(wrapper));
    }
    let configured = configured.context(
        "MAVEN_EXECUTABLE must be an absolute executable path when no Maven Wrapper is available",
    )?;
    if !configured.is_absolute() {
        bail!("MAVEN_EXECUTABLE must be absolute");
    }
    let configured = configured
        .canonicalize()
        .context("MAVEN_EXECUTABLE must exist")?;
    if !is_executable(&configured)? {
        bail!("MAVEN_EXECUTABLE is not executable");
    }
    Ok(MavenExecutable::System(configured))
}

/// Deepest installation below `wrapper/dists`: `<distribution>/<hash>/<home>` (newer
/// wrappers unpack one level higher).
const WRAPPER_DISTRIBUTION_DEPTH: usize = 3;

/// Upper bound of directories visited while looking for Maven Wrapper installations.
const MAX_WRAPPER_DISTRIBUTION_ENTRIES: usize = 4096;

/// Every Maven installation the Maven Wrapper has unpacked: a directory with `bin/mvn`.
pub(super) fn wrapper_distribution_homes() -> Vec<PathBuf> {
    let user_home = std::env::var_os("MAVEN_USER_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".m2")));
    let Some(user_home) = user_home else {
        return Vec::new();
    };
    WalkDir::new(user_home.join("wrapper/dists"))
        .follow_links(false)
        .max_depth(WRAPPER_DISTRIBUTION_DEPTH)
        .into_iter()
        .filter_map(Result::ok)
        .take(MAX_WRAPPER_DISTRIBUTION_ENTRIES)
        .filter(|entry| entry.file_type().is_dir() && entry.path().join("bin/mvn").is_file())
        .map(walkdir::DirEntry::into_path)
        .collect()
}

pub(super) fn is_executable(path: &Path) -> Result<bool> {
    let metadata = path.metadata()?;
    Ok(metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

pub(super) fn canonicalize_directory(path: &Path, name: &str) -> Result<PathBuf> {
    // Checked at startup too, but the directory can disappear while the server runs.
    let path = path
        .canonicalize()
        .with_context(|| format!("{name} must name an existing directory; create it again"))?;
    if !path.is_dir() {
        bail!("{name} must be a directory");
    }
    Ok(path)
}
