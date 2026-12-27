//! Resolution of a class to its entry in a sources JAR.

use std::{collections::HashMap, path::Path};

use anyhow::{Context, Result};

use crate::{
    index::{
        ArchiveEntry, ArchiveFile, BoundedEntryReader, InflateBudget, MavenIndex, NamedArchive,
        SourceResult, normalize_class_query,
    },
    utf8::drop_cut_character,
};

/// Source entry names that may declare one indexed class, in resolution order.
///
/// The classfile `SourceFile` attribute in the package directory comes first, then the
/// class-name convention `{outer}.java` and `{outer}.kt`. Each name also matches below any
/// leading directory prefix (for example `commonMain/` or `commonMain/kotlin/`) when the
/// class has a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::index) struct SourceEntryNames {
    pub(in crate::index) names: Vec<String>,
    allow_source_set_prefix: bool,
}

impl SourceEntryNames {
    pub(in crate::index) fn new(class_name: &str, source_file: Option<&str>) -> Self {
        let outer_class = class_name.split('$').next().unwrap_or(class_name);
        let outer_path = outer_class.replace('.', "/");
        let package_directory = outer_path
            .rfind('/')
            .map_or("", |position| &outer_path[..=position]);
        let mut names = Vec::new();
        if let Some(source_file) = source_file {
            names.push(format!("{package_directory}{source_file}"));
        }
        for convention in [format!("{outer_path}.java"), format!("{outer_path}.kt")] {
            if !names.contains(&convention) {
                names.push(convention);
            }
        }
        Self {
            allow_source_set_prefix: !package_directory.is_empty(),
            names,
        }
    }

    /// The most specific expected entry, reported when none of the names exists.
    pub(in crate::index) fn primary(&self) -> &str {
        // `new` always adds the two class-name convention names.
        self.names.first().map_or("", String::as_str)
    }

    /// Resolution rank of a source JAR entry; lower is better and `None` is no match. The
    /// exact form of a name ranks directly before its source-set prefixed form.
    pub(in crate::index) fn rank(&self, entry: &str) -> Option<usize> {
        self.names.iter().enumerate().find_map(|(index, name)| {
            if entry == name {
                Some(2 * index)
            } else if self.allow_source_set_prefix && has_directory_prefix(entry, name) {
                Some(2 * index + 1)
            } else {
                None
            }
        })
    }
}

/// Whether `entry` is `name` below a non-empty directory prefix of any depth.
fn has_directory_prefix(entry: &str, name: &str) -> bool {
    entry
        .strip_suffix(name)
        .and_then(|rest| rest.strip_suffix('/'))
        .is_some_and(|prefix| !prefix.is_empty())
}

/// The inflate budgets of the sources JARs that one tool call reads. Several binary JARs can
/// share one sources JAR, so all of its reads count against one budget.
pub(in crate::index) struct SourceBudgets {
    pub(in crate::index) jar_limit: u64,
    by_source: HashMap<usize, InflateBudget>,
}

impl SourceBudgets {
    pub(in crate::index) fn new(jar_limit: u64) -> Self {
        Self {
            jar_limit,
            by_source: HashMap::new(),
        }
    }

    pub(in crate::index) fn configured() -> Self {
        Self::new(crate::config::max_jar_inflated_bytes())
    }

    /// The budget of the sources JAR at `path`, which the index holds at `source_index`.
    pub(in crate::index) fn of(&mut self, source_index: usize, path: &Path) -> &mut InflateBudget {
        self.by_source
            .entry(source_index)
            .or_insert_with(|| InflateBudget::within_jar(path, self.jar_limit))
    }
}

/// Reads the best ranked entry of `names` from a sources JAR; ties go to the smallest name.
pub(in crate::index) fn read_source(
    path: &Path,
    names: &SourceEntryNames,
    max_bytes: usize,
    inflated: &mut InflateBudget,
) -> Result<Option<(String, String, bool)>> {
    let mut archive = NamedArchive::open(ArchiveFile::open(path)?)?;
    let mut selected: Option<(usize, String)> = None;
    for name in archive.file_names() {
        let name = name.context("cannot decode source JAR entry name")?;
        let Some(rank) = names.rank(&name) else {
            continue;
        };
        if selected
            .as_ref()
            .is_none_or(|(best, best_name)| (rank, &name) < (*best, best_name))
        {
            selected = Some((rank, name));
        }
    }
    let Some((_, name)) = selected else {
        return Ok(None);
    };
    let entry = archive
        .by_name(&name)
        .context("cannot read source JAR entry")?;
    let mut entry = BoundedEntryReader::new(ArchiveEntry::Zip(entry), inflated);
    let declared_size = usize::try_from(entry.size()).unwrap_or(usize::MAX);
    let mut bytes = Vec::with_capacity(declared_size.min(max_bytes));
    entry.read_bounded(max_bytes, &mut bytes)?;
    let truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
        drop_cut_character(&mut bytes);
    }
    Ok(Some((
        name,
        String::from_utf8_lossy(&bytes).into_owned(),
        truncated,
    )))
}

impl MavenIndex {
    pub fn class_source(
        &self,
        class_name: &str,
        jar_selector: Option<&str>,
        version: Option<&str>,
    ) -> Result<Vec<SourceResult>> {
        self.class_source_within(
            class_name,
            jar_selector,
            version,
            &mut SourceBudgets::configured(),
        )
    }

    pub(in crate::index) fn class_source_within(
        &self,
        class_name: &str,
        jar_selector: Option<&str>,
        version: Option<&str>,
        budgets: &mut SourceBudgets,
    ) -> Result<Vec<SourceResult>> {
        let normalized = normalize_class_query(class_name);
        let mut results = Vec::new();
        for (binary, class_name) in self.resolve_class(&normalized, jar_selector, version)? {
            let Some(source_index) = self.source_jar_of(binary) else {
                continue;
            };
            let source_jar = &self.jars[source_index];
            let names = binary.source_entry_names(class_name);
            if let Some((entry, source, truncated)) = read_source(
                &source_jar.path,
                &names,
                self.max_source_bytes,
                budgets.of(source_index, &source_jar.path),
            )? {
                results.push(SourceResult {
                    class_name: class_name.to_owned(),
                    source_jar: self.summary(source_jar),
                    entry,
                    source,
                    truncated,
                });
            }
        }
        Ok(results)
    }
}
