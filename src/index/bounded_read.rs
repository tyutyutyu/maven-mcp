//! Resource limit violations of archive processing, and the counting reader that bounds what
//! an archive entry read may inflate, whatever sizes the archive declares.

use std::{
    io::{self, Read},
    path::Path,
};

use anyhow::Result;

/// The message with which the `zip` crate stops an entry that inflates past its declared
/// size. The crate version is pinned, and a unit test fails when the text changes.
const ZIP_DECLARED_SIZE_EXCEEDED: &str = "File is larger than its declared uncompressed size";

#[derive(Debug)]
pub(super) enum ArchiveLimit {
    /// A limit that is checked before any entry is read.
    Preflight(&'static str),
    /// Reading an entry of the archive with the file name `archive` went past `limit`.
    Read {
        limit: &'static str,
        archive: String,
    },
}

impl std::fmt::Display for ArchiveLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Preflight(limit) => write!(f, "archive/index resource limit exceeded: {limit}"),
            Self::Read { limit, archive } => {
                write!(
                    f,
                    "archive/index resource limit exceeded: {limit} in {archive}"
                )
            }
        }
    }
}

impl std::error::Error for ArchiveLimit {}

/// The bytes that the entry reads of one archive may still inflate, within what is left of
/// the total of its index build or API comparison.
#[derive(Debug)]
pub(super) struct InflateBudget {
    archive: String,
    jar_limit: u64,
    jar_remaining: u64,
    total_remaining: u64,
}

impl InflateBudget {
    pub(super) fn new(path: &Path, jar_limit: u64, total_remaining: u64) -> Self {
        Self {
            archive: super::file_label(path).into_owned(),
            jar_limit,
            jar_remaining: jar_limit,
            total_remaining,
        }
    }

    /// The budget of an archive that is read on request, outside an index build.
    pub(super) fn of_archive(path: &Path) -> Self {
        let jar_limit = crate::config::max_jar_inflated_bytes();
        Self::new(path, jar_limit, u64::MAX)
    }

    /// The bytes read from this archive so far.
    pub(super) fn inflated(&self) -> u64 {
        self.jar_limit - self.jar_remaining
    }

    fn exceeded(&self, limit: &'static str) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            ArchiveLimit::Read {
                limit,
                archive: self.archive.clone(),
            },
        )
    }

    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        let Some(jar_remaining) = self.jar_remaining.checked_sub(bytes) else {
            return Err(self.exceeded("MAX_JAR_INFLATED_BYTES"));
        };
        let Some(total_remaining) = self.total_remaining.checked_sub(bytes) else {
            return Err(self.exceeded("MAX_INDEX_INFLATED_BYTES"));
        };
        self.jar_remaining = jar_remaining;
        self.total_remaining = total_remaining;
        Ok(())
    }
}

/// An archive entry whose reads are counted against the budget of its archive.
pub(super) struct BoundedEntryReader<'a, R> {
    entry: R,
    budget: &'a mut InflateBudget,
}

impl<'a, R: Read> BoundedEntryReader<'a, R> {
    pub(super) fn new(entry: R, budget: &'a mut InflateBudget) -> Self {
        Self { entry, budget }
    }

    /// The wrapped entry, for its metadata; reading it needs the counting [`Read`] below.
    pub(super) fn entry(&self) -> &R {
        &self.entry
    }

    /// Appends at most `limit + 1` bytes of the entry to `bytes`; the byte beyond `limit`
    /// tells the caller that the entry is larger.
    pub(super) fn read_bounded(&mut self, limit: usize, bytes: &mut Vec<u8>) -> Result<()> {
        let limit = u64::try_from(limit).unwrap_or(u64::MAX);
        self.by_ref()
            .take(limit.saturating_add(1))
            .read_to_end(bytes)
            .map_err(|error| match error.downcast::<ArchiveLimit>() {
                Ok(limit) => anyhow::Error::from(limit),
                Err(error) => error.into(),
            })?;
        Ok(())
    }
}

impl<R: Read> Read for BoundedEntryReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // One byte beyond the budget is enough to prove that the entry exceeds it.
        let allowed = self
            .budget
            .jar_remaining
            .min(self.budget.total_remaining)
            .saturating_add(1);
        let length = usize::try_from(allowed)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.entry.read(&mut buffer[..length]).map_err(|error| {
            if error.to_string() == ZIP_DECLARED_SIZE_EXCEEDED {
                self.budget.exceeded("declared uncompressed entry size")
            } else {
                error
            }
        })?;
        self.budget.charge(read as u64)?;
        Ok(read)
    }
}
