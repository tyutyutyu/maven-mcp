//! The one read of a JAR's central directory: the preflight loads it, bounds what a ZIP
//! reader may allocate for it, and hands the loaded bytes to that reader.

#[cfg(test)]
use std::path::PathBuf;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
    path::Path,
};

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;

use super::{ArchiveBudget, bounded_read::ArchiveLimit};

pub(super) const MAX_CENTRAL_DIRECTORY_BYTES: u64 = 67_108_864;

/// The end of the file that is searched for the end of central directory record: the window
/// of the pinned `zip` reader on 64-bit targets, so both tolerate the same trailing data.
pub(super) const TAIL_BYTES: u64 = 65_572;

/// The fixed part of one central directory header.
pub(super) const CENTRAL_HEADER_BYTES: u64 = 46;

/// Entries a preflight walks between two cancellation checkpoints.
pub(super) const ENTRIES_PER_CHECKPOINT: usize = 1_024;

/// A part of the file that is held in memory.
#[derive(Debug)]
struct Segment {
    start: u64,
    bytes: Vec<u8>,
}

impl Segment {
    fn end(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }
}

/// An archive file that serves the parts the preflight loaded from memory, so that a ZIP
/// reader parses the central directory without reading it from the file a second time.
#[derive(Debug)]
pub(super) struct ArchiveFile {
    file: File,
    length: u64,
    position: u64,
    /// Disjoint parts in offset order.
    loaded: Vec<Segment>,
    preflighted: Option<CheckedDirectory>,
    #[cfg(test)]
    path: PathBuf,
}

/// The central directory that the preflight bounded.
#[derive(Debug, Clone, Copy)]
pub(super) struct CheckedDirectory {
    /// Its offset in the file.
    pub(super) start: u64,
    /// All its entries.
    pub(super) entries: usize,
    /// The entries that are not directories.
    pub(super) files: usize,
}

impl ArchiveFile {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let length = file.metadata()?.len();
        Ok(Self {
            file,
            length,
            position: 0,
            loaded: Vec::new(),
            preflighted: None,
            #[cfg(test)]
            path: path.to_owned(),
        })
    }

    /// What the preflight checked; `None` for a file opened without it.
    pub(super) fn preflighted(&self) -> Option<CheckedDirectory> {
        self.preflighted
    }

    /// Reads `start..end`, which must not overlap a loaded part, and keeps it.
    fn load(&mut self, start: u64, end: u64) -> io::Result<()> {
        let length = usize::try_from(end - start).map_err(io::Error::other)?;
        let mut bytes = vec![0; length];
        self.file.read_exact_at(&mut bytes, start)?;
        self.note_file_read(start, length);
        let position = self.loaded.partition_point(|segment| segment.start < start);
        self.loaded.insert(position, Segment { start, bytes });
        Ok(())
    }

    /// Tells the unit tests which bytes came from the file.
    fn note_file_read(&self, start: u64, length: usize) {
        #[cfg(test)]
        super::probe::emit(
            &self.path,
            super::probe::Event::FileRead {
                start,
                end: start + length as u64,
            },
        );
        #[cfg(not(test))]
        let _ = (start, length);
    }
}

impl Read for ArchiveFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let position = self.position;
        let next = self.loaded.iter().find(|segment| position < segment.end());
        let read = match next {
            Some(segment) if segment.start <= position => {
                // The offset is below the length of the segment, which is a `usize`.
                let available = &segment.bytes[(position - segment.start) as usize..];
                let length = available.len().min(buffer.len());
                buffer[..length].copy_from_slice(&available[..length]);
                length
            }
            next => {
                // Stop before a loaded part, so none of its bytes is read from the file again.
                let gap = next.map_or(u64::MAX, |segment| segment.start - position);
                let length = usize::try_from(gap).map_or(buffer.len(), |gap| gap.min(buffer.len()));
                let read = self.file.read_at(&mut buffer[..length], position)?;
                self.note_file_read(position, read);
                read
            }
        };
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for ArchiveFile {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        self.position = position.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative or overflowing position",
            )
        })?;
        Ok(self.position)
    }
}

fn central_directory_limit(path: &Path, bytes: u64) -> ArchiveLimit {
    ArchiveLimit::new(
        path,
        "MAX_CENTRAL_DIRECTORY_BYTES",
        bytes,
        MAX_CENTRAL_DIRECTORY_BYTES,
    )
}

pub(super) fn entry_name_limit(path: &Path, name_bytes: usize) -> ArchiveLimit {
    ArchiveLimit::new(
        path,
        "MAX_ENTRY_NAME_BYTES",
        name_bytes as u64,
        crate::config::MAX_ENTRY_NAME_BYTES as u64,
    )
}

/// Applies the archive budget to a JAR before a ZIP reader allocates its metadata. Only a
/// 64 KiB tail and the central directory, at most [`MAX_CENTRAL_DIRECTORY_BYTES`], are
/// loaded. Actual headers are counted too: a forged EOCD count cannot bypass the budget.
pub(super) fn preflight_archive(
    path: &Path,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
) -> Result<ArchiveFile> {
    let mut file = ArchiveFile::open(path)?;
    let DeclaredDirectory {
        count,
        size,
        end,
        tail_start,
    } = read_end_records(&mut file, path)?;
    if count > budget.jar_entries as u64 {
        return Err(budget.jar_entries_limit(path, count).into());
    }
    if count > budget.remaining_entries() {
        return Err(budget.index_entries_limit(path, count).into());
    }
    if size > MAX_CENTRAL_DIRECTORY_BYTES {
        return Err(central_directory_limit(path, size).into());
    }
    let start = end
        .checked_sub(size)
        .context("invalid central directory size")?;
    // The tail already holds the rest of the directory, often all of it.
    if start < tail_start {
        file.load(start, end.min(tail_start))?;
    }
    file.seek(SeekFrom::Start(start))?;
    let (entries, files) = count_central_entries(&mut file, path, size, budget, cancel)?;
    if entries as u64 != count {
        bail!("central directory entry count mismatch");
    }
    file.preflighted = Some(CheckedDirectory {
        start,
        entries,
        files,
    });
    Ok(file)
}

/// What the end records declare of the central directory.
struct DeclaredDirectory {
    /// Entries.
    count: u64,
    /// Bytes.
    size: u64,
    /// The position behind the directory.
    end: u64,
    /// The position from which the tail of the file is loaded.
    tail_start: u64,
}

/// Loads the tail of the file and reads its end of central directory record, the ZIP64 one
/// when the classic fields overflow.
fn read_end_records(file: &mut ArchiveFile, path: &Path) -> Result<DeclaredDirectory> {
    let length = file.length;
    let tail_start = length - length.min(TAIL_BYTES);
    file.load(tail_start, length)?;
    let tail = &file.loaded[0].bytes;
    let end = find_end_record(tail).context("ZIP end of central directory missing")?;
    let u16_at = |i| u16::from_le_bytes([tail[i], tail[i + 1]]);
    let u32_at = |i| u32::from_le_bytes([tail[i], tail[i + 1], tail[i + 2], tail[i + 3]]);
    if u16_at(end + 4) != 0 || u16_at(end + 6) != 0 {
        bail!("multi-disk ZIP is unsupported");
    }
    let mut count = u64::from(u16_at(end + 10));
    let mut size = u64::from(u32_at(end + 12));
    let offset = u32_at(end + 16);
    let mut central_end = tail_start + end as u64;
    if count == 65_535 || size == u64::from(u32::MAX) || offset == u32::MAX {
        let locator_pos = central_end
            .checked_sub(20)
            .context("ZIP64 locator missing")?;
        file.seek(SeekFrom::Start(locator_pos))?;
        let mut locator = [0; 20];
        file.read_exact(&mut locator)?;
        if locator[..4] != [0x50, 0x4b, 0x06, 0x07] {
            bail!("invalid ZIP64 locator");
        }
        let zip64_offset = u64::from_le_bytes(locator[8..16].try_into()?);
        file.seek(SeekFrom::Start(zip64_offset))?;
        let mut header = [0; 56];
        file.read_exact(&mut header)?;
        if header[..4] != [0x50, 0x4b, 0x06, 0x06] {
            bail!("invalid ZIP64 end record");
        }
        let record_bytes = u64::from_le_bytes(header[4..12].try_into()?);
        if record_bytes > MAX_CENTRAL_DIRECTORY_BYTES {
            return Err(central_directory_limit(path, record_bytes).into());
        }
        count = u64::from_le_bytes(header[32..40].try_into()?);
        size = u64::from_le_bytes(header[40..48].try_into()?);
        central_end = zip64_offset;
    }
    Ok(DeclaredDirectory {
        count,
        size,
        end: central_end,
        tail_start,
    })
}

/// Walks the `size` bytes of central headers from the current position and charges each entry;
/// returns how many entries and, of those, how many files there are.
fn count_central_entries(
    file: &mut ArchiveFile,
    path: &Path,
    size: u64,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
) -> Result<(usize, usize)> {
    let (mut consumed, mut entries, mut files) = (0u64, 0usize, 0usize);
    let mut name = Vec::new();
    while consumed < size {
        if entries.is_multiple_of(ENTRIES_PER_CHECKPOINT) {
            crate::blocking::checkpoint_token(cancel)?;
        }
        if size - consumed < CENTRAL_HEADER_BYTES {
            bail!("truncated central directory");
        }
        let mut header = [0; 46];
        file.read_exact(&mut header)?;
        if header[..4] != [0x50, 0x4b, 0x01, 0x02] {
            bail!("invalid central directory entry");
        }
        entries += 1;
        if entries > budget.jar_entries {
            return Err(budget.jar_entries_limit(path, entries as u64).into());
        }
        let field = |i| usize::from(u16::from_le_bytes([header[i], header[i + 1]]));
        let names = field(28);
        if names > crate::config::MAX_ENTRY_NAME_BYTES {
            return Err(entry_name_limit(path, names).into());
        }
        name.resize(names, 0);
        file.read_exact(&mut name)?;
        budget.reserve(path, &name)?;
        files += usize::from(!matches!(name.last(), Some(b'/' | b'\\')));
        let variable_bytes = names + field(30) + field(32);
        consumed += CENTRAL_HEADER_BYTES + variable_bytes as u64;
        if consumed > size {
            bail!("central entry exceeds directory size");
        }
        file.seek(SeekFrom::Current((variable_bytes - names) as i64))?;
    }
    Ok((entries, files))
}

/// The position of the end of central directory record in `tail`, the end of the file: the
/// last one whose comment ends the file, else the last one followed by other data, which a
/// ZIP reader tolerates.
fn find_end_record(tail: &[u8]) -> Option<usize> {
    let records = || {
        (0..tail.len().saturating_sub(21))
            .rev()
            .filter(|&i| tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
    };
    let comment_end =
        |i: usize| i + 22 + usize::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]]));
    records()
        .find(|&i| comment_end(i) == tail.len())
        .or_else(|| records().find(|&i| comment_end(i) < tail.len()))
}
