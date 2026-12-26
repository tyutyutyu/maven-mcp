//! Locates the first frame of a test stack trace that belongs to a reactor module.
//!
//! Report content is untrusted: a frame only names a source file below a conventional source
//! root of a reactor module, and a file outside both the canonical project root and that
//! module's directory is never matched.

use std::{collections::BTreeMap, path::Path};

use crate::index::relative_slash_path;

/// Source roots of a reactor module that stack frames are matched against.
const SOURCE_ROOTS: [&str; 4] = [
    "src/main/java",
    "src/main/kotlin",
    "src/test/java",
    "src/test/kotlin",
];

/// The source position of the first project frame of a stack trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProjectFrame {
    /// Selector of the reactor module, `.` for the root project.
    pub module: String,
    /// Source file relative to the canonical project root, starting with `../` for a module
    /// outside it.
    pub file: String,
    pub line: u32,
}

/// Looks up the source files that stack frames name and remembers each answer, so the
/// library frames that repeat in every trace are looked up once.
pub(super) struct ReactorSources<'a> {
    root: &'a Path,
    /// Module selectors, `.` for the root project, and their canonical directories.
    modules: Vec<(&'a str, &'a Path)>,
    /// Module and project-relative file of every match of a package-relative source path.
    found: BTreeMap<String, Vec<(&'a str, String)>>,
}

impl<'a> ReactorSources<'a> {
    pub(super) fn new(
        root: &'a Path,
        modules: impl IntoIterator<Item = (&'a str, &'a Path)>,
    ) -> Self {
        Self {
            root,
            modules: std::iter::once((".", root)).chain(modules).collect(),
            found: BTreeMap::new(),
        }
    }

    /// The first frame of `trace` whose source file a reactor module holds. When several
    /// modules hold that file, the module that wrote `report` wins, else the first one.
    pub(super) fn first_project_frame(
        &mut self,
        trace: &str,
        report: &Path,
    ) -> Option<ProjectFrame> {
        // `<module>/target/<report set>/TEST-*.xml`
        let report_module = report.ancestors().nth(3);
        trace.lines().find_map(|frame| {
            let (source, line) = parse_frame(frame)?;
            let root = self.root;
            let modules = &self.modules;
            let matches = self
                .found
                .entry(source)
                .or_insert_with_key(|source| find_source(root, modules, source));
            let (module, file) = matches
                .iter()
                .find(|(module, _)| {
                    modules.iter().any(|(selector, directory)| {
                        selector == module && report_module == Some(*directory)
                    })
                })
                .or_else(|| matches.first())?;
            Some(ProjectFrame {
                module: (*module).to_owned(),
                file: file.clone(),
                line,
            })
        })
    }
}

fn find_source<'a>(
    root: &Path,
    modules: &[(&'a str, &Path)],
    source: &str,
) -> Vec<(&'a str, String)> {
    modules
        .iter()
        .filter_map(|(module, directory)| {
            SOURCE_ROOTS.iter().find_map(|source_root| {
                let file = directory
                    .join(source_root)
                    .join(source)
                    .canonicalize()
                    .ok()
                    .filter(|file| file.is_file())
                    .filter(|file| file.starts_with(root) || file.starts_with(directory))?;
                file.to_str()?;
                Some((*module, relative_slash_path(root, &file)))
            })
        })
        .collect()
}

/// Reads `at [loader/][module/]package.Class.method(File.java:12)` as the package-relative
/// source path and the line. The frame names the file, so inner classes and Kotlin file
/// facades resolve too.
fn parse_frame(frame: &str) -> Option<(String, u32)> {
    let frame = frame.trim().strip_prefix("at ")?.strip_suffix(')')?;
    let (target, position) = frame.rsplit_once('(')?;
    let (file_name, line) = position.rsplit_once(':')?;
    if !(file_name.ends_with(".java") || file_name.ends_with(".kt"))
        || file_name.contains(['/', '\\'])
    {
        return None;
    }
    let (class_name, _method) = target.rsplit('/').next()?.rsplit_once('.')?;
    let mut path = class_name.split('.').collect::<Vec<_>>();
    path.pop();
    // An empty segment would make the path absolute.
    if path
        .iter()
        .any(|segment| segment.is_empty() || segment.contains('\\'))
    {
        return None;
    }
    path.push(file_name);
    Some((path.join("/"), line.parse().ok()?))
}
