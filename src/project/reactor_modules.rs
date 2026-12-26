//! Discovers the reactor model from the `<modules>` elements of the POMs, also those of
//! profiles, without starting Maven.
//!
//! A `<module>` names a directory with a `pom.xml`, or a POM file. It may lie outside the
//! project root when it stays inside a trusted directory tree. A module that is missing or
//! leaves the trusted directory trees is reported as skipped instead of failing the project.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Component, Path, PathBuf},
    rc::Rc,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{
    MavenExecutableKind, MavenModule, MavenProject, ReactorCoordinates, SkippedModule,
    SkippedModuleReason, Unresolved, resolve_within,
};
use crate::index::relative_slash_path;

const POM_FILE: &str = "pom.xml";
/// The selector of the root project, which is not listed as a module.
const ROOT_SELECTOR: &str = ".";
/// The id Maven gives a profile that declares none.
const DEFAULT_PROFILE_ID: &str = "default";
/// The longest id of a profile that declares modules. Every module of the profile carries it.
const MAX_PROFILE_ID_BYTES: usize = 1024;
/// The most `<module>` elements that may wait to be resolved. More than the `MAX_XML_FILES`
/// modules that can be read, because several profiles may declare the same one.
const MAX_PENDING_MODULES: usize = 4 * crate::config::MAX_XML_FILES;

/// Where a discovered module is on disk.
#[derive(Debug, Clone)]
pub(super) struct ModuleLocation {
    /// The module POM as declared, from the project root. A symbolic link in it is not
    /// resolved, so retargeting one changes the file stamp of this path.
    pub(super) declared_pom: PathBuf,
    /// The canonical module directory.
    pub(super) directory: PathBuf,
}

impl ModuleLocation {
    /// The module directory, or the module POM when that is not the directory's `pom.xml`.
    pub(super) fn layout_path(&self) -> PathBuf {
        match self.declared_pom.file_name() {
            Some(name) if name != POM_FILE => self.directory.join(name),
            _ => self.directory.clone(),
        }
    }
}

#[derive(Debug)]
pub(super) struct Reactor {
    pub(super) project: MavenProject,
    pub(super) coordinates: ReactorCoordinates,
    /// The location of every module of `project`, by selector.
    pub(super) locations: BTreeMap<String, ModuleLocation>,
    /// Paths whose appearance or change can turn a `missing` module into a discovered one.
    pub(super) missing_paths: Vec<PathBuf>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawProject {
    group_id: Option<String>,
    #[serde(default)]
    artifact_id: String,
    version: Option<String>,
    parent: Option<RawParent>,
    packaging: Option<String>,
    #[serde(default)]
    modules: RawModules,
    #[serde(default)]
    profiles: RawProfiles,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawParent {
    group_id: Option<String>,
    version: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RawModules {
    #[serde(rename = "module", default)]
    modules: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RawProfiles {
    #[serde(rename = "profile", default)]
    profiles: Vec<RawProfile>,
}

#[derive(Debug, Deserialize, Default)]
struct RawProfile {
    id: Option<String>,
    #[serde(default)]
    modules: RawModules,
}

/// One `<module>` element that is still to be resolved. The declarations of one POM share
/// everything but the value, so that the queue does not grow with the length of what they share.
struct Declaration {
    /// Selector of the declaring project.
    parent: Rc<str>,
    /// Directory of the declaring POM, as declared.
    base: Rc<Path>,
    value: String,
    /// The profile that the module depends on, also through the declaring module.
    profile: Option<Rc<str>>,
    depth: usize,
}

struct Discovery<'a> {
    /// The canonical project root.
    root: &'a Path,
    /// The directory trees that a module may lie in: the project root and the trusted ones.
    allowed: Vec<PathBuf>,
    modules: BTreeMap<String, MavenModule>,
    coordinates: ReactorCoordinates,
    locations: BTreeMap<String, ModuleLocation>,
    /// Selector of every canonical POM read so far.
    visited: BTreeMap<PathBuf, String>,
    skipped: BTreeMap<String, SkippedModuleReason>,
    missing_paths: BTreeSet<PathBuf>,
    unconditional: VecDeque<Declaration>,
    /// Resolved after `unconditional`, so a module that is declared both ways has no profile.
    profiled: VecDeque<Declaration>,
    xml_budget: crate::config::XmlBudget,
}

/// The reactor of the canonical project `root`, whose modules may also lie in a `trusted`
/// directory tree.
pub(super) fn discover_project(root: &Path, wrapper: bool, trusted: &[PathBuf]) -> Result<Reactor> {
    let mut discovery = Discovery {
        root,
        allowed: std::iter::once(root.to_owned())
            .chain(trusted.iter().cloned())
            .collect(),
        modules: BTreeMap::new(),
        coordinates: BTreeMap::new(),
        locations: BTreeMap::new(),
        visited: BTreeMap::new(),
        skipped: BTreeMap::new(),
        missing_paths: BTreeSet::new(),
        unconditional: VecDeque::new(),
        profiled: VecDeque::new(),
        xml_budget: crate::config::XmlBudget::default(),
    };
    let root_pom = root.join(POM_FILE);
    let canonical_root_pom = root_pom.canonicalize().unwrap_or_else(|_| root_pom.clone());
    discovery
        .visited
        .insert(canonical_root_pom, ROOT_SELECTOR.to_owned());
    discovery.read_module(&root_pom, ROOT_SELECTOR, root, None, 0)?;
    while let Some(declaration) = discovery
        .unconditional
        .pop_front()
        .or_else(|| discovery.profiled.pop_front())
    {
        discovery.resolve(declaration)?;
    }
    discovery.into_reactor(wrapper)
}

impl Discovery<'_> {
    fn read_module(
        &mut self,
        pom: &Path,
        selector: &str,
        base: &Path,
        profile: Option<Rc<str>>,
        depth: usize,
    ) -> Result<()> {
        let xml = self
            .xml_budget
            .read(pom)
            .map_err(|error| anyhow::anyhow!("module {selector} has no readable POM: {error:#}"))?;
        let raw: RawProject = quick_xml::de::from_str(&xml)
            .with_context(|| format!("cannot parse module POM for {selector}"))?;
        let (parent_group_id, parent_version) = raw
            .parent
            .map_or((None, None), |parent| (parent.group_id, parent.version));
        let version = raw
            .version
            .or(parent_version)
            .map(|version| version.trim().to_owned())
            .filter(|version| !version.is_empty() && !version.contains("${"));
        if let Some(group_id) = raw.group_id.or(parent_group_id) {
            let coordinate = format!("{}:{}", group_id.trim(), raw.artifact_id.trim());
            self.coordinates.entry(coordinate).or_insert(version);
        }
        self.modules.insert(
            selector.to_owned(),
            MavenModule {
                selector: selector.to_owned(),
                artifact_id: raw.artifact_id,
                packaging: raw.packaging.unwrap_or_else(|| "jar".to_owned()),
                modules: Vec::new(),
                profile: profile.as_deref().map(str::to_owned),
            },
        );
        let parent: Rc<str> = Rc::from(selector);
        let base: Rc<Path> = Rc::from(base);
        for value in raw.modules.modules {
            self.declare(Declaration {
                parent: Rc::clone(&parent),
                base: Rc::clone(&base),
                value,
                profile: profile.clone(),
                depth: depth + 1,
            })?;
        }
        for declaring in raw.profiles.profiles {
            if declaring.modules.modules.is_empty() {
                continue;
            }
            let id = declaring.id.as_deref().map(str::trim);
            let id = id.filter(|id| !id.is_empty());
            let id = id.unwrap_or(DEFAULT_PROFILE_ID);
            if id.len() > MAX_PROFILE_ID_BYTES {
                bail!(
                    "module POM for {selector} has a profile id above the limit of \
                     {MAX_PROFILE_ID_BYTES} bytes"
                );
            }
            let id: Rc<str> = Rc::from(id);
            for value in declaring.modules.modules {
                self.declare(Declaration {
                    parent: Rc::clone(&parent),
                    base: Rc::clone(&base),
                    value,
                    profile: Some(Rc::clone(&id)),
                    depth: depth + 1,
                })?;
            }
        }
        Ok(())
    }

    fn declare(&mut self, declaration: Declaration) -> Result<()> {
        if self.unconditional.len() + self.profiled.len() >= MAX_PENDING_MODULES {
            bail!("module discovery exceeds the limit of {MAX_PENDING_MODULES} pending modules");
        }
        let queue = if declaration.profile.is_some() {
            &mut self.profiled
        } else {
            &mut self.unconditional
        };
        queue.push_back(declaration);
        Ok(())
    }

    fn resolve(&mut self, declaration: Declaration) -> Result<()> {
        crate::blocking::checkpoint()?;
        if declaration.depth > crate::config::MAX_XML_DEPTH {
            bail!("module discovery exceeds MAX_XML_DEPTH");
        }
        // Maven accepts both separators and appends an absolute value to the directory too.
        let value = declaration.value.trim().replace('\\', "/");
        if value.is_empty() {
            return Ok(());
        }
        let declared = normalized(&declaration.base.join(value.trim_start_matches('/')));
        let path = self.relative(&declared);
        let names_pom_file = declared
            .extension()
            .is_some_and(|extension| extension == "xml");
        let watched = if names_pom_file {
            declared.clone()
        } else {
            declared.join(POM_FILE)
        };
        let resolved = match resolve_within(&declared, &self.allowed) {
            Ok(resolved) => resolved,
            Err(unresolved) => return self.skip(path, watched, unresolved),
        };
        let (declared_pom, pom, directory) = if resolved.is_dir() {
            let declared_pom = declared.join(POM_FILE);
            match resolve_within(&declared_pom, &self.allowed) {
                Ok(pom) if pom.is_file() => (declared_pom, pom, resolved),
                Ok(_) => return self.skip(path, declared_pom, Unresolved::Missing),
                Err(unresolved) => return self.skip(path, declared_pom, unresolved),
            }
        } else if names_pom_file && resolved.is_file() {
            let parent = declared.parent().context("module POM has no directory")?;
            match resolve_within(parent, &self.allowed) {
                Ok(directory) => (declared, resolved, directory),
                Err(unresolved) => return self.skip(path, watched, unresolved),
            }
        } else {
            return self.skip(path, declared, Unresolved::Missing);
        };
        let selector = match self.visited.get(&pom) {
            Some(selector) => selector.clone(),
            None => {
                self.visited.insert(pom.clone(), path.clone());
                let base = declared_pom
                    .parent()
                    .context("module POM has no directory")?;
                self.read_module(
                    &pom,
                    &path,
                    base,
                    declaration.profile.clone(),
                    declaration.depth,
                )?;
                self.locations.insert(
                    path.clone(),
                    ModuleLocation {
                        declared_pom,
                        directory,
                    },
                );
                path
            }
        };
        if selector != ROOT_SELECTOR
            && let Some(parent) = self.modules.get_mut(&*declaration.parent)
            && !parent.modules.contains(&selector)
        {
            parent.modules.push(selector);
        }
        Ok(())
    }

    /// `path` as written from the project root.
    fn relative(&self, path: &Path) -> String {
        let relative = relative_slash_path(self.root, path);
        if relative.is_empty() {
            ROOT_SELECTOR.to_owned()
        } else {
            relative
        }
    }

    fn skip(&mut self, path: String, watched: PathBuf, unresolved: Unresolved) -> Result<()> {
        let reason = match unresolved {
            // Nothing outside the allowed trees is looked at again.
            Unresolved::Outside => SkippedModuleReason::OutsideTrustedDirectory,
            Unresolved::Missing => {
                self.missing_paths.insert(watched);
                SkippedModuleReason::Missing
            }
            Unresolved::Unreadable(error) => {
                return Err(error).with_context(|| format!("module {path} is not readable"));
            }
        };
        self.skipped.insert(path, reason);
        if self.skipped.len() > crate::config::MAX_XML_FILES {
            bail!(
                "module discovery exceeds MAX_XML_FILES limit of {} skipped modules",
                crate::config::MAX_XML_FILES
            );
        }
        Ok(())
    }

    fn into_reactor(mut self, wrapper: bool) -> Result<Reactor> {
        let root = self
            .modules
            .remove(ROOT_SELECTOR)
            .context("root project was not discovered")?;
        let project = MavenProject {
            artifact_id: root.artifact_id,
            packaging: root.packaging,
            wrapper,
            maven_executable_kind: if wrapper {
                MavenExecutableKind::Wrapper
            } else {
                MavenExecutableKind::Configured
            },
            modules: self.modules.into_values().collect(),
            skipped_modules: self
                .skipped
                .into_iter()
                .map(|(path, reason)| SkippedModule { path, reason })
                .collect(),
        };
        Ok(Reactor {
            project,
            coordinates: self.coordinates,
            locations: self.locations,
            missing_paths: self.missing_paths.into_iter().collect(),
        })
    }
}

/// `path` without `.` and `..` components, resolved by name as Maven resolves module paths.
fn normalized(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component),
        }
    }
    normalized
}

#[cfg(test)]
#[path = "../../tests/unit/project_reactor_modules.rs"]
mod tests;
