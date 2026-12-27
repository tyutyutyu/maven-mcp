//! Reactor module outputs and the identity of every selected classpath entry.

use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::Result;
use serde::Deserialize;

use super::{
    ArtifactKey, JarIdentity, SOURCES_CLASSIFIER, TEST_SOURCES_CLASSIFIER, TESTS_CLASSIFIER,
    relative_slash_path, repository_identity, repository_root::canonicalize_lenient,
    source_jar_candidates,
};

/// The class directories that Maven's default layout puts below a module's `target`.
const CLASS_DIRECTORIES: [&str; 2] = ["classes", "test-classes"];

pub(super) fn scoped_identity(
    repository_root: Option<&Path>,
    reactor: &ReactorLayout<'_>,
    path: &Path,
) -> Result<JarIdentity, UnindexedReason> {
    if let Some(repository_root) = repository_root
        && path.starts_with(repository_root)
    {
        return repository_identity(repository_root, path)
            .ok_or(UnindexedReason::NotMavenRepositoryLayout);
    }
    let Some(module_pom) = reactor.output_module(path) else {
        return Err(UnindexedReason::OutsideRepositoryAndReactor);
    };
    reactor_identity(reactor, &module_pom, path).ok_or(UnindexedReason::UnresolvedReactorCoordinate)
}

/// The project root and its reactor modules, as discovered from the POMs: each module is its
/// directory, or its POM file when that is not the directory's `pom.xml`. A module may lie
/// outside the root.
#[derive(Debug, Clone, Copy)]
pub struct ReactorLayout<'a> {
    pub root: &'a Path,
    pub modules: &'a [PathBuf],
}

impl ReactorLayout<'_> {
    /// The POM of the innermost module whose `target` build directory contains `path`. A
    /// directory's `pom.xml` wins over other POM files of the same directory.
    pub(crate) fn output_module(&self, path: &Path) -> Option<PathBuf> {
        self.modules
            .iter()
            .filter_map(|module| {
                let is_pom_file =
                    module.extension().is_some_and(|value| value == "xml") && module.is_file();
                let (directory, pom) = if is_pom_file {
                    (module.parent()?, module.clone())
                } else {
                    (module.as_path(), module.join("pom.xml"))
                };
                path.starts_with(directory.join("target"))
                    .then(|| ((directory.components().count(), !is_pom_file), pom))
            })
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, pom)| pom)
    }

    /// The POM of the module whose `target/classes` or `target/test-classes` directory `path`
    /// names while nothing exists there: that module is not built. `None` for every other
    /// path, also for one that exists but cannot be read.
    pub(crate) fn unbuilt_output(&self, path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?.to_str()?;
        if !CLASS_DIRECTORIES.contains(&name) {
            return None;
        }
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => return None,
        }
        let path = canonicalize_lenient(path);
        let pom = self.output_module(&path)?;
        (path.parent()? == pom.parent()?.join("target")).then_some(pom)
    }

    /// Whether `pom` is the root's or that of a module directory, so it may be read.
    fn holds(&self, pom: &Path) -> bool {
        pom.starts_with(self.root)
            || self
                .modules
                .iter()
                .any(|module| pom.parent() == Some(module.as_path()) || pom == module)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnindexedClasspathEntry {
    pub path: PathBuf,
    pub reason: UnindexedReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnindexedReason {
    /// The selected file or directory does not exist.
    Missing,
    /// Below the local repository but not at an `group/artifact/version/file` location.
    NotMavenRepositoryLayout,
    /// Neither below the local repository nor below a reactor module build directory.
    OutsideRepositoryAndReactor,
    /// A reactor output whose module groupId, artifactId or version cannot be resolved.
    UnresolvedReactorCoordinate,
}

impl UnindexedReason {
    pub fn description(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::NotMavenRepositoryLayout => "not in Maven repository layout",
            Self::OutsideRepositoryAndReactor => {
                "outside the local repository and the reactor build directories"
            }
            Self::UnresolvedReactorCoordinate => {
                "reactor output without resolvable module coordinates"
            }
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReactorPom {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    parent: Option<ReactorPomParent>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReactorPomParent {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    relative_path: Option<String>,
}

const MAX_REACTOR_PARENT_DEPTH: usize = 16;

const MAX_INTERPOLATION_DEPTH: usize = 8;

fn read_reactor_pom(path: &Path) -> Option<ReactorPom> {
    let xml = crate::config::read_bounded_xml(path).ok()?;
    quick_xml::de::from_str(&xml).ok()
}

/// Properties visible to a module POM: its own over those of its parents inside the reactor.
fn inherited_properties(
    reactor: &ReactorLayout<'_>,
    module_pom: &Path,
    pom: &ReactorPom,
) -> BTreeMap<String, String> {
    let mut chain = Vec::new();
    let mut current = module_pom.to_owned();
    let mut parent = pom
        .parent
        .as_ref()
        .map(|parent| parent.relative_path.clone());
    while let Some(relative_path) = parent
        && chain.len() < MAX_REACTOR_PARENT_DEPTH
    {
        let relative_path = relative_path.unwrap_or_else(|| "../pom.xml".to_owned());
        if relative_path.trim().is_empty() {
            break;
        }
        let Some(directory) = current.parent() else {
            break;
        };
        let mut candidate = directory.join(relative_path.trim());
        if candidate.is_dir() {
            candidate.push("pom.xml");
        }
        let Ok(candidate) = candidate.canonicalize() else {
            break;
        };
        if !reactor.holds(&candidate) || candidate == current {
            break;
        }
        let Some(parent_pom) = read_reactor_pom(&candidate) else {
            break;
        };
        parent = parent_pom
            .parent
            .as_ref()
            .map(|parent| parent.relative_path.clone());
        chain.push(parent_pom.properties);
        current = candidate;
    }
    let mut properties = BTreeMap::new();
    for inherited in chain.into_iter().rev() {
        properties.extend(inherited);
    }
    properties.extend(pom.properties.clone());
    properties
}

/// `-Dname=value` user properties from `.mvn/maven.config`; they override POM properties.
fn maven_config_properties(reactor_root: &Path) -> BTreeMap<String, String> {
    let Ok(config) = fs::read_to_string(reactor_root.join(".mvn/maven.config")) else {
        return BTreeMap::new();
    };
    let mut properties = BTreeMap::new();
    let mut tokens = config.split_whitespace();
    while let Some(token) = tokens.next() {
        let definition = match token {
            "-D" | "--define" => tokens.next(),
            _ => token
                .strip_prefix("--define=")
                .or_else(|| token.strip_prefix("-D")),
        };
        if let Some((name, value)) = definition.and_then(|definition| definition.split_once('=')) {
            properties.insert(name.to_owned(), value.to_owned());
        }
    }
    properties
}

fn interpolate(value: &str, lookup: &BTreeMap<String, String>, depth: usize) -> Option<String> {
    let mut resolved = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let end = rest[start..].find('}')? + start;
        let name = &rest[start + 2..end];
        if depth == 0 {
            return None;
        }
        let replacement = interpolate(lookup.get(name)?, lookup, depth - 1)?;
        resolved.push_str(&rest[..start]);
        resolved.push_str(&replacement);
        rest = &rest[end + 1..];
    }
    resolved.push_str(rest);
    Some(resolved)
}

/// Resolves a module's coordinate the way Maven interpolates it for CI-friendly versions:
/// inherited groupId/version, POM properties of the module and its in-reactor parents, and
/// `.mvn/maven.config` user properties.
fn reactor_module_coordinate(
    reactor: &ReactorLayout<'_>,
    module_pom: &Path,
) -> Option<ArtifactKey> {
    let pom = read_reactor_pom(module_pom)?;
    let parent = pom.parent.as_ref();
    let raw_group = pom
        .group_id
        .clone()
        .or_else(|| parent.and_then(|parent| parent.group_id.clone()))?;
    let raw_version = pom
        .version
        .clone()
        .or_else(|| parent.and_then(|parent| parent.version.clone()))?;
    let raw_artifact = pom.artifact_id.clone()?;
    let mut lookup = inherited_properties(reactor, module_pom, &pom);
    for (name, value) in [
        ("groupId", &raw_group),
        ("artifactId", &raw_artifact),
        ("version", &raw_version),
    ] {
        for prefix in ["project", "pom"] {
            lookup.insert(format!("{prefix}.{name}"), value.clone());
        }
    }
    if let Some(parent) = parent {
        for (name, value) in [
            ("groupId", &parent.group_id),
            ("artifactId", &parent.artifact_id),
            ("version", &parent.version),
        ] {
            if let Some(value) = value {
                lookup.insert(format!("project.parent.{name}"), value.clone());
                lookup.insert(format!("parent.{name}"), value.clone());
            }
        }
    }
    lookup.extend(maven_config_properties(reactor.root));
    let resolve = |value: &str| {
        interpolate(value.trim(), &lookup, MAX_INTERPOLATION_DEPTH)
            .filter(|value| !value.is_empty() && !value.contains("${"))
    };
    Some(ArtifactKey {
        group_id: resolve(&raw_group)?,
        artifact_id: resolve(&raw_artifact)?,
        version: resolve(&raw_version)?,
    })
}

/// Classifiers recognized at the end of a custom `finalName` archive.
const OUTPUT_CLASSIFIER_SUFFIXES: [&str; 3] = [
    TEST_SOURCES_CLASSIFIER,
    SOURCES_CLASSIFIER,
    TESTS_CLASSIFIER,
];

/// Identifies a reactor module output: a JAR (conventionally or `finalName`-named) or a
/// class directory below the module build directory. `test-classes` maps to `tests`.
fn reactor_identity(
    reactor: &ReactorLayout<'_>,
    module_pom: &Path,
    path: &Path,
) -> Option<JarIdentity> {
    let key = reactor_module_coordinate(reactor, module_pom)?;
    let file_name = path.file_name()?.to_str()?;
    let classifier = if path.is_dir() {
        (file_name == "test-classes").then(|| "tests".to_owned())
    } else {
        let stem = file_name.strip_suffix(".jar").filter(|_| path.is_file())?;
        let conventional = format!("{}-{}", key.artifact_id, key.version);
        match stem.strip_prefix(&conventional) {
            Some("") => None,
            Some(suffix) if suffix.starts_with('-') => Some(suffix[1..].to_owned()),
            _ => OUTPUT_CLASSIFIER_SUFFIXES
                .iter()
                .find(|classifier| stem.ends_with(&format!("-{classifier}")))
                .map(|classifier| (*classifier).to_owned()),
        }
    };
    Some(JarIdentity {
        key,
        classifier,
        relative_path: relative_slash_path(reactor.root, path),
    })
}

/// Every sources JAR [`MavenIndex::build_scoped`](super::MavenIndex::build_scoped) may pair with the classpath entry `path`,
/// whether or not it exists, so that adding, changing or removing one is detected.
pub(crate) fn source_jar_stamp_paths(
    repository_root: Option<&Path>,
    reactor: &ReactorLayout<'_>,
    path: &Path,
) -> Vec<PathBuf> {
    let Ok(path) = path.canonicalize() else {
        return Vec::new();
    };
    scoped_identity(repository_root, reactor, &path)
        .map(|identity| source_jar_candidates(&path, identity.classifier.as_deref()))
        .unwrap_or_default()
}
