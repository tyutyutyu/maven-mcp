//! Maven repository layout: coordinates, attached JARs and containment in the repository.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use super::{ArtifactKey, JarIdentity};

/// Raised when an exact artifact path would resolve outside the configured repository.
#[derive(Debug)]
pub struct ArtifactOutsideRepository;

impl std::fmt::Display for ArtifactOutsideRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("artifact path resolves outside the configured Maven repository")
    }
}

impl std::error::Error for ArtifactOutsideRepository {}

pub(super) fn parse_exact_coordinate(coordinate: &str) -> Result<ArtifactKey> {
    let parts = coordinate.trim().split(':').collect::<Vec<_>>();
    if parts.len() != 3
        || parts.iter().any(|part| {
            part.is_empty()
                || part.contains(['/', '\\', '\0'])
                || *part == "."
                || *part == ".."
                || part.contains("..")
        })
        || parts[0].split('.').any(str::is_empty)
    {
        bail!("coordinate must use exact groupId:artifactId:version form");
    }
    Ok(ArtifactKey {
        group_id: parts[0].to_owned(),
        artifact_id: parts[1].to_owned(),
        version: parts[2].to_owned(),
    })
}

/// Resolves an exact artifact directory (or file inside it) beneath the repository,
/// following every existing component and rejecting any that leaves the canonical
/// repository root. Returns `None` when the path does not exist.
pub(super) fn contained_artifact_path(
    root: &Path,
    key: &ArtifactKey,
    file_name: Option<&str>,
) -> Result<Option<PathBuf>> {
    let canonical_root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("cannot access local Maven repository"),
    };
    let mut current = canonical_root.clone();
    let components = key
        .group_id
        .split('.')
        .chain([key.artifact_id.as_str(), key.version.as_str()])
        .chain(file_name);
    for component in components {
        let next = current.join(component);
        let metadata = match next.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => bail!("cannot inspect local artifact path"),
        };
        match next.canonicalize() {
            Ok(resolved) if resolved.starts_with(&canonical_root) => current = resolved,
            Ok(_) => return Err(ArtifactOutsideRepository.into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if metadata.file_type().is_symlink() {
                    ensure_dangling_symlink_contained(&next, &canonical_root)?;
                }
                return Ok(None);
            }
            Err(_) => bail!("cannot inspect local artifact path"),
        }
    }
    Ok(Some(current))
}

/// Maximum symlink hops followed for a dangling link, mirroring the usual OS limit.
const MAX_SYMLINK_HOPS: usize = 40;

/// Follows a dangling symlink chain to the deepest existing ancestor of its final
/// target and rejects it unless that ancestor resolves inside the repository, so an
/// outward link is never reported as an absent artifact.
fn ensure_dangling_symlink_contained(link: &Path, canonical_root: &Path) -> Result<()> {
    let mut link = link.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        let target = std::fs::read_link(&link)
            .map_err(|_| anyhow::anyhow!("cannot inspect local artifact path"))?;
        let target = link.parent().unwrap_or(canonical_root).join(target);
        let mut existing = target.as_path();
        let metadata = loop {
            match existing.symlink_metadata() {
                Ok(metadata) => break metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    existing = existing.parent().ok_or(ArtifactOutsideRepository)?;
                }
                Err(_) => bail!("cannot inspect local artifact path"),
            }
        };
        match existing.canonicalize() {
            Ok(resolved) if resolved.starts_with(canonical_root) => return Ok(()),
            Ok(_) => return Err(ArtifactOutsideRepository.into()),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && metadata.file_type().is_symlink() =>
            {
                link = existing.to_path_buf();
            }
            Err(_) => bail!("cannot inspect local artifact path"),
        }
    }
    Err(ArtifactOutsideRepository.into())
}

pub fn validate_exact_coordinate(coordinate: &str) -> Result<()> {
    parse_exact_coordinate(coordinate).map(|_| ())
}

/// Resolves the unclassified binary JAR of one exact version below the repository,
/// applying the shared containment rule. A version without a regular JAR file is an
/// explicit error, never an empty API.
pub(super) fn exact_binary_jar_path(root: &Path, key: &ArtifactKey) -> Result<PathBuf> {
    let jar_name = format!("{}-{}.jar", key.artifact_id, key.version);
    contained_artifact_path(root, key, Some(&jar_name))?
        .filter(|path| path.is_file())
        .with_context(|| {
            format!(
                "binary artifact version is not locally available: {}:{}:{}",
                key.group_id, key.artifact_id, key.version
            )
        })
}

pub(super) fn collect_repository_jars(root: &Path) -> Vec<PathBuf> {
    let mut jar_paths = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    reason = %"unreadable_entry",
                    error_kind = %error.io_error().map_or("symbolic_link_loop", |error| {
                        crate::log_safety::io_error_category(error.kind())
                    }),
                    "unable to inspect repository entry"
                );
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_file()
            || path.extension().and_then(|value| value.to_str()) != Some("jar")
        {
            continue;
        }
        jar_paths.push(path.to_owned());
    }
    jar_paths
}

pub(super) fn repository_identity(root: &Path, path: &Path) -> Option<JarIdentity> {
    let Some((key, classifier)) = parse_coordinate(root, path) else {
        tracing::debug!(reason = %"outside_maven_layout", "skipping jar");
        return None;
    };
    Some(JarIdentity {
        key,
        classifier,
        relative_path: relative_slash_path(root, path),
    })
}

/// `path` as written from `root`, both absolute and without `.` or `..` components: a path
/// outside `root` starts with `../`.
pub(crate) fn relative_slash_path(root: &Path, path: &Path) -> String {
    let shared = root
        .components()
        .zip(path.components())
        .take_while(|(left, right)| left == right)
        .count();
    root.components()
        .skip(shared)
        .map(|_| Component::ParentDir)
        .chain(path.components().skip(shared))
        .collect::<PathBuf>()
        .to_string_lossy()
        .replace('\\', "/")
}

/// Classifier of the sources JAR of an unclassified artifact.
pub(super) const SOURCES_CLASSIFIER: &str = "sources";

/// Classifier of the test JAR (`maven-jar-plugin:test-jar`).
pub(super) const TESTS_CLASSIFIER: &str = "tests";

/// Classifier of the sources JAR of the `tests` artifact (`maven-source-plugin:test-jar`).
pub(super) const TEST_SOURCES_CLASSIFIER: &str = "test-sources";

/// Classifier of the Javadoc JAR of an unclassified artifact.
pub(super) const JAVADOC_CLASSIFIER: &str = "javadoc";

/// Classifier of the Javadoc JAR of the `tests` artifact (`maven-javadoc-plugin:test-jar`).
pub(super) const TEST_JAVADOC_CLASSIFIER: &str = "test-javadoc";

/// The binary classifier whose sources a JAR with `classifier` contains, or `None` when it
/// is not a sources JAR: `sources` documents the unclassified artifact, `test-sources` the
/// `tests` artifact, and `{classifier}-sources` the artifact with that classifier.
pub(super) fn documented_classifier(classifier: Option<&str>) -> Option<Option<&str>> {
    match classifier? {
        SOURCES_CLASSIFIER => Some(None),
        TEST_SOURCES_CLASSIFIER => Some(Some(TESTS_CLASSIFIER)),
        other => other
            .strip_suffix("-sources")
            .filter(|documented| !documented.is_empty())
            .map(Some),
    }
}

/// The sibling sources JARs Maven may publish for the binary JAR `binary_jar` with the
/// parsed `classifier`, in preference order. With `base` the file stem without the
/// classifier (`{artifactId}-{version}` in the repository layout):
///
/// - no classifier: `{base}-sources.jar`;
/// - `tests`: `{base}-test-sources.jar`;
/// - any other classifier: the classifier-specific `{base}-{classifier}-sources.jar`, then
///   the plain `{base}-sources.jar` that Maven publishes for the whole artifact.
///
/// Sources JARs and paths that are not JAR files have no candidates.
pub(crate) fn source_jar_candidates(binary_jar: &Path, classifier: Option<&str>) -> Vec<PathBuf> {
    attached_jar_candidates(
        binary_jar,
        classifier,
        SOURCES_CLASSIFIER,
        TEST_SOURCES_CLASSIFIER,
    )
    .into_iter()
    .map(|(_, path)| path)
    .collect()
}

/// The sibling JARs attached to the binary JAR `binary_jar`, each with its classifier, in
/// preference order: of kind `attachment`, or `test_attachment` for the `tests` artifact.
pub(super) fn attached_jar_candidates(
    binary_jar: &Path,
    classifier: Option<&str>,
    attachment: &str,
    test_attachment: &str,
) -> Vec<(String, PathBuf)> {
    let Some(stem) = binary_jar
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".jar"))
        .filter(|stem| {
            !stem
                .strip_suffix(attachment)
                .is_some_and(|base| base.ends_with('-'))
        })
    else {
        return Vec::new();
    };
    let sibling = |base: &str, attached: String| {
        let path = binary_jar.with_file_name(format!("{base}-{attached}.jar"));
        (attached, path)
    };
    let classified = classifier.and_then(|classifier| {
        let base = stem.strip_suffix(classifier)?.strip_suffix('-')?;
        Some((classifier, base))
    });
    match classified {
        None => vec![sibling(stem, attachment.to_owned())],
        Some((TESTS_CLASSIFIER, base)) => vec![sibling(base, test_attachment.to_owned())],
        Some((classifier, base)) => vec![
            sibling(base, format!("{classifier}-{attachment}")),
            sibling(base, attachment.to_owned()),
        ],
    }
}

pub(super) fn parse_coordinate(root: &Path, path: &Path) -> Option<(ArtifactKey, Option<String>)> {
    let relative = path.strip_prefix(root).ok()?;
    let components = relative
        .components()
        .map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    if components.len() < 4 {
        return None;
    }
    let file_name = components.last()?.strip_suffix(".jar")?;
    let version = components.get(components.len() - 2)?.clone();
    let artifact_id = components.get(components.len() - 3)?.clone();
    let group_id = components[..components.len() - 3].join(".");
    let prefix = format!("{artifact_id}-{version}");
    let suffix = file_name
        .strip_prefix(&prefix)
        .or_else(|| timestamped_snapshot_suffix(file_name, &artifact_id, &version))?;
    let classifier = if suffix.is_empty() {
        None
    } else {
        Some(suffix.strip_prefix('-')?.to_owned())
    };
    Some((
        ArtifactKey {
            group_id,
            artifact_id,
            version,
        },
        classifier,
    ))
}

/// What follows `{artifactId}-{baseVersion}-{yyyyMMdd.HHmmss}-{buildNumber}` in the name of a
/// file that a remote repository published for the `-SNAPSHOT` version `version`; `None` for
/// every other name.
fn timestamped_snapshot_suffix<'a>(
    file_name: &'a str,
    artifact_id: &str,
    version: &str,
) -> Option<&'a str> {
    let digits = |value: &str| value.bytes().take_while(u8::is_ascii_digit).count();
    let base = version.strip_suffix("-SNAPSHOT")?;
    let rest = file_name
        .strip_prefix(artifact_id)?
        .strip_prefix('-')?
        .strip_prefix(base)?
        .strip_prefix('-')?;
    let (date, rest) = rest.split_once('.')?;
    let (time, rest) = rest.split_once('-')?;
    if date.len() != 8 || digits(date) != 8 || time.len() != 6 || digits(time) != 6 {
        return None;
    }
    let build_number = digits(rest);
    (build_number > 0).then(|| &rest[build_number..])
}
