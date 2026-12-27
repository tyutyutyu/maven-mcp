//! Class archives (JARs and class directories): their limits, entries and manifest.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

#[cfg(test)]
use super::{ARCHIVE_OPENS, probe};
use super::{
    ArchiveFile, ArchiveLimit, BoundedEntryReader, ENTRIES_PER_CHECKPOINT, EntryNames,
    InflateBudget, NamedArchive, entry_name_limit, is_addressable, persisted, take, total_with,
};

/// Public errors name an archive by its file name only, never by its absolute host path; logs
/// do not name it at all.
pub(super) fn file_label(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .map_or(std::borrow::Cow::Borrowed("<unnamed>"), |name| {
            name.to_string_lossy()
        })
}

/// The archive limits an index build or API comparison starts with.
#[derive(Debug, Clone, Copy)]
pub(super) struct ArchiveLimits {
    pub(super) entries: usize,
    pub(super) names: usize,
    pub(super) jar_entries: usize,
    /// Bytes that entry reads may inflate in the whole build.
    pub(super) inflated: u64,
    /// Bytes that entry reads may inflate from one archive.
    pub(super) jar_inflated: u64,
}

impl ArchiveLimits {
    pub(super) fn configured() -> Self {
        Self {
            entries: crate::config::max_index_entries(),
            names: crate::config::max_index_name_bytes(),
            jar_entries: crate::config::max_jar_entries(),
            inflated: crate::config::max_index_inflated_bytes(),
            jar_inflated: crate::config::max_jar_inflated_bytes(),
        }
    }

    pub(super) fn budget(self) -> ArchiveBudget {
        ArchiveBudget {
            build: Arc::new(BuildRemaining {
                entries: AtomicU64::new(self.entries as u64),
                names: AtomicU64::new(self.names as u64),
                inflated: Arc::new(AtomicU64::new(self.inflated)),
                limits: self,
            }),
            jar_entries: self.jar_entries,
            jar_inflated: self.jar_inflated,
            charged: persisted::PreflightCharge::default(),
            decoded_name_bytes: 0,
        }
    }
}

/// What is left of the build-wide limits.
#[derive(Debug)]
pub(super) struct BuildRemaining {
    pub(super) entries: AtomicU64,
    pub(super) names: AtomicU64,
    pub(super) inflated: Arc<AtomicU64>,
    /// The limits the build started with.
    limits: ArchiveLimits,
}

/// A handle on the archive limits of one build. Every handle of a build, one per JAR that the
/// index workers read, charges the same remaining totals.
#[derive(Debug)]
pub(super) struct ArchiveBudget {
    pub(super) build: Arc<BuildRemaining>,
    pub(super) jar_entries: usize,
    pub(super) jar_inflated: u64,
    /// What was charged through this handle; the index cache stores it with a record.
    pub(super) charged: persisted::PreflightCharge,
    /// Upper bound of the bytes of the names charged through this handle once decoded.
    pub(super) decoded_name_bytes: u64,
}

impl ArchiveBudget {
    pub(super) fn configured() -> Self {
        ArchiveLimits::configured().budget()
    }

    /// A handle of the same build through which nothing was charged yet.
    pub(super) fn for_jar(&self) -> Self {
        Self {
            build: Arc::clone(&self.build),
            jar_entries: self.jar_entries,
            jar_inflated: self.jar_inflated,
            charged: persisted::PreflightCharge::default(),
            decoded_name_bytes: 0,
        }
    }

    /// Records what was read through `archive`, which [`ClassArchive::limit_to`] already
    /// charged against the build while it was read.
    pub(super) fn charge_inflated(&mut self, archive: &ClassArchive) {
        self.charged.inflated_bytes += archive.inflated.inflated();
    }

    pub(super) fn remaining_entries(&self) -> u64 {
        self.build.entries.load(Ordering::Relaxed)
    }

    pub(super) fn jar_entries_limit(&self, path: &Path, entries: u64) -> ArchiveLimit {
        ArchiveLimit::new(path, "MAX_JAR_ENTRIES", entries, self.jar_entries as u64)
    }

    /// The violation of the build-wide entry limit by `entries` more from the archive at `path`.
    pub(super) fn index_entries_limit(&self, path: &Path, entries: u64) -> ArchiveLimit {
        let maximum = self.build.limits.entries as u64;
        ArchiveLimit::new(
            path,
            "MAX_INDEX_ENTRIES",
            total_with(maximum, &self.build.entries, entries),
            maximum,
        )
    }

    pub(super) fn take_entries(&mut self, path: &Path, entries: usize) -> Result<()> {
        if !take(&self.build.entries, entries as u64) {
            return Err(self.index_entries_limit(path, entries as u64).into());
        }
        self.charged.entries += entries;
        Ok(())
    }

    pub(super) fn take_names(&mut self, path: &Path, name_bytes: usize) -> Result<()> {
        if !take(&self.build.names, name_bytes as u64) {
            let maximum = self.build.limits.names as u64;
            return Err(ArchiveLimit::new(
                path,
                "MAX_INDEX_NAME_BYTES",
                total_with(maximum, &self.build.names, name_bytes as u64),
                maximum,
            )
            .into());
        }
        self.charged.name_bytes += name_bytes;
        Ok(())
    }

    /// The violation of the build-wide inflation limit by `bytes` more from the archive at
    /// `path`.
    pub(super) fn index_inflated_limit(&self, path: &Path, bytes: u64) -> ArchiveLimit {
        let maximum = self.build.limits.inflated;
        ArchiveLimit::new(
            path,
            "MAX_INDEX_INFLATED_BYTES",
            total_with(maximum, &self.build.inflated, bytes),
            maximum,
        )
    }

    /// Takes bytes that a reused record inflated when it was read; `false` when the build
    /// has fewer left.
    pub(super) fn take_inflated(&mut self, bytes: u64) -> bool {
        let taken = take(&self.build.inflated, bytes);
        if taken {
            self.charged.inflated_bytes += bytes;
        }
        taken
    }

    /// Charges one entry with the raw bytes of its name.
    pub(super) fn reserve(&mut self, path: &Path, name: &[u8]) -> Result<()> {
        self.take_entries(path, 1)?;
        self.take_names(path, name.len())?;
        // A byte outside ASCII decodes to at most three bytes, in any name encoding.
        let non_ascii = name.iter().filter(|byte| !byte.is_ascii()).count();
        self.decoded_name_bytes += (name.len() + 2 * non_ascii) as u64;
        Ok(())
    }
}

/// A class archive: a JAR or a reactor output directory such as `target/classes`. Entry
/// names always use `/` and are relative to the archive root.
pub(super) struct ClassArchive {
    pub(super) source: ArchiveSource,
    /// Counts every entry read through this handle.
    pub(super) inflated: InflateBudget,
    #[cfg(test)]
    pub(super) path: PathBuf,
}

pub(super) enum ArchiveSource {
    Zip(NamedArchive),
    Directory(PathBuf),
}

pub(super) enum ArchiveEntry<'a> {
    Zip(zip::read::ZipFile<'a, ArchiveFile>),
    File { file: File, size: u64 },
}

impl ArchiveEntry<'_> {
    pub(super) fn size(&self) -> u64 {
        match self {
            Self::Zip(entry) => entry.size(),
            Self::File { size, .. } => *size,
        }
    }
}

impl BoundedEntryReader<'_, ArchiveEntry<'_>> {
    /// The size the archive or the file system declares for the entry.
    pub(super) fn size(&self) -> u64 {
        self.entry().size()
    }
}

impl Read for ArchiveEntry<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Zip(entry) => entry.read(buffer),
            Self::File { file, .. } => file.read(buffer),
        }
    }
}

impl ClassArchive {
    pub(super) fn open(path: &Path) -> Result<Self> {
        if path.is_dir() {
            let root = path
                .canonicalize()
                .with_context(|| format!("cannot open class directory {}", file_label(path)))?;
            return Ok(Self::of_source(path, ArchiveSource::Directory(root)));
        }
        let file =
            ArchiveFile::open(path).with_context(|| format!("cannot open {}", file_label(path)))?;
        Self::open_zip(path, file)
    }

    /// Opens the JAR at `path` through `file`, which serves what the preflight loaded.
    pub(super) fn open_zip(path: &Path, file: ArchiveFile) -> Result<Self> {
        let archive = NamedArchive::open(file)
            .with_context(|| format!("invalid ZIP/JAR: {}", file_label(path)))?;
        Ok(Self::of_source(path, ArchiveSource::Zip(archive)))
    }

    fn of_source(path: &Path, source: ArchiveSource) -> Self {
        #[cfg(test)]
        {
            ARCHIVE_OPENS.with(|opens| opens.set(opens.get() + 1));
            probe::emit(path, probe::Event::Opened);
        }
        Self {
            source,
            inflated: InflateBudget::of_archive(path),
            #[cfg(test)]
            path: path.to_owned(),
        }
    }

    /// Keeps the entry reads from here on also within what is left of `budget`.
    pub(super) fn limit_to(&mut self, path: &Path, budget: &ArchiveBudget) {
        self.inflated = InflateBudget::new(
            path,
            budget.jar_inflated,
            budget.build.limits.inflated,
            Arc::clone(&budget.build.inflated),
        );
    }

    /// The names of the regular files in the archive. Directories and, for class
    /// directories, symbolic links are not entries.
    pub(super) fn entry_names(&mut self) -> Result<EntryNames> {
        match &mut self.source {
            ArchiveSource::Zip(archive) => archive.entry_names(),
            ArchiveSource::Directory(root) => directory_entry_names(root),
        }
    }

    /// Opens a regular file entry; `None` when the archive has no such file.
    pub(super) fn by_name(
        &mut self,
        name: &str,
    ) -> Result<Option<BoundedEntryReader<'_, ArchiveEntry<'_>>>> {
        let entry = match &mut self.source {
            ArchiveSource::Zip(archive) => match archive.by_name(name) {
                Ok(entry) if entry.is_dir() => return Ok(None),
                Ok(entry) => ArchiveEntry::Zip(entry),
                Err(zip::result::ZipError::FileNotFound) => return Ok(None),
                Err(error) => return Err(error.into()),
            },
            ArchiveSource::Directory(root) => {
                let Some(path) = directory_entry_path(root, name) else {
                    return Ok(None);
                };
                let file = File::open(&path)
                    .with_context(|| format!("cannot open class directory entry {name}"))?;
                let size = file.metadata()?.len();
                ArchiveEntry::File { file, size }
            }
        };
        Ok(Some(BoundedEntryReader::new(entry, &mut self.inflated)))
    }

    /// Opens an entry the index recorded; its absence means the archive changed.
    pub(super) fn indexed_entry(
        &mut self,
        name: &str,
    ) -> Result<BoundedEntryReader<'_, ArchiveEntry<'_>>> {
        self.by_name(name)?
            .with_context(|| format!("indexed entry {name} is no longer present"))
    }
}

/// The bytes of `entry` when they fit into `max_bytes`, else `None`. An entry that declares
/// more is not read at all, and one that grows beyond it while it is read is refused too.
pub(super) fn read_whole_entry(
    entry: &mut BoundedEntryReader<'_, ArchiveEntry<'_>>,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    if entry.size() > max_bytes as u64 {
        return Ok(None);
    }
    let declared_size = usize::try_from(entry.size()).unwrap_or(max_bytes);
    let mut bytes = Vec::with_capacity(declared_size.min(max_bytes));
    entry.read_bounded(max_bytes, &mut bytes)?;
    Ok((bytes.len() <= max_bytes).then_some(bytes))
}

/// A name that is not UTF-8 or holds a literal backslash cannot be written as a requested
/// entry name, so its file is counted instead of listed, like every name that is not
/// [`is_addressable`].
fn directory_entry_names(root: &Path) -> Result<EntryNames> {
    let mut entries = EntryNames::default();
    for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry.context("cannot read class directory")?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .context("class directory entry escaped its root")?;
        match relative.to_str() {
            Some(name) if !name.contains('\\') && is_addressable(name) => {
                entries.names.push(name.to_owned());
            }
            _ => entries.unaddressable += 1,
        }
    }
    entries.names.sort();
    Ok(entries)
}

/// Resolves an entry name inside a class directory without leaving it: every component must
/// be a plain name, and the resolved file must still be a regular file below the root.
pub(crate) fn directory_entry_path(root: &Path, name: &str) -> Option<PathBuf> {
    let relative = Path::new(name);
    if name.is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let canonical = path.canonicalize().ok()?;
    canonical.starts_with(root).then_some(canonical)
}

/// Applies the archive budget to a class directory before its names are collected.
pub(super) fn preflight_directory(
    path: &Path,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut entries = 0usize;
    let walk = WalkDir::new(path).follow_links(false).min_depth(1);
    for (visited, entry) in walk.into_iter().enumerate() {
        if visited.is_multiple_of(ENTRIES_PER_CHECKPOINT) {
            crate::blocking::checkpoint_token(cancel)?;
        }
        let entry = entry.context("cannot read class directory")?;
        if !entry.file_type().is_file() {
            continue;
        }
        entries += 1;
        if entries > budget.jar_entries {
            return Err(budget.jar_entries_limit(path, entries as u64).into());
        }
        let name = entry
            .path()
            .strip_prefix(path)
            .map_or(&[][..], |relative| relative.as_os_str().as_bytes());
        if name.len() > crate::config::MAX_ENTRY_NAME_BYTES {
            return Err(entry_name_limit(path, name.len()).into());
        }
        budget.reserve(path, name)?;
    }
    Ok(())
}

pub(super) struct JarIndex {
    pub(super) classes: Vec<String>,
    pub(super) entries: Vec<String>,
    pub(super) class_entries: BTreeMap<String, String>,
    pub(super) multi_release: bool,
    pub(super) duplicate_entries: usize,
    pub(super) unaddressable_entries: usize,
}

pub(super) fn read_jar_index_from(archive: &mut ClassArchive) -> Result<JarIndex> {
    let EntryNames {
        names: entries,
        duplicates: duplicate_entries,
        unaddressable: unaddressable_entries,
    } = archive.entry_names()?;
    let multi_release = read_multi_release_flag(archive, &entries)?;
    let class_entries = effective_class_entries(&entries, multi_release);
    let classes = class_entries
        .keys()
        .filter_map(|logical| class_name_from_entry(logical))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(JarIndex {
        classes,
        entries,
        class_entries,
        multi_release,
        duplicate_entries,
        unaddressable_entries,
    })
}

/// Only a resource limit is an error: an unreadable manifest declares nothing.
fn read_multi_release_flag(archive: &mut ClassArchive, entries: &[String]) -> Result<bool> {
    let Some(manifest_path) = entries
        .iter()
        .find(|entry| entry.eq_ignore_ascii_case("META-INF/MANIFEST.MF"))
    else {
        return Ok(false);
    };
    let Ok(Some(mut entry)) = archive.by_name(manifest_path) else {
        return Ok(false);
    };
    let limit = usize::try_from(MAX_MANIFEST_BYTES).unwrap_or(usize::MAX);
    let mut bytes = Vec::new();
    match entry.read_bounded(limit, &mut bytes) {
        Ok(()) => {}
        Err(error) if error.is::<ArchiveLimit>() => return Err(error),
        Err(_) => return Ok(false),
    }
    bytes.truncate(limit);
    Ok(manifest_declares_multi_release(&String::from_utf8_lossy(
        &bytes,
    )))
}

/// Logical class name of an effective (already version-resolved) entry path.
pub(super) fn class_name_from_entry(entry: &str) -> Option<String> {
    let class = entry.strip_suffix(".class")?;
    if class == "module-info" || class.ends_with("/module-info") || class.ends_with("package-info")
    {
        return None;
    }
    Some(class.replace('/', "."))
}

/// Selects the one effective classfile entry per logical class path.
///
/// Every classfile-based tool shares this rule. Base entries are always
/// candidates. When the manifest declares `Multi-Release: true`, entries under
/// `META-INF/versions/<N>/` with `N >= 9` also compete and the highest `N` wins;
/// the server does not target a specific Java runtime. Without the flag every
/// versioned entry is ignored, as the JVM does, so a class that exists only under
/// `META-INF/versions/` is not indexed. Entries whose version directory is not a
/// canonical decimal number (digits only, no sign or leading zero) or is `< 9`
/// are never selected, because the JVM never looks them up.
pub(super) fn effective_class_entries(
    entries: &[String],
    multi_release: bool,
) -> BTreeMap<String, String> {
    let mut selected = BTreeMap::<String, (u32, String)>::new();
    for entry in entries.iter().filter(|entry| entry.ends_with(".class")) {
        let (version, logical) = if let Some(rest) = entry.strip_prefix(VERSIONED_ENTRY_PREFIX) {
            if !multi_release {
                continue;
            }
            let Some((version, logical)) = rest.split_once('/') else {
                continue;
            };
            if version.is_empty()
                || version.starts_with('0')
                || !version.bytes().all(|byte| byte.is_ascii_digit())
            {
                continue;
            }
            let Ok(version) = version.parse::<u32>() else {
                continue;
            };
            if version < MIN_MULTI_RELEASE_VERSION {
                continue;
            }
            (version, logical)
        } else {
            (0, entry.as_str())
        };
        let candidate = selected
            .entry(logical.to_owned())
            .or_insert_with(|| (version, entry.clone()));
        if version > candidate.0 {
            *candidate = (version, entry.clone());
        }
    }
    selected
        .into_iter()
        .map(|(logical, (_, entry))| (logical, entry))
        .collect()
}

fn manifest_lines(manifest: &str) -> impl Iterator<Item = &str> {
    let mut rest = manifest;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let Some(end) = rest.find(['\r', '\n']) else {
            return Some(std::mem::take(&mut rest));
        };
        let line = &rest[..end];
        let separator = if rest[end..].starts_with("\r\n") {
            2
        } else {
            1
        };
        rest = &rest[end + separator..];
        Some(line)
    })
}

pub(super) const VERSIONED_ENTRY_PREFIX: &str = "META-INF/versions/";

const MIN_MULTI_RELEASE_VERSION: u32 = 9;

const MAX_MANIFEST_BYTES: u64 = 1_048_576;

/// Reads the main manifest section; lines end with CRLF, LF, or a CR not followed
/// by LF, matching the JAR specification and the JDK manifest parser.
pub(super) fn manifest_declares_multi_release(manifest: &str) -> bool {
    let mut unfolded = Vec::<String>::new();
    for line in manifest_lines(manifest) {
        if line.is_empty() {
            break;
        }
        match (line.strip_prefix(' '), unfolded.last_mut()) {
            (Some(continuation), Some(previous)) => previous.push_str(continuation),
            _ => unfolded.push(line.to_owned()),
        }
    }
    unfolded.iter().any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("Multi-Release")
                && value.trim().eq_ignore_ascii_case("true")
        })
    })
}
