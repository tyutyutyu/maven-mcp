//! Derives the local Maven repository root from the classpath entries Maven reported.
//!
//! The root is canonical, so it compares equal to the canonical entries the index builder
//! works with even when the repository or one of its parents is a symbolic link. It never
//! depends on the repository's name: a directory named `repository` is only a hint.

use std::{
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
};

const REPOSITORY_DIRECTORY_NAME: &str = "repository";

/// The classpath names entries of more than one local repository, so no single root can
/// attribute their coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MixedRepositories {
    pub first: PathBuf,
    pub second: PathBuf,
}

impl fmt::Display for MixedRepositories {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Maven classpath mixes entries from more than one local repository: {} and {}",
            self.first.display(),
            self.second.display()
        )
    }
}

impl std::error::Error for MixedRepositories {}

/// The canonical local repository root of `paths`, or `None` when no entry lies in a
/// recognizable repository.
///
/// 1. `configured` (`MAVEN_EXECUTION_REPO_PATH`) wins when any entry lies below it.
/// 2. Otherwise every entry that follows the `<group path>/<artifactId>/<version>/<file>`
///    layout names its candidate roots: the directories called `repository` above its group
///    directories (an entry inside the project only counts those below the project root). The
///    root is the innermost candidate shared by all such entries and lying at or above the
///    entries' common ancestor, so `/data/repository/m2/repository` resolves to the last and a
///    group such as `org.foo.repository.bar` does not move the root. Entries whose candidates
///    share nothing belong to different repositories, which is an error.
/// 3. Otherwise the root is the longest common ancestor of the group directories of those
///    entries; reactor outputs and other files that do not follow the layout take no part.
///
/// Step 3 cannot tell a second unnamed repository apart, and when every entry shares a group
/// prefix (or a single entry has a group segment called `repository`) it cannot see that the
/// shared part belongs to the group; `MAVEN_EXECUTION_REPO_PATH` settles those cases. Entries
/// are compared by their canonical paths; the raw spelling only adds candidate names, so
/// `~/.m2/repository -> store` is still recognized.
pub fn derive_repository_root(
    paths: &[PathBuf],
    project_root: &Path,
    configured: Option<&Path>,
) -> Result<Option<PathBuf>, MixedRepositories> {
    if let Some(repository) = configured {
        let repository = canonicalize_lenient(repository);
        if paths
            .iter()
            .any(|path| canonicalize_lenient(path).starts_with(&repository))
        {
            return Ok(Some(repository));
        }
    }
    let entries = layout_entries(paths, project_root);
    let structural = entries
        .iter()
        .map(|entry| entry.bound.clone())
        .reduce(|common, bound| common_ancestor(&common, &bound))
        .filter(|root| root.file_name().is_some());
    let mut shared: Option<Vec<PathBuf>> = None;
    for entry in entries.iter().filter(|entry| !entry.names.is_empty()) {
        let Some(previous) = shared.take() else {
            shared = Some(entry.names.clone());
            continue;
        };
        let common = previous
            .iter()
            .filter(|name| entry.names.contains(name))
            .cloned()
            .collect::<Vec<_>>();
        if common.is_empty() {
            return Err(MixedRepositories {
                first: previous[0].clone(),
                second: entry.names[0].clone(),
            });
        }
        shared = Some(common);
    }
    let named = shared.and_then(|names| {
        names.into_iter().find(|name| {
            structural
                .as_ref()
                .is_none_or(|structural| structural.starts_with(name))
        })
    });
    Ok(named.or(structural).map(|root| canonicalize_lenient(&root)))
}

/// One classpath entry that follows the repository layout.
struct LayoutEntry {
    /// The canonical directory above its group directories: the deepest root its layout allows.
    bound: PathBuf,
    /// Canonical ancestors of `bound` (at or above it) called `repository`, innermost first.
    names: Vec<PathBuf>,
}

fn layout_entries(paths: &[PathBuf], project_root: &Path) -> Vec<LayoutEntry> {
    paths
        .iter()
        .filter_map(|path| {
            let canonical = canonicalize_lenient(path);
            if !follows_layout(&canonical) {
                return None;
            }
            let bound = layout_root_bound(&canonical)?.to_owned();
            if !canonical.starts_with(project_root) {
                let mut names = named_ancestors(&bound, None);
                // The raw spelling may carry a name the canonical path lost to a link.
                for name in layout_root_bound(path)
                    .iter()
                    .flat_map(|raw| named_ancestors(raw, None))
                {
                    let name = canonicalize_lenient(&name);
                    if bound.starts_with(&name) && !names.contains(&name) {
                        names.push(name);
                    }
                }
                names.sort_by_key(|name| std::cmp::Reverse(name.components().count()));
                return Some(LayoutEntry { bound, names });
            }
            // Directory names above the project root say nothing about the repository layout.
            bound.starts_with(project_root).then(|| LayoutEntry {
                names: named_ancestors(&bound, Some(project_root)),
                bound,
            })
        })
        .collect()
}

/// The directory above the group directories of `entry`: the deepest root its layout allows.
fn layout_root_bound(entry: &Path) -> Option<&Path> {
    let group_directory = entry.parent()?.parent()?.parent()?;
    group_directory.file_name()?;
    group_directory.parent()
}

/// Whether `entry` is named `<artifactId>-<version>...` in an `<artifactId>/<version>` directory.
fn follows_layout(entry: &Path) -> bool {
    let version_directory = entry.parent();
    let (Some(file), Some(version), Some(artifact)) = (
        file_name(Some(entry)),
        file_name(version_directory),
        file_name(version_directory.and_then(Path::parent)),
    ) else {
        return false;
    };
    file.strip_prefix(&format!("{artifact}-{version}"))
        .is_some_and(|suffix| suffix.starts_with(['-', '.']))
}

fn file_name(path: Option<&Path>) -> Option<&str> {
    path?.file_name()?.to_str()
}

/// The ancestors of `directory` (itself included) named `repository`, innermost first, stopping
/// at `floor` when given.
fn named_ancestors(directory: &Path, floor: Option<&Path>) -> Vec<PathBuf> {
    directory
        .ancestors()
        .take_while(|ancestor| floor.is_none_or(|floor| *ancestor != floor))
        .filter(|ancestor| ancestor.file_name() == Some(OsStr::new(REPOSITORY_DIRECTORY_NAME)))
        .map(Path::to_owned)
        .collect()
}

fn common_ancestor(left: &Path, right: &Path) -> PathBuf {
    left.components()
        .zip(right.components())
        .take_while(|(left, right)| left == right)
        .map(|(component, _)| component)
        .collect()
}

/// Canonicalizes the longest existing prefix of `path` and appends the rest, so a missing
/// file below a symbolic link is still named by its canonical location. A path without an
/// existing prefix is returned unchanged.
pub(crate) fn canonicalize_lenient(path: &Path) -> PathBuf {
    let mut missing = Vec::<&OsStr>::new();
    let mut existing = path;
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(canonical, |location, name| location.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                existing = parent;
            }
            _ => return path.to_owned(),
        }
    }
}
