//! The entry names of a JAR: how each one is spelled and which entry it stands for.
//!
//! Names are spelled with `/`, and a name that is not UTF-8 is decoded as CP437, as the `zip`
//! crate does. Every listed name can be read again. Of entries with equal raw names the ZIP
//! reader keeps the last one, like the JDK; of entries that only share the listed spelling,
//! the one whose raw name already is that spelling wins, otherwise the last one. A name that
//! no request could address is not listed, see [`is_addressable`].

use std::{borrow::Cow, collections::HashMap};

use anyhow::{Context, Result, bail};
use zip::{ZipArchive, read::ZipFile, result::ZipResult};

use super::{VERSIONED_ENTRY_PREFIX, archive_scan::ArchiveFile};

/// The listed names of an archive and what was left out of them.
#[derive(Debug, Default)]
pub(super) struct EntryNames {
    /// Sorted, without duplicates.
    pub(super) names: Vec<String>,
    /// File entries that another entry of the same listed name replaces.
    pub(super) duplicates: usize,
    /// File entries without a name that a request could address.
    pub(super) unaddressable: usize,
}

/// A ZIP reader whose entries are looked up by their listed names.
pub(super) struct NamedArchive {
    archive: ZipArchive<ArchiveFile>,
    /// The entries whose listed name differs from their raw name.
    aliases: HashMap<String, usize>,
    /// The file entries of the central directory, duplicates included, when the preflight
    /// counted them.
    preflighted_files: Option<usize>,
}

impl NamedArchive {
    pub(super) fn open(file: ArchiveFile) -> Result<Self> {
        let preflighted = file.preflighted();
        let archive = ZipArchive::new(file)?;
        // The reader falls back to an earlier end record when it rejects the last one, and
        // the directory of that record is not the one the preflight bounded.
        if let Some(directory) = preflighted
            && (archive.central_directory_start() != directory.start
                || archive.len() > directory.entries)
        {
            bail!("the ZIP reader selected a central directory that the preflight did not check");
        }
        let respelled = archive
            .file_names_raw()
            .enumerate()
            .filter(|(_, raw)| raw.contains(&b'\\') || std::str::from_utf8(raw).is_err())
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let mut aliases = HashMap::new();
        for index in respelled {
            if let Some(name) = archive.name_for_index(index) {
                aliases.insert(listed_name(name?), index);
            }
        }
        Ok(Self {
            archive,
            aliases,
            preflighted_files: preflighted.map(|directory| directory.files),
        })
    }

    /// The listed name of every file entry, in central directory order.
    pub(super) fn file_names(&self) -> impl Iterator<Item = ZipResult<String>> {
        self.archive
            .file_names()
            .filter(|name| {
                name.as_ref()
                    .map_or(true, |name| !name.ends_with(['/', '\\']))
            })
            .map(|name| name.map(listed_name))
    }

    pub(super) fn entry_names(&self) -> Result<EntryNames> {
        let mut names = self
            .file_names()
            .collect::<ZipResult<Vec<_>>>()
            .context("cannot decode JAR entry name")?;
        let entries = names.len();
        names.retain(|name| is_addressable(name));
        let unaddressable = entries - names.len();
        names.sort();
        names.dedup();
        let entries = self.preflighted_files.unwrap_or(entries);
        Ok(EntryNames {
            duplicates: entries.saturating_sub(names.len() + unaddressable),
            unaddressable,
            names,
        })
    }

    /// The entry that the listed `name` stands for.
    pub(super) fn by_name(&mut self, name: &str) -> ZipResult<ZipFile<'_, ArchiveFile>> {
        let index = self
            .archive
            .index_for_name_raw(name.as_bytes())
            .or_else(|| self.aliases.get(name).copied());
        match index {
            Some(index) => self.archive.by_index(index),
            None => Err(zip::result::ZipError::FileNotFound),
        }
    }
}

/// Whether a request can name the entry and, for a class file, its class. Requests are
/// trimmed, so neither a name of only white space nor a class name with white space at
/// either end can be asked for.
pub(super) fn is_addressable(name: &str) -> bool {
    !name.trim().is_empty()
        && name.strip_suffix(".class").is_none_or(|path| {
            let logical = path
                .strip_prefix(VERSIONED_ENTRY_PREFIX)
                .and_then(|versioned| versioned.split_once('/'))
                .map_or(path, |(_, logical)| logical);
            logical == logical.trim()
        })
}

fn listed_name(name: Cow<'_, str>) -> String {
    name.replace('\\', "/")
}
