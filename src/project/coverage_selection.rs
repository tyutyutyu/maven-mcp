//! Chooses which JaCoCo reports count for which module, so that every class counts once.
//!
//! A report with `group` elements is an aggregate report (`report-aggregate`): each innermost
//! group holds one module. A module that an aggregate report covers is read from the first
//! such report only; its own reports are ignored. Every other module is read from its own
//! reports, and several of them (unit and integration tests) are merged.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    path::PathBuf,
};

use super::{
    RawJacocoCounter, RawJacocoGroup, RawJacocoPackage, RawJacocoReport, RawJacocoSourceFile,
};

/// The JaCoCo counter types that the coverage results report.
const COUNTER_TYPES: [&str; 5] = ["INSTRUCTION", "BRANCH", "LINE", "METHOD", "CLASS"];
const LINE: &str = "LINE";

/// One parsed report file and the module whose build directory holds it.
pub(super) struct LoadedReport {
    pub owner: String,
    pub path: PathBuf,
    pub report: RawJacocoReport,
}

/// Whose coverage a report holds. A group name is report content, so it is never taken for a
/// module selector, also when both are spelled alike.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct CoverageOwner {
    /// The module selector, or the name of an aggregate group that names no single module.
    pub name: String,
    pub is_group: bool,
}

/// The data that one report file holds about one owner.
pub(super) struct CoverageData {
    /// The report file, for the staleness check.
    pub path: PathBuf,
    counters: Vec<RawJacocoCounter>,
    classes: Vec<CoverageClass>,
    source_files: Vec<SourceFile>,
}

pub(super) struct CoverageClass {
    pub package: String,
    pub name: String,
    pub counters: Vec<RawJacocoCounter>,
}

/// The lines of one source file of a package.
struct SourceFile {
    package: String,
    file: RawJacocoSourceFile,
}

impl CoverageData {
    fn new(
        path: PathBuf,
        counters: Vec<RawJacocoCounter>,
        packages: Vec<RawJacocoPackage>,
    ) -> Self {
        let mut data = Self {
            path,
            counters,
            classes: Vec::new(),
            source_files: Vec::new(),
        };
        for package in packages {
            let name = package.name;
            data.classes
                .extend(package.classes.into_iter().map(|class| CoverageClass {
                    package: name.clone(),
                    name: class.name,
                    counters: class.counters,
                }));
            data.source_files
                .extend(package.source_files.into_iter().map(|file| SourceFile {
                    package: name.clone(),
                    file,
                }));
        }
        data
    }

    /// Adds another project of the same report.
    fn add(&mut self, other: Self) {
        for counter in other.counters {
            match self
                .counters
                .iter_mut()
                .find(|kept| kept.kind == counter.kind)
            {
                Some(kept) => {
                    kept.missed = kept.missed.saturating_add(counter.missed);
                    kept.covered = kept.covered.saturating_add(counter.covered);
                }
                None => self.counters.push(counter),
            }
        }
        self.classes.extend(other.classes);
        self.source_files.extend(other.source_files);
    }
}

/// The reports that count, by owner. `modules` maps the artifact ID of every reactor module to
/// its selector. Only a group that names exactly one module replaces that module's own reports.
/// A group that names none is listed under the group name. A group whose artifact ID several
/// modules share cannot be assigned: it is dropped when one of them has its own reports, so
/// nothing counts twice, and is otherwise listed under the group name.
pub(super) fn select(
    reports: Vec<LoadedReport>,
    modules: &[(String, String)],
) -> BTreeMap<CoverageOwner, Vec<CoverageData>> {
    let mut own: BTreeMap<CoverageOwner, Vec<CoverageData>> = BTreeMap::new();
    let mut aggregates = Vec::new();
    for loaded in reports {
        if loaded.report.groups.is_empty() {
            let owner = CoverageOwner {
                name: loaded.owner,
                is_group: false,
            };
            own.entry(owner).or_default().push(CoverageData::new(
                loaded.path,
                loaded.report.counters,
                loaded.report.packages,
            ));
        } else {
            aggregates.push((loaded.path, loaded.report.groups));
        }
    }
    let own_modules = own
        .keys()
        .map(|owner| owner.name.clone())
        .collect::<BTreeSet<_>>();
    let mut aggregated: BTreeMap<CoverageOwner, CoverageData> = BTreeMap::new();
    for (path, report_groups) in aggregates {
        let mut groups = Vec::new();
        innermost_groups(report_groups, &mut groups);
        // The owners that an earlier aggregate report already covers.
        let covered = aggregated.keys().cloned().collect::<BTreeSet<_>>();
        for group in groups {
            let Some(owner) = group_owner(&group.name, modules, &own_modules) else {
                continue;
            };
            if covered.contains(&owner) {
                continue;
            }
            let data = CoverageData::new(path.clone(), group.counters, group.packages);
            match aggregated.entry(owner) {
                Entry::Vacant(entry) => {
                    entry.insert(data);
                }
                Entry::Occupied(mut entry) => entry.get_mut().add(data),
            }
        }
    }
    own.extend(
        aggregated
            .into_iter()
            .map(|(owner, data)| (owner, vec![data])),
    );
    own
}

/// The owner of an aggregate group, or `None` when the group must not count.
fn group_owner(
    name: &str,
    modules: &[(String, String)],
    own_modules: &BTreeSet<String>,
) -> Option<CoverageOwner> {
    let matches = modules
        .iter()
        .filter(|(artifact_id, _)| artifact_id == name)
        .map(|(_, selector)| selector)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [selector] => Some(CoverageOwner {
            name: (*selector).clone(),
            is_group: false,
        }),
        ambiguous
            if ambiguous
                .iter()
                .any(|selector| own_modules.contains(*selector)) =>
        {
            None
        }
        _ => Some(CoverageOwner {
            name: name.to_owned(),
            is_group: true,
        }),
    }
}

fn innermost_groups(groups: Vec<RawJacocoGroup>, innermost: &mut Vec<RawJacocoGroup>) {
    for mut group in groups {
        if group.groups.is_empty() {
            innermost.push(group);
        } else {
            innermost_groups(std::mem::take(&mut group.groups), innermost);
        }
    }
}

/// The module counters and classes of the selected reports of one owner. A single report is
/// taken as it is. Of several reports, the lines are united per source file, and the classes are
/// merged per counter type, keeping the one with the most covered items: a class does not say
/// which of its items each run covered, so that is a lower bound of their union.
pub(super) fn merge(mut data: Vec<CoverageData>) -> (Vec<RawJacocoCounter>, Vec<CoverageClass>) {
    if data.len() == 1
        && let Some(only) = data.pop()
    {
        return (only.counters, only.classes);
    }
    let lines = line_union(&data);
    let mut merged: BTreeMap<(String, String), BTreeMap<String, RawJacocoCounter>> =
        BTreeMap::new();
    let mut module_counters = BTreeMap::new();
    for source in data {
        for class in source.classes {
            let counters = merged.entry((class.package, class.name)).or_default();
            for counter in class.counters {
                keep_most_covered(counters, counter);
            }
        }
        for counter in source.counters {
            keep_most_covered(&mut module_counters, counter);
        }
    }
    // The module totals follow the merged classes; a type that no class has keeps the best
    // total of the reports. An enclosing class and its nested classes can share a line, so
    // lines are never summed over the classes.
    for kind in COUNTER_TYPES.into_iter().filter(|kind| *kind != LINE) {
        let of_classes = merged.values().filter_map(|counters| counters.get(kind));
        let total = of_classes.fold(None, |total: Option<(u64, u64)>, counter| {
            let (missed, covered) = total.unwrap_or_default();
            Some((
                missed.saturating_add(counter.missed),
                covered.saturating_add(counter.covered),
            ))
        });
        if let Some((missed, covered)) = total {
            module_counters.insert(kind.to_owned(), counter(kind, missed, covered));
        }
    }
    if let Some((missed, covered)) = lines {
        module_counters.insert(LINE.to_owned(), counter(LINE, missed, covered));
    }
    let classes = merged
        .into_iter()
        .map(|((package, name), counters)| CoverageClass {
            package,
            name,
            counters: counters.into_values().collect(),
        })
        .collect();
    (module_counters.into_values().collect(), classes)
}

fn counter(kind: &str, missed: u64, covered: u64) -> RawJacocoCounter {
    RawJacocoCounter {
        kind: kind.to_owned(),
        missed,
        covered,
    }
}

/// Missed and covered lines of all reports together, a line being covered when any report
/// covers it. `None` when a report counts lines without listing them, or none lists any: the
/// best line total of the reports then stands in as an approximation.
fn line_union(data: &[CoverageData]) -> Option<(u64, u64)> {
    let mut lines = BTreeMap::new();
    for source in data {
        let listed = source
            .source_files
            .iter()
            .any(|source_file| !source_file.file.lines.is_empty());
        if !listed && source.counters.iter().any(|counter| counter.kind == LINE) {
            return None;
        }
        for SourceFile { package, file } in &source.source_files {
            for line in &file.lines {
                let covered = lines
                    .entry((package.as_str(), file.name.as_str(), line.number))
                    .or_insert(false);
                *covered |= line.covered_instructions > 0;
            }
        }
    }
    let total = u64::try_from(lines.len()).ok()?;
    let covered = u64::try_from(lines.values().filter(|covered| **covered).count()).ok()?;
    (total > 0).then(|| (total - covered, covered))
}

fn keep_most_covered(counters: &mut BTreeMap<String, RawJacocoCounter>, counter: RawJacocoCounter) {
    let better = counters
        .get(&counter.kind)
        .is_none_or(|kept| (counter.covered, kept.missed) > (kept.covered, counter.missed));
    if better {
        counters.insert(counter.kind.clone(), counter);
    }
}
