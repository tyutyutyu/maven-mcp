//! Bounded discovery of the test and coverage reports in the build directories of the reactor
//! modules.
//!
//! Only the conventional report locations below `<module>/target` are looked at, so nothing
//! else of the project is walked, and no symbolic link below a module directory is followed.
//! A relocated `project.build.directory` is not known here and is therefore not read.

use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fs::Metadata,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result};

use super::{FAILSAFE_SUMMARY_FILE, ReportSource};

const TEST_REPORT_DIRECTORIES: [(&str, ReportSource); 2] = [
    ("target/surefire-reports", ReportSource::Surefire),
    ("target/failsafe-reports", ReportSource::Failsafe),
];

const JACOCO_REPORTS: [&str; 4] = [
    "target/site/jacoco-aggregate/jacoco.xml",
    "target/site/jacoco/jacoco.xml",
    "target/site/jacoco-it/jacoco.xml",
    "target/jacoco.xml",
];

/// Keeps the `limit` most recently modified items, in their natural order, and returns how
/// many older ones were left out.
pub(super) fn newest<T: Ord>(mut items: Vec<(SystemTime, T)>, limit: usize) -> (Vec<T>, usize) {
    let skipped = items.len().saturating_sub(limit);
    if skipped > 0 {
        items.sort_by(|left, right| (Reverse(left.0), &left.1).cmp(&(Reverse(right.0), &right.1)));
        items.truncate(limit);
    }
    let mut kept = items.into_iter().map(|(_, item)| item).collect::<Vec<_>>();
    kept.sort();
    (kept, skipped)
}

/// `TEST-*.xml` of both report sets and the `failsafe-summary.xml` of each Failsafe set in
/// every module directory, with their modification times. The list is not capped: telling
/// which reports a run wrote needs every file.
pub(super) fn test_reports(modules: &[PathBuf]) -> Result<BTreeMap<PathBuf, SystemTime>> {
    let mut reports = BTreeMap::new();
    for module in modules {
        for (relative, source) in TEST_REPORT_DIRECTORIES {
            let Some((directory, metadata)) = unlinked(module, relative)? else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            for entry in
                std::fs::read_dir(directory).context("cannot read test report directory")?
            {
                crate::blocking::checkpoint()?;
                let entry = entry.context("cannot read test report directory")?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                let detailed = name.starts_with("TEST-") && name.ends_with(".xml");
                let summary = source == ReportSource::Failsafe && name == FAILSAFE_SUMMARY_FILE;
                if !detailed && !summary {
                    continue;
                }
                // Does not follow a symbolic link.
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => return Err(error).context("cannot read test report"),
                };
                if metadata.is_dir() || metadata.is_symlink() {
                    continue;
                }
                let modified = metadata.modified().context("cannot read test report")?;
                reports.insert(entry.path(), modified);
            }
        }
    }
    Ok(reports)
}

/// The JaCoCo XML reports of the modules, given as `(selector, directory)`, as
/// `(selector, report)` pairs in that order, and the number of older reports beyond `limit`.
pub(super) fn jacoco_reports(
    modules: &[(String, PathBuf)],
    limit: usize,
) -> Result<(Vec<(String, PathBuf)>, usize)> {
    let mut reports = Vec::new();
    for (selector, directory) in modules {
        for relative in JACOCO_REPORTS {
            crate::blocking::checkpoint()?;
            let Some((path, metadata)) = unlinked(directory, relative)? else {
                continue;
            };
            if metadata.is_dir() {
                continue;
            }
            let modified = metadata.modified().context("cannot read JaCoCo report")?;
            reports.push((modified, (selector.clone(), path)));
        }
    }
    Ok(newest(reports, limit))
}

/// `directory/relative` with its metadata, or `None` when it does not exist or any component
/// of `relative` is a symbolic link.
pub(super) fn unlinked(directory: &Path, relative: &str) -> Result<Option<(PathBuf, Metadata)>> {
    let mut path = directory.to_owned();
    let mut found = None;
    for component in Path::new(relative).components() {
        path.push(component);
        match path.symlink_metadata() {
            Ok(metadata) if metadata.is_symlink() => return Ok(None),
            Ok(metadata) => found = Some(metadata),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error).context("cannot read build directory"),
        }
    }
    Ok(found.map(|metadata| (path, metadata)))
}
