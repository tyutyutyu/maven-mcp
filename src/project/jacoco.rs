//! The coverage that the JaCoCo reports of the reactor modules hold.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use super::{
    CoverageClass, CoverageOwner, LoadedReport, MavenRunner, coverage_selection, is_zero,
    report_files,
};

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageCounter {
    pub missed: u64,
    pub covered: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema, PartialEq)]
pub struct CoverageMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub methods: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<CoverageCounter>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct ModuleCoverage {
    pub module: String,
    pub metrics: CoverageMetrics,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "JaCoCo report state: available, missing (no report), stale (older than a file in the module's target/classes or target/test-classes; a source edit that was not compiled is not detected) or invalid (unreadable or malformed)"
)]
pub enum CoverageStatus {
    Available,
    Missing,
    Stale,
    Invalid,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageSummaryResult {
    #[schemars(description = "Whether JaCoCo reports were found, current and readable")]
    pub status: CoverageStatus,
    pub project_metrics: CoverageMetrics,
    pub reports: Vec<ModuleCoverage>,
    pub missing_modules: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(
        description = "There are more JaCoCo reports than the limit of 4096; the oldest ones were not read, so the coverage is partial"
    )]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(description = "Number of JaCoCo reports that were not read because of that limit")]
    pub skipped_reports: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageGap {
    pub module: String,
    pub package_name: String,
    pub class_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<CoverageCounter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction: Option<CoverageCounter>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct CoverageGapResult {
    #[schemars(description = "Whether JaCoCo reports were found, current and readable")]
    pub status: CoverageStatus,
    pub gaps: Vec<CoverageGap>,
    pub missing_modules: Vec<String>,
    #[schemars(
        description = "The gap list was cut at the result limit, or JaCoCo reports were skipped (see skipped_reports); further gaps exist beyond the listed ones"
    )]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(
        description = "Number of JaCoCo reports that were not read because there are more than 4096"
    )]
    pub skipped_reports: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl MavenRunner {
    pub fn jacoco_coverage(&self) -> CoverageSummaryResult {
        match self.read_jacoco_reports() {
            Ok(reports) => coverage_summary(reports),
            Err(error) => CoverageSummaryResult {
                status: CoverageStatus::Invalid,
                project_metrics: CoverageMetrics::default(),
                reports: Vec::new(),
                missing_modules: Vec::new(),
                incomplete: false,
                skipped_reports: 0,
                error: Some(error.to_string()),
            },
        }
    }

    pub fn jacoco_coverage_gaps(&self, limit: Option<usize>) -> CoverageGapResult {
        let limit = limit.unwrap_or(self.max_results).min(self.max_results);
        match self.read_jacoco_reports() {
            Ok(reports) => coverage_gaps(reports, limit),
            Err(error) => CoverageGapResult {
                status: CoverageStatus::Invalid,
                gaps: Vec::new(),
                missing_modules: Vec::new(),
                incomplete: false,
                skipped_reports: 0,
                error: Some(error.to_string()),
            },
        }
    }

    pub(super) fn read_jacoco_reports(&self) -> Result<ParsedCoverageReports> {
        let expected = self.coverage_module_roots();
        let (paths, skipped) =
            report_files::jacoco_reports(&self.report_modules(), crate::config::MAX_XML_FILES)?;
        let mut loaded = Vec::new();
        let mut xml_budget = crate::config::XmlBudget::default();
        for (owner, path) in paths {
            crate::blocking::checkpoint()?;
            let xml = xml_budget.read_report(&path).map_err(|error| {
                if error.is::<quick_xml::Error>() {
                    anyhow::anyhow!("invalid JaCoCo XML report: {error:#}")
                } else {
                    anyhow::anyhow!("cannot read JaCoCo report: {error:#}")
                }
            })?;
            let report: RawJacocoReport = quick_xml::de::from_str(&xml)
                .with_context(|| format!("invalid JaCoCo XML report for module {owner}"))?;
            loaded.push(LoadedReport {
                owner,
                path,
                report,
            });
        }
        let artifacts = std::iter::once((self.project.artifact_id.clone(), ".".to_owned()))
            .chain(
                self.project
                    .modules
                    .iter()
                    .map(|module| (module.artifact_id.clone(), module.selector.clone())),
            )
            .collect::<Vec<_>>();
        let mut reports = Vec::new();
        for (owner, data) in coverage_selection::select(loaded, &artifacts) {
            // A group name is report content and never becomes a path.
            let module_root = if owner.is_group {
                self.root.clone()
            } else {
                self.module_directory(&owner.name)
            };
            let mut stale = false;
            for source in &data {
                stale = stale || report_is_stale(&source.path, &module_root)?;
            }
            let (counters, classes) = coverage_selection::merge(data);
            reports.push(ParsedCoverageReport {
                owner,
                metrics: coverage_metrics(&counters),
                classes,
                stale,
            });
        }
        let missing_modules = expected
            .into_keys()
            .filter(|module| {
                !reports
                    .iter()
                    .any(|report| !report.owner.is_group && report.owner.name == *module)
            })
            .collect();
        Ok(ParsedCoverageReports {
            reports,
            missing_modules,
            skipped,
        })
    }

    fn coverage_module_roots(&self) -> BTreeMap<String, PathBuf> {
        let mut modules = BTreeMap::new();
        if self.project.packaging != "pom" {
            modules.insert(".".to_owned(), self.root.clone());
        }
        for module in &self.project.modules {
            let directory = self.module_directory(&module.selector);
            // An inactive profile module is never built, so it has no report to miss.
            let built = module.profile.is_none() || directory.join("target").is_dir();
            if module.packaging != "pom" && built {
                modules.insert(module.selector.clone(), directory);
            }
        }
        modules
    }
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct RawJacocoReport {
    #[serde(rename = "group", default)]
    pub(super) groups: Vec<RawJacocoGroup>,
    #[serde(rename = "package", default)]
    pub(super) packages: Vec<RawJacocoPackage>,
    #[serde(rename = "counter", default)]
    pub(super) counters: Vec<RawJacocoCounter>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawJacocoGroup {
    #[serde(rename = "@name", default)]
    pub(super) name: String,
    #[serde(rename = "group", default)]
    pub(super) groups: Vec<RawJacocoGroup>,
    #[serde(rename = "package", default)]
    pub(super) packages: Vec<RawJacocoPackage>,
    #[serde(rename = "counter", default)]
    pub(super) counters: Vec<RawJacocoCounter>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct RawJacocoCounter {
    #[serde(rename = "@type")]
    pub(super) kind: String,
    #[serde(rename = "@missed")]
    pub(super) missed: u64,
    #[serde(rename = "@covered")]
    pub(super) covered: u64,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawJacocoPackage {
    #[serde(rename = "@name", default)]
    pub(super) name: String,
    #[serde(rename = "class", default)]
    pub(super) classes: Vec<RawJacocoClass>,
    #[serde(rename = "sourcefile", default)]
    pub(super) source_files: Vec<RawJacocoSourceFile>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawJacocoSourceFile {
    #[serde(rename = "@name", default)]
    pub(super) name: String,
    #[serde(rename = "line", default)]
    pub(super) lines: Vec<RawJacocoLine>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(super) struct RawJacocoLine {
    #[serde(rename = "@nr")]
    pub(super) number: u64,
    #[serde(rename = "@ci", default)]
    pub(super) covered_instructions: u64,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawJacocoClass {
    #[serde(rename = "@name", default)]
    pub(super) name: String,
    #[serde(rename = "counter", default)]
    pub(super) counters: Vec<RawJacocoCounter>,
}

struct ParsedCoverageReport {
    owner: CoverageOwner,
    metrics: CoverageMetrics,
    classes: Vec<CoverageClass>,
    stale: bool,
}

pub(super) struct ParsedCoverageReports {
    reports: Vec<ParsedCoverageReport>,
    missing_modules: Vec<String>,
    /// Reports beyond `MAX_XML_FILES`, which were not read.
    skipped: usize,
}

fn report_is_stale(report: &Path, module_root: &Path) -> Result<bool> {
    let report_modified = report.metadata()?.modified()?;
    for directory in ["target/classes", "target/test-classes"] {
        let directory = module_root.join(directory);
        if !directory.is_dir() {
            continue;
        }
        for entry in WalkDir::new(directory).follow_links(false) {
            crate::blocking::checkpoint()?;
            let entry = entry.context("cannot read compiled class directory")?;
            if entry.file_type().is_file() && entry.metadata()?.modified()? > report_modified {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn coverage_counter(counter: &RawJacocoCounter) -> CoverageCounter {
    let total = counter.missed + counter.covered;
    CoverageCounter {
        missed: counter.missed,
        covered: counter.covered,
        percent: (total > 0).then(|| counter.covered as f64 * 100.0 / total as f64),
    }
}

fn coverage_metrics(counters: &[RawJacocoCounter]) -> CoverageMetrics {
    let find = |kind: &str| {
        counters
            .iter()
            .find(|counter| counter.kind == kind)
            .map(coverage_counter)
    };
    CoverageMetrics {
        instructions: find("INSTRUCTION"),
        branches: find("BRANCH"),
        lines: find("LINE"),
        methods: find("METHOD"),
        classes: find("CLASS"),
    }
}

fn coverage_status(reports: &[ParsedCoverageReport]) -> CoverageStatus {
    if reports.is_empty() {
        CoverageStatus::Missing
    } else if reports.iter().any(|report| report.stale) {
        CoverageStatus::Stale
    } else {
        CoverageStatus::Available
    }
}

fn coverage_summary(parsed: ParsedCoverageReports) -> CoverageSummaryResult {
    let status = coverage_status(&parsed.reports);
    let project_metrics =
        aggregate_coverage_metrics(parsed.reports.iter().map(|report| &report.metrics));
    CoverageSummaryResult {
        status,
        project_metrics,
        reports: parsed
            .reports
            .into_iter()
            .map(|report| ModuleCoverage {
                module: report.owner.name,
                metrics: report.metrics,
                stale: report.stale,
            })
            .collect(),
        missing_modules: parsed.missing_modules,
        incomplete: parsed.skipped > 0,
        skipped_reports: parsed.skipped,
        error: None,
    }
}

fn aggregate_coverage_metrics<'a>(
    metrics: impl Iterator<Item = &'a CoverageMetrics>,
) -> CoverageMetrics {
    let metrics = metrics.collect::<Vec<_>>();
    let sum = |select: fn(&CoverageMetrics) -> &Option<CoverageCounter>| {
        let counters = metrics
            .iter()
            .filter_map(|metrics| select(metrics).as_ref())
            .collect::<Vec<_>>();
        (!counters.is_empty()).then(|| {
            let missed = counters.iter().map(|counter| counter.missed).sum();
            let covered = counters.iter().map(|counter| counter.covered).sum();
            let total = missed + covered;
            CoverageCounter {
                missed,
                covered,
                percent: (total > 0).then(|| covered as f64 * 100.0 / total as f64),
            }
        })
    };
    CoverageMetrics {
        instructions: sum(|metrics| &metrics.instructions),
        branches: sum(|metrics| &metrics.branches),
        lines: sum(|metrics| &metrics.lines),
        methods: sum(|metrics| &metrics.methods),
        classes: sum(|metrics| &metrics.classes),
    }
}

fn coverage_gaps(parsed: ParsedCoverageReports, limit: usize) -> CoverageGapResult {
    let status = coverage_status(&parsed.reports);
    let mut ranked = parsed
        .reports
        .iter()
        .flat_map(|report| {
            report.classes.iter().map(move |class| {
                let metrics = coverage_metrics(&class.counters);
                let score = metrics
                    .lines
                    .as_ref()
                    .or(metrics.instructions.as_ref())
                    .map_or(u64::MAX, coverage_basis_points);
                let missed = metrics
                    .lines
                    .as_ref()
                    .or(metrics.instructions.as_ref())
                    .map_or(0, |counter| counter.missed);
                (
                    score,
                    std::cmp::Reverse(missed),
                    CoverageGap {
                        module: report.owner.name.clone(),
                        package_name: class.package.replace('/', "."),
                        class_name: class.name.replace('/', "."),
                        line: metrics.lines,
                        branch: metrics.branches,
                        instruction: metrics.instructions,
                    },
                )
            })
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        (&left.0, &left.1, &left.2.module, &left.2.class_name).cmp(&(
            &right.0,
            &right.1,
            &right.2.module,
            &right.2.class_name,
        ))
    });
    let incomplete = ranked.len() > limit || parsed.skipped > 0;
    CoverageGapResult {
        status,
        gaps: ranked
            .into_iter()
            .take(limit)
            .map(|(_, _, gap)| gap)
            .collect(),
        missing_modules: parsed.missing_modules,
        incomplete,
        skipped_reports: parsed.skipped,
        error: None,
    }
}

fn coverage_basis_points(counter: &CoverageCounter) -> u64 {
    let total = counter.missed + counter.covered;
    counter
        .covered
        .saturating_mul(10_000)
        .checked_div(total)
        .unwrap_or(u64::MAX)
}
