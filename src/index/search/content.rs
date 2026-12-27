//! Reading of JAR entries and text searches in resources and sources.

use std::path::Path;

use anyhow::{Context, Result, bail};
use regex::{Regex, RegexBuilder};

use crate::{
    blocking::Cancelled,
    index::{
        ArchiveEntry, ArchiveFile, ArchiveLimit, BoundedEntryReader, ClassArchive, InflateBudget,
        JarContentMatch, JarContentSearch, JarEntryContent, JarEntryContentKind, JarRecord,
        MavenIndex, NamedArchive, SCAN_CHECKPOINT_INTERVAL, SourceMatch, SourceSearch, file_label,
        is_addressable, note_scanned_unit,
    },
};

/// Compiles a `search_source` regular expression; the server validates a request with it too.
pub(crate) fn source_regex(query: &str, case_sensitive: bool) -> Result<Regex, regex::Error> {
    RegexBuilder::new(query)
        .case_insensitive(!case_sensitive)
        .build()
}

/// How `search_source` matches one source line.
enum LineMatcher {
    Exact(String),
    /// A lower-cased substring, compared with the lower-cased line.
    Folded(String),
    Pattern(Regex),
}

impl LineMatcher {
    pub(in crate::index) fn new(
        query: &str,
        regex: bool,
        case_sensitive: bool,
    ) -> Result<Self, regex::Error> {
        Ok(if regex {
            Self::Pattern(source_regex(query, case_sensitive)?)
        } else if case_sensitive {
            Self::Exact(query.to_owned())
        } else {
            Self::Folded(query.to_lowercase())
        })
    }

    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Exact(query) => line.contains(query),
            Self::Folded(query) => line.to_lowercase().contains(query),
            Self::Pattern(pattern) => pattern.is_match(line),
        }
    }
}

/// The progress of `search_source` in one sources JAR.
struct SourceScan<'a> {
    jar: &'a JarRecord,
    /// The Java and Kotlin entries, in the order in which they are read.
    entries: Vec<&'a str>,
    /// The first entry that is not yet searched.
    next: usize,
    /// The budget that the entry at `next` needs; `0` before it is known.
    next_cost: usize,
    /// Some entry was only partly read.
    truncated: bool,
    inflated: InflateBudget,
    matches: Vec<SourceMatch>,
}

impl<'a> SourceScan<'a> {
    /// `None` for a sources JAR without a source to search, which takes no budget share.
    pub(in crate::index) fn new(jar: &'a JarRecord) -> Result<Option<Self>, Cancelled> {
        let mut entries = Vec::new();
        for (position, entry) in jar.entries.iter().enumerate() {
            if position.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                crate::blocking::checkpoint()?;
            }
            note_scanned_unit();
            if entry.ends_with(".java") || entry.ends_with(".kt") {
                entries.push(entry.as_str());
            }
        }
        Ok((!entries.is_empty()).then(|| Self {
            jar,
            entries,
            next: 0,
            next_cost: 0,
            truncated: false,
            inflated: InflateBudget::of_archive(&jar.path),
            matches: Vec::new(),
        }))
    }

    pub(in crate::index) fn is_finished(&self) -> bool {
        self.next == self.entries.len()
    }

    fn is_incomplete(&self) -> bool {
        self.truncated || !self.is_finished()
    }
}

struct BoundedEntryContent {
    kind: JarEntryContentKind,
    text: Option<String>,
    bytes: Option<Vec<u8>>,
    original_size: u64,
    truncated: bool,
}

fn read_jar_entry(
    path: &Path,
    entry_path: &str,
    max_bytes: usize,
) -> Result<Option<BoundedEntryContent>> {
    let mut archive = ClassArchive::open(path).with_context(|| {
        format!(
            "indexed JAR is no longer a valid ZIP or class directory: {}",
            file_label(path)
        )
    })?;
    let Some(mut entry) = archive.by_name(entry_path)? else {
        return Ok(None);
    };

    let original_size = entry.size();
    let mut bytes = Vec::with_capacity(
        usize::try_from(original_size)
            .unwrap_or(usize::MAX)
            .min(max_bytes),
    );
    entry.read_bounded(max_bytes, &mut bytes).map_err(|error| {
        // The limit error names the JAR itself and must stay the reported message.
        if error.is::<ArchiveLimit>() {
            error
        } else {
            error.context(format!("cannot read JAR entry {entry_path}"))
        }
    })?;
    let truncated = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);

    let (kind, text, binary) = match String::from_utf8(bytes) {
        Ok(text) => (JarEntryContentKind::Text, Some(text), None),
        Err(error) if truncated && error.utf8_error().error_len().is_none() => {
            let valid_length = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid_length);
            let text = String::from_utf8(bytes).context("validated UTF-8 prefix became invalid")?;
            (JarEntryContentKind::Text, Some(text), None)
        }
        Err(error) => (JarEntryContentKind::Binary, None, Some(error.into_bytes())),
    };

    Ok(Some(BoundedEntryContent {
        kind,
        text,
        bytes: binary,
        original_size,
        truncated,
    }))
}

fn is_text_resource(entry: &str) -> bool {
    if entry == "META-INF/MANIFEST.MF" || entry.starts_with("META-INF/services/") {
        return true;
    }
    let extension = entry.rsplit_once('.').map(|(_, extension)| extension);
    matches!(
        extension,
        Some(
            "conf"
                | "config"
                | "factories"
                | "imports"
                | "json"
                | "list"
                | "properties"
                | "txt"
                | "xml"
                | "yaml"
                | "yml"
        )
    )
}

/// Length of `bytes` without a trailing UTF-8 sequence cut off by truncation;
/// invalid bytes elsewhere are kept for lossy decoding.
fn complete_utf8_prefix_len(bytes: &[u8]) -> usize {
    let mut offset = 0;
    loop {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => match error.error_len() {
                Some(invalid_len) => offset += error.valid_up_to() + invalid_len,
                None => return offset + error.valid_up_to(),
            },
        }
    }
}

fn matching_context(text: &str, query: &str) -> Option<(usize, String)> {
    text.lines().enumerate().find_map(|(index, line)| {
        line.to_lowercase().contains(query).then(|| {
            let context = line.chars().take(240).collect::<String>();
            (index + 1, context)
        })
    })
}

impl MavenIndex {
    pub fn jar_entry(&self, jar_selector: &str, entry_path: &str) -> Result<Vec<JarEntryContent>> {
        let requested = entry_path.replace('\\', "/");
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        // A listed name may itself start or end with white space (CP437 decodes the byte
        // 0xFF to a no-break space), so the exact request wins over the trimmed one.
        let jars = self.selected_jars(Some(jar_selector));
        let exact = jars
            .iter()
            .any(|jar| jar.entries.binary_search(&requested).is_ok());
        let entry_path = if exact { requested.as_str() } else { trimmed };
        // What the listing leaves out is not read either.
        if !is_addressable(entry_path) {
            return Ok(Vec::new());
        }

        jars.into_iter()
            .filter_map(
                |jar| match read_jar_entry(&jar.path, entry_path, self.max_source_bytes) {
                    Ok(Some(content)) => Some(Ok(JarEntryContent {
                        jar: self.summary(jar),
                        entry: entry_path.to_owned(),
                        content_kind: content.kind,
                        text: content.text,
                        bytes: content.bytes,
                        original_size: content.original_size,
                        truncated: content.truncated,
                    })),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                },
            )
            .collect()
    }

    pub fn search_jar_content(
        &self,
        query: &str,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Result<JarContentSearch> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(JarContentSearch {
                results: Vec::new(),
                incomplete: !self.unbuilt_modules.is_empty(),
                scanned_bytes: 0,
            });
        }
        let limit = self.limit(limit);
        let total_budget = self.max_source_bytes.saturating_mul(self.max_results);
        let mut results = Vec::new();
        let mut scanned_bytes = 0usize;
        let mut incomplete = !self.unbuilt_modules.is_empty();
        'jars: for jar in self
            .selected_jars(jar_selector)
            .into_iter()
            .filter(|jar| !jar.is_source())
        {
            let mut archive = ClassArchive::open(&jar.path)?;
            for entry_path in jar.entries.iter().filter(|entry| is_text_resource(entry)) {
                crate::blocking::checkpoint()?;
                let mut entry = archive.indexed_entry(entry_path)?;
                let declared_size = usize::try_from(entry.size()).unwrap_or(usize::MAX);
                if declared_size > self.max_source_bytes
                    || scanned_bytes.saturating_add(declared_size) > total_budget
                {
                    incomplete = true;
                    if scanned_bytes.saturating_add(declared_size) > total_budget {
                        break 'jars;
                    }
                    continue;
                }
                let mut bytes = Vec::with_capacity(declared_size);
                entry.read_bounded(self.max_source_bytes, &mut bytes)?;
                scanned_bytes = scanned_bytes.saturating_add(bytes.len());
                if bytes.len() > self.max_source_bytes {
                    // A class directory file grew after its size was read.
                    incomplete = true;
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                if let Some((line, context)) = matching_context(&text, &query) {
                    results.push(JarContentMatch {
                        jar: self.summary(jar),
                        entry: entry_path.clone(),
                        line,
                        context,
                    });
                    if results.len() == limit {
                        incomplete = true;
                        break 'jars;
                    }
                }
            }
        }
        Ok(JarContentSearch {
            results,
            incomplete,
            scanned_bytes,
        })
    }

    /// Searches the sources JARs within an aggregate read budget. Each round splits what is
    /// left of it evenly between the JARs that are not yet read to the end, and what a JAR
    /// leaves of its share passes to the following ones and to the next round.
    pub fn search_source(
        &self,
        query: &str,
        regex: bool,
        case_sensitive: bool,
        jar_selector: Option<&str>,
        context_lines: usize,
        limit: Option<usize>,
    ) -> Result<SourceSearch> {
        let query = query.trim();
        if query.is_empty() {
            bail!("source query must not be empty");
        }
        let matcher = LineMatcher::new(query, regex, case_sensitive)?;
        let context_lines = context_lines.min(10);
        let limit = self.limit(limit);
        let mut budget = self.max_source_bytes.saturating_mul(self.max_results);
        let mut scans = Vec::new();
        for (source_index, jar) in self.jars.iter().enumerate() {
            crate::blocking::checkpoint()?;
            if jar.is_source() && self.source_matches_selector(source_index, jar, jar_selector) {
                scans.extend(SourceScan::new(jar)?);
            }
        }
        let mut found = 0usize;
        let mut scanned_bytes = 0usize;
        let mut advanced = true;
        while advanced && found < limit {
            advanced = false;
            // The JARs of this round that may still use a share of the budget.
            let mut waiting = scans.iter().filter(|scan| !scan.is_finished()).count();
            for scan in scans.iter_mut().filter(|scan| !scan.is_finished()) {
                let share = budget / waiting;
                waiting -= 1;
                if scan.next_cost > share {
                    continue;
                }
                let (next, matches) = (scan.next, scan.matches.len());
                let used =
                    self.scan_source_jar(scan, share, &matcher, context_lines, limit - found)?;
                found += scan.matches.len() - matches;
                budget = budget.saturating_sub(used);
                scanned_bytes = scanned_bytes.saturating_add(used);
                advanced |= scan.next > next;
                if found == limit {
                    break;
                }
            }
        }
        let incomplete =
            !self.unbuilt_modules.is_empty() || scans.iter().any(SourceScan::is_incomplete);
        let results = scans
            .into_iter()
            .flat_map(|scan| {
                let incomplete = scan.is_incomplete();
                scan.matches.into_iter().map(move |found| SourceMatch {
                    incomplete,
                    ..found
                })
            })
            .collect();
        Ok(SourceSearch {
            results,
            incomplete,
            scanned_bytes,
        })
    }

    /// Reads further entries of one sources JAR until the next one does not fit into `share`
    /// bytes or `room` further matches are collected; returns the bytes searched. `scan.next`
    /// stays at an entry at which the matches fill `room`, so the JAR counts as incomplete.
    fn scan_source_jar(
        &self,
        scan: &mut SourceScan<'_>,
        share: usize,
        matcher: &LineMatcher,
        context_lines: usize,
        room: usize,
    ) -> Result<usize> {
        let source_jar = scan.jar;
        let room = scan.matches.len() + room;
        let mut archive = NamedArchive::open(ArchiveFile::open(&source_jar.path)?)?;
        let mut used = 0usize;
        while let Some(entry_path) = scan.entries.get(scan.next) {
            crate::blocking::checkpoint()?;
            let mut entry = BoundedEntryReader::new(
                ArchiveEntry::Zip(archive.by_name(entry_path)?),
                &mut scan.inflated,
            );
            let declared_size = usize::try_from(entry.size()).unwrap_or(usize::MAX);
            let cost = declared_size.min(self.max_source_bytes);
            if cost > share.saturating_sub(used) {
                scan.next_cost = cost;
                break;
            }
            let mut bytes = Vec::with_capacity(cost);
            entry.read_bounded(self.max_source_bytes, &mut bytes)?;
            let truncated = bytes.len() > self.max_source_bytes;
            scan.truncated |= truncated;
            bytes.truncate(self.max_source_bytes);
            if truncated {
                bytes.truncate(complete_utf8_prefix_len(&bytes));
            }
            used = used.saturating_add(bytes.len());
            let text = String::from_utf8_lossy(&bytes);
            let lines = text.lines().collect::<Vec<_>>();
            for (line_index, line) in lines.iter().enumerate() {
                if !matcher.is_match(line) {
                    continue;
                }
                let start = line_index.saturating_sub(context_lines);
                let end = (line_index + context_lines + 1).min(lines.len());
                scan.matches.push(SourceMatch {
                    source_jar: self.summary(source_jar),
                    entry: (*entry_path).to_owned(),
                    line: line_index + 1,
                    context: lines[start..end].join("\n"),
                    truncated,
                    // Known only when the whole search is over.
                    incomplete: false,
                });
                if scan.matches.len() == room {
                    return Ok(used);
                }
            }
            scan.next += 1;
        }
        Ok(used)
    }
}
