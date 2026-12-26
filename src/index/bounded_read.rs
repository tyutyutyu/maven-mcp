//! Resource limit violations of archive processing, and the counting reader that bounds what
//! an archive entry read may inflate, whatever sizes the archive declares. A total that threads
//! share can be overshot by the reads they have in progress; exceeding it still fails.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::Result;

/// The message with which the `zip` crate stops an entry that inflates past its declared
/// size. The crate version is pinned, and a unit test fails when the text changes.
const ZIP_DECLARED_SIZE_EXCEEDED: &str = "File is larger than its declared uncompressed size";

/// An archive that exceeds a resource limit. It names the archive by its file name only, so
/// the message can be returned to the caller.
#[derive(Debug)]
pub(crate) struct ArchiveLimit {
    archive_file_name: String,
    excess: Excess,
}

#[derive(Debug)]
enum Excess {
    /// The limit of an environment variable or of a fixed bound. `observed` is the value
    /// that went past `maximum`; where counting or reading stops there, the archive can
    /// hold more.
    Bound {
        limit_variable: &'static str,
        observed: u64,
        maximum: u64,
    },
    /// An entry inflated past the size its archive declares.
    DeclaredSize,
}

impl ArchiveLimit {
    pub(super) fn new(
        path: &Path,
        limit_variable: &'static str,
        observed: u64,
        maximum: u64,
    ) -> Self {
        Self {
            archive_file_name: super::file_label(path).into_owned(),
            excess: Excess::Bound {
                limit_variable,
                observed,
                maximum,
            },
        }
    }
}

impl std::fmt::Display for ArchiveLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let archive = &self.archive_file_name;
        match self.excess {
            Excess::Bound {
                limit_variable,
                observed,
                maximum,
            } => {
                // The `MAX_INDEX_*` limits bound a total, not the named archive alone.
                let scope = if limit_variable.starts_with("MAX_INDEX_") {
                    ", counted over all archives"
                } else {
                    ""
                };
                write!(
                    f,
                    "archive `{archive}` exceeds `{limit_variable}` ({observed} > {maximum}{scope})"
                )
            }
            Excess::DeclaredSize => write!(
                f,
                "archive `{archive}` exceeds its declared uncompressed entry size"
            ),
        }
    }
}

impl std::error::Error for ArchiveLimit {}

/// Takes `amount` from a limit that threads share; `false`, taking nothing, when less is left.
/// (`AtomicU64::try_update` is newer than the MSRV.)
pub(super) fn take(remaining: &AtomicU64, amount: u64) -> bool {
    let mut left = remaining.load(Ordering::Relaxed);
    while let Some(rest) = left.checked_sub(amount) {
        match remaining.compare_exchange_weak(left, rest, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(current) => left = current,
        }
    }
    false
}

/// What a shared limit of `maximum` would be used up to by `amount` more than it has given out.
pub(super) fn total_with(maximum: u64, remaining: &AtomicU64, amount: u64) -> u64 {
    maximum
        .saturating_sub(remaining.load(Ordering::Relaxed))
        .saturating_add(amount)
}

/// The bytes that the entry reads of one archive may still inflate, within what is left of
/// the total of its index build or API comparison. The archives of one build share that
/// total, also across threads.
#[derive(Debug)]
pub(super) struct InflateBudget {
    path: PathBuf,
    jar_limit: u64,
    jar_remaining: u64,
    total_limit: u64,
    total_remaining: Arc<AtomicU64>,
}

impl InflateBudget {
    /// `total_remaining` is what is left of `total_limit`.
    pub(super) fn new(
        path: &Path,
        jar_limit: u64,
        total_limit: u64,
        total_remaining: Arc<AtomicU64>,
    ) -> Self {
        Self {
            path: path.to_owned(),
            jar_limit,
            jar_remaining: jar_limit,
            total_limit,
            total_remaining,
        }
    }

    /// The budget of an archive that is read on request, outside an index build.
    pub(super) fn of_archive(path: &Path) -> Self {
        Self::within_jar(path, crate::config::max_jar_inflated_bytes())
    }

    /// A budget with a per-archive limit only.
    pub(super) fn within_jar(path: &Path, jar_limit: u64) -> Self {
        Self::new(
            path,
            jar_limit,
            u64::MAX,
            Arc::new(AtomicU64::new(u64::MAX)),
        )
    }

    /// The bytes read from this archive so far.
    pub(super) fn inflated(&self) -> u64 {
        self.jar_limit - self.jar_remaining
    }

    fn error(limit: ArchiveLimit) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, limit)
    }

    fn declared_size_exceeded(&self) -> io::Error {
        Self::error(ArchiveLimit {
            archive_file_name: super::file_label(&self.path).into_owned(),
            excess: Excess::DeclaredSize,
        })
    }

    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        let Some(jar_remaining) = self.jar_remaining.checked_sub(bytes) else {
            return Err(Self::error(ArchiveLimit::new(
                &self.path,
                "MAX_JAR_INFLATED_BYTES",
                self.inflated().saturating_add(bytes),
                self.jar_limit,
            )));
        };
        if !take(&self.total_remaining, bytes) {
            return Err(Self::error(ArchiveLimit::new(
                &self.path,
                "MAX_INDEX_INFLATED_BYTES",
                total_with(self.total_limit, &self.total_remaining, bytes),
                self.total_limit,
            )));
        }
        self.jar_remaining = jar_remaining;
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
        // One byte beyond the budget is enough to prove that the entry exceeds it. Threads that
        // share the total can all see the same remainder before any of them charges its read,
        // so together they can overshoot it by at most one read in progress each; every read
        // that does not fit fails.
        let allowed = self
            .budget
            .jar_remaining
            .min(self.budget.total_remaining.load(Ordering::Relaxed))
            .saturating_add(1);
        let length = usize::try_from(allowed)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.entry.read(&mut buffer[..length]).map_err(|error| {
            if error.to_string() == ZIP_DECLARED_SIZE_EXCEEDED {
                self.budget.declared_size_exceeded()
            } else {
                error
            }
        })?;
        self.budget.charge(read as u64)?;
        Ok(read)
    }
}
