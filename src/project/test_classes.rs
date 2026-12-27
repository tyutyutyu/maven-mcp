//! Discovery of the test classes of a project.
//!
//! A module whose `target/test-classes` directory holds classfiles is read from them: the
//! top-level class name must match a Surefire default include and the class must declare or
//! inherit a JUnit or TestNG test. Every other test source file below `src/test/java` or
//! `src/test/kotlin` is listed by its path. Symbolic links are not followed, and an entry
//! that cannot be read is skipped and counted instead of failing the list.

use std::{
    collections::{BTreeSet, HashMap},
    io::Read,
    path::{Path, PathBuf},
    rc::Rc,
};

use anyhow::Result;
use cafebabe::ClassAccessFlags;
use schemars::JsonSchema;
use serde::Serialize;
use walkdir::WalkDir;

use super::report_files::unlinked;
use crate::index::{annotation_names, directory_entry_path, parse_class};

const TEST_CLASS_DIRECTORY: &str = "target/test-classes";
const MAIN_CLASS_DIRECTORY: &str = "target/classes";
const TEST_SOURCE_ROOTS: [&str; 2] = ["src/test/java", "src/test/kotlin"];
/// The superclass of JUnit 3 tests, which carry no annotation.
const JUNIT3_TEST_CASE: &str = "junit/framework/TestCase";
/// Larger classfiles are not parsed.
const MAX_CLASS_BYTES: u64 = 4 * 1024 * 1024;

const NESTED_ANNOTATION: &str = "org.junit.jupiter.api.Nested";
/// Method annotations of JUnit Jupiter tests.
const JUPITER_TEST_ANNOTATIONS: [&str; 5] = [
    "org.junit.jupiter.api.RepeatedTest",
    "org.junit.jupiter.api.Test",
    "org.junit.jupiter.api.TestFactory",
    "org.junit.jupiter.api.TestTemplate",
    "org.junit.jupiter.params.ParameterizedTest",
];
/// Method annotations of JUnit 4 and TestNG tests.
const OTHER_TEST_ANNOTATIONS: [&str; 2] = ["org.junit.Test", "org.testng.annotations.Test"];
/// Class annotations that make a class a test or a test suite.
const TEST_CLASS_ANNOTATIONS: [&str; 3] = [
    "org.junit.platform.suite.api.Suite",
    "org.junit.runner.RunWith",
    "org.testng.annotations.Test",
];

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Where the class names come from: classes (compiled target/test-classes), files (test source file paths, which also lists helper classes and no nested classes) or mixed (compiled classes for some modules, source files for the others)"
)]
pub enum TestClassSource {
    Classes,
    Files,
    Mixed,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct TestClassList {
    #[schemars(
        description = "Fully qualified class names in ascending order; nested classes use $"
    )]
    pub results: Vec<String>,
    pub source: TestClassSource,
    #[schemars(description = "More classes match than the limit; the list is a partial result")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_zero")]
    #[schemars(
        description = "Number of files and directories that could not be read and were skipped; classes may be missing"
    )]
    pub skipped_entries: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

pub(super) struct TestClassFilter<'a> {
    /// Directory of the only module to list.
    pub(super) module: Option<&'a Path>,
    /// Case-insensitive substring of the class name.
    pub(super) query: Option<&'a str>,
    pub(super) limit: usize,
}

/// Lists the test classes of the canonical `root`, whose reactor module directories
/// (the root included) are `modules`. A module may lie outside `root`. Blocking.
pub(super) fn list(
    root: &Path,
    modules: &[PathBuf],
    filter: &TestClassFilter<'_>,
) -> Result<TestClassList> {
    let mut names = BTreeSet::new();
    let mut skipped = 0;
    let mut compiled = Vec::new();
    for module in modules {
        if filter.module.is_some_and(|selected| selected != module) {
            continue;
        }
        if compiled_classes(module, modules, &mut names, &mut skipped)? {
            compiled.push(module.as_path());
        }
    }
    let files = source_classes(root, modules, filter, &compiled, &mut names, &mut skipped)?;
    let source = match (compiled.is_empty(), files) {
        (true, _) => TestClassSource::Files,
        (false, false) => TestClassSource::Classes,
        (false, true) => TestClassSource::Mixed,
    };
    let query = filter.query.map(str::to_lowercase);
    let mut matching = names.into_iter().filter(|name| {
        query
            .as_deref()
            .is_none_or(|query| name.to_lowercase().contains(query))
    });
    let results = matching.by_ref().take(filter.limit).collect();
    Ok(TestClassList {
        results,
        source,
        truncated: matching.next().is_some(),
        skipped_entries: skipped,
    })
}

/// Adds the test classes of the compiled test classes of `module`. Returns `false` when the
/// module has no readable classfile there.
fn compiled_classes(
    module: &Path,
    modules: &[PathBuf],
    names: &mut BTreeSet<String>,
    skipped: &mut usize,
) -> Result<bool> {
    let directory = match unlinked(module, TEST_CLASS_DIRECTORY) {
        Ok(Some((directory, metadata))) if metadata.is_dir() => directory,
        Ok(_) => return Ok(false),
        Err(_) => {
            *skipped += 1;
            return Ok(false);
        }
    };
    let mut classes = Vec::new();
    for entry in WalkDir::new(&directory).follow_links(false) {
        crate::blocking::checkpoint()?;
        let Ok(entry) = entry else {
            *skipped += 1;
            continue;
        };
        let path = entry.path();
        if !entry.file_type().is_file() || path.extension().is_none_or(|value| value != "class") {
            continue;
        }
        let relative = path.strip_prefix(&directory).ok().map(|relative| {
            let name = relative.with_extension("");
            name.to_str().map(str::to_owned)
        });
        match relative.flatten() {
            Some(name) => classes.push(name),
            None => *skipped += 1,
        }
    }
    if classes.is_empty() {
        return Ok(false);
    }
    classes.sort();
    let mut lookup = ClassLookup::new(directory, module, modules);
    let containers = nested_test_containers(&classes, &mut lookup)?;
    for name in &classes {
        crate::blocking::checkpoint()?;
        if !matches_includes(top_level(name)) {
            continue;
        }
        let listed = match lookup.own(name) {
            ClassRead::Parsed(facts) if !facts.concrete => false,
            ClassRead::Parsed(facts) if is_nested(name) => {
                facts.is_nested_test() || facts.declares_test(&OTHER_TEST_ANNOTATIONS)
            }
            ClassRead::Parsed(_) => lookup.has_tests(name, &containers, &mut BTreeSet::new()),
            // Only the name is known.
            ClassRead::Unparsable => !is_nested(name),
            ClassRead::Unreadable => {
                *skipped += 1;
                false
            }
        };
        if listed {
            names.insert(name.replace(['/', '\\'], "."));
        }
    }
    Ok(true)
}

/// The classes whose tests are in a `@Nested` class.
fn nested_test_containers(
    classes: &[String],
    lookup: &mut ClassLookup,
) -> Result<BTreeSet<String>> {
    let mut containers = BTreeSet::new();
    for name in classes {
        crate::blocking::checkpoint()?;
        // An abstract base with `@Nested` tests need not match the includes itself.
        if !is_nested(name) {
            continue;
        }
        if let ClassRead::Parsed(facts) = lookup.own(name)
            && facts.is_nested_test()
        {
            let mut enclosed = name.as_str();
            while let Some((enclosing, _)) = enclosed.rsplit_once('$') {
                containers.insert(enclosing.to_owned());
                enclosed = enclosing;
            }
        }
    }
    Ok(containers)
}

/// Adds the classes named by the test source files of the modules that are not in `compiled`.
/// Returns whether there was such a file.
fn source_classes(
    root: &Path,
    modules: &[PathBuf],
    filter: &TestClassFilter<'_>,
    compiled: &[&Path],
    names: &mut BTreeSet<String>,
    skipped: &mut usize,
) -> Result<bool> {
    let mut found = false;
    // Modules outside the root are walked on their own; an ancestor of the root is not.
    let trees = match filter.module {
        Some(module) => vec![module],
        None => std::iter::once(root)
            .chain(
                modules
                    .iter()
                    .map(PathBuf::as_path)
                    .filter(|module| !module.starts_with(root) && !root.starts_with(module)),
            )
            .collect(),
    };
    let entries = trees
        .into_iter()
        .flat_map(|tree| WalkDir::new(tree).follow_links(false));
    for entry in entries {
        crate::blocking::checkpoint()?;
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if error
                    .path()
                    .is_none_or(|path| may_hide_sources(path, modules, filter, compiled))
                {
                    *skipped += 1;
                }
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_file()
            || !matches!(
                path.extension().and_then(|value| value.to_str()),
                Some("java" | "kt")
            )
        {
            continue;
        }
        let Some(relative) = test_source_relative(path) else {
            continue;
        };
        if !lists_sources_of(owning_module(path, modules), filter, compiled) {
            continue;
        }
        if !path
            .canonicalize()
            .is_ok_and(|canonical| modules.iter().any(|module| canonical.starts_with(module)))
        {
            *skipped += 1;
            continue;
        }
        let class_name = relative
            .with_extension("")
            .to_string_lossy()
            .replace(['/', '\\'], ".");
        let class_name = class_name.trim_matches('.');
        if !class_name.is_empty() {
            names.insert(class_name.to_owned());
            found = true;
        }
    }
    Ok(found)
}

/// The innermost module that holds `path`.
fn owning_module<'a>(path: &Path, modules: &'a [PathBuf]) -> Option<&'a Path> {
    modules
        .iter()
        .filter(|module| path.starts_with(module))
        .max_by_key(|module| module.components().count())
        .map(PathBuf::as_path)
}

/// Whether the test sources that `owner` holds are listed by their paths.
fn lists_sources_of(
    owner: Option<&Path>,
    filter: &TestClassFilter<'_>,
    compiled: &[&Path],
) -> bool {
    filter.module.is_none_or(|selected| owner == Some(selected))
        && owner.is_none_or(|owner| !compiled.contains(&owner))
}

/// Whether the unreadable `path` is in a listed test source tree or on the way to one.
fn may_hide_sources(
    path: &Path,
    modules: &[PathBuf],
    filter: &TestClassFilter<'_>,
    compiled: &[&Path],
) -> bool {
    if test_source_relative(path).is_some() {
        return lists_sources_of(owning_module(path, modules), filter, compiled);
    }
    modules.iter().any(|module| {
        lists_sources_of(Some(module), filter, compiled)
            && TEST_SOURCE_ROOTS
                .iter()
                .any(|root| module.join(root).starts_with(path))
    })
}

fn test_source_relative(path: &Path) -> Option<PathBuf> {
    let components = path.components().collect::<Vec<_>>();
    let start = components.windows(3).position(|window| {
        window[0].as_os_str() == "src"
            && window[1].as_os_str() == "test"
            && matches!(window[2].as_os_str().to_str(), Some("java" | "kotlin"))
    })? + 3;
    Some(components[start..].iter().collect())
}

/// The class directory of a module, unless it is missing, linked or unreadable.
fn class_directory(module: &Path, relative: &str) -> Option<PathBuf> {
    match unlinked(module, relative) {
        Ok(Some((path, metadata))) if metadata.is_dir() => Some(path),
        _ => None,
    }
}

fn simple_name(internal_name: &str) -> &str {
    internal_name
        .rsplit_once('/')
        .map_or(internal_name, |(_, name)| name)
}

fn is_nested(internal_name: &str) -> bool {
    simple_name(internal_name).contains('$')
}

/// The simple name of the outermost enclosing class.
fn top_level(internal_name: &str) -> &str {
    let name = simple_name(internal_name);
    name.split_once('$').map_or(name, |(outer, _)| outer)
}

/// The Surefire default includes `Test*`, `*Test`, `*Tests` and `*TestCase`.
fn matches_includes(simple_name: &str) -> bool {
    simple_name.starts_with("Test")
        || ["Test", "Tests", "TestCase"]
            .iter()
            .any(|suffix| simple_name.ends_with(suffix))
}

/// What discovery needs to know about one classfile; names are in internal form.
struct ClassFacts {
    /// Neither abstract nor an interface.
    concrete: bool,
    super_class: Option<String>,
    interfaces: Vec<String>,
    class_annotations: Vec<String>,
    method_annotations: Vec<String>,
}

impl ClassFacts {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let parsed = parse_class(bytes).ok()?;
        Some(Self {
            concrete: !parsed
                .access_flags
                .intersects(ClassAccessFlags::ABSTRACT | ClassAccessFlags::INTERFACE),
            super_class: parsed.super_class.as_ref().map(ToString::to_string),
            interfaces: parsed.interfaces.iter().map(ToString::to_string).collect(),
            class_annotations: annotation_names(&parsed.attributes),
            method_annotations: parsed
                .methods
                .iter()
                .flat_map(|method| annotation_names(&method.attributes))
                .collect(),
        })
    }

    fn is_nested_test(&self) -> bool {
        self.class_annotations
            .iter()
            .any(|annotation| annotation == NESTED_ANNOTATION)
    }

    /// A class annotation of a test, or a method annotation out of `method_annotations`.
    fn declares_test(&self, method_annotations: &[&str]) -> bool {
        self.class_annotations
            .iter()
            .any(|annotation| TEST_CLASS_ANNOTATIONS.contains(&annotation.as_str()))
            || self
                .method_annotations
                .iter()
                .any(|annotation| method_annotations.contains(&annotation.as_str()))
    }
}

#[derive(Clone)]
enum ClassRead {
    Parsed(Rc<ClassFacts>),
    Unparsable,
    Unreadable,
}

/// Reads classfiles from the class directories of the reactor, those of one module first.
struct ClassLookup {
    own: PathBuf,
    directories: Vec<PathBuf>,
    cache: HashMap<PathBuf, ClassRead>,
}

impl ClassLookup {
    fn new(own: PathBuf, module: &Path, modules: &[PathBuf]) -> Self {
        let others = modules.iter().filter(|other| *other != module);
        let directories = std::iter::once(module)
            .chain(others.map(PathBuf::as_path))
            .flat_map(|module| {
                [TEST_CLASS_DIRECTORY, MAIN_CLASS_DIRECTORY]
                    .into_iter()
                    .filter_map(move |relative| class_directory(module, relative))
            })
            .collect();
        Self {
            own,
            directories,
            cache: HashMap::new(),
        }
    }

    /// A class of the module's own test classes.
    fn own(&mut self, name: &str) -> ClassRead {
        let path = self.own.join(format!("{name}.class"));
        self.read(path)
    }

    /// A class anywhere in the reactor outputs.
    fn find(&mut self, name: &str) -> Option<ClassRead> {
        let entry = format!("{name}.class");
        let path = self
            .directories
            .iter()
            .find_map(|directory| directory_entry_path(directory, &entry))?;
        Some(self.read(path))
    }

    fn read(&mut self, path: PathBuf) -> ClassRead {
        if let Some(read) = self.cache.get(&path) {
            return read.clone();
        }
        let mut bytes = Vec::new();
        let read = std::fs::File::open(&path)
            .and_then(|file| file.take(MAX_CLASS_BYTES + 1).read_to_end(&mut bytes));
        let read = match read {
            Err(_) => ClassRead::Unreadable,
            Ok(_) if bytes.len() as u64 > MAX_CLASS_BYTES => ClassRead::Unparsable,
            Ok(_) => ClassFacts::parse(&bytes).map_or(ClassRead::Unparsable, |facts| {
                ClassRead::Parsed(Rc::new(facts))
            }),
        };
        self.cache.insert(path, read.clone());
        read
    }

    /// Whether there is evidence of a test: the class has `@Nested` tests, it declares or
    /// inherits an annotated test from the reactor outputs, or it is a JUnit 3 `TestCase`.
    /// A superclass that cannot be read is no evidence.
    fn has_tests(
        &mut self,
        name: &str,
        containers: &BTreeSet<String>,
        visited: &mut BTreeSet<String>,
    ) -> bool {
        if containers.contains(name) {
            return true;
        }
        if !visited.insert(name.to_owned()) {
            return false;
        }
        let Some(ClassRead::Parsed(facts)) = self.find(name) else {
            return false;
        };
        if facts.declares_test(&JUPITER_TEST_ANNOTATIONS)
            || facts.declares_test(&OTHER_TEST_ANNOTATIONS)
        {
            return true;
        }
        if let Some(parent) = facts.super_class.as_deref()
            && (parent == JUNIT3_TEST_CASE || self.has_tests(parent, containers, visited))
        {
            return true;
        }
        facts
            .interfaces
            .iter()
            .any(|interface| self.has_tests(interface, containers, visited))
    }
}
