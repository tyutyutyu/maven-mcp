//! Entry points of the fuzz targets in `fuzz/`, built only with the `fuzzing` feature. They run
//! the archive and classfile parsers on input held in memory, in the order of an index build.
//! An error is an expected outcome; only a panic, a crash or a hang is a finding.

use std::{
    borrow::Cow,
    fs::File,
    io::{Cursor, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::Once,
};

use nix::sys::memfd::{MFdFlags, memfd_create};
use tokio_util::sync::CancellationToken;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::{
    ArchiveBudget, ArchiveLimits, ArtifactKey, ClassArchive, JarIndex, UnlimitedMemory,
    memory::Claim,
};

/// The largest class file or descriptor that is read, the default of `MAX_SOURCE_BYTES`.
const MAX_ENTRY_BYTES: usize = 1 << 20;
const CLASS_MAGIC: &[u8] = &[0xca, 0xfe, 0xba, 0xbe];

/// Limits far below the defaults, so that an input that inflates to a lot fails quickly
/// instead of running the fuzzer out of memory.
fn budget() -> ArchiveBudget {
    ArchiveLimits {
        entries: 1_024,
        names: 1 << 20,
        jar_entries: 1_024,
        inflated: 16 << 20,
        jar_inflated: 16 << 20,
    }
    .budget()
}

/// The fuzzed bytes as an anonymous memory file, so that no iteration writes to disk.
struct Input {
    /// Keeps `path` valid.
    _file: File,
    path: PathBuf,
}

impl Input {
    fn new(bytes: &[u8]) -> Self {
        let descriptor = memfd_create(c"maven-mcp-fuzz", MFdFlags::MFD_CLOEXEC)
            .expect("cannot create a memory file");
        let mut file = File::from(descriptor);
        file.write_all(bytes).expect("cannot fill the memory file");
        let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        Self { _file: file, path }
    }
}

/// A class file is wrapped into a JAR with a valid CRC, so that mutations reach the classfile
/// parser; every other input is taken as the JAR itself.
fn jar_of(bytes: &[u8]) -> Cow<'_, [u8]> {
    if !bytes.starts_with(CLASS_MAGIC) {
        return Cow::Borrowed(bytes);
    }
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer
        .start_file("Fuzzed.class", options)
        .and_then(|()| Ok(writer.write_all(bytes)?))
        .expect("cannot write a JAR into memory");
    let jar = writer.finish().expect("cannot finish a JAR in memory");
    Cow::Owned(jar.into_inner())
}

/// libFuzzer aborts in the panic hook, before [`super::parse_class`] can catch a panic of the
/// classfile parser. This hook lets exactly those unwind; every other panic still aborts.
fn let_parser_panics_unwind() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let abort = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let in_parser = info
                .location()
                .is_some_and(|location| location.file().contains("cafebabe"));
            if !in_parser {
                abort(info);
            }
        }));
    });
}

/// The preflight and the entry index of the JAR at `path`.
fn open(
    path: &Path,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
) -> Option<(ClassArchive, JarIndex)> {
    let file = super::preflight_archive(path, budget, cancel).ok()?;
    let mut archive = ClassArchive::open_zip(path, file).ok()?;
    archive.limit_to(path, budget);
    let index = super::read_jar_index_from(&mut archive).ok()?;
    Some((archive, index))
}

pub fn preflight_archive(bytes: &[u8]) {
    let input = Input::new(bytes);
    let _ = super::preflight_archive(&input.path, &mut budget(), &CancellationToken::new());
}

pub fn read_jar_index(bytes: &[u8]) {
    let input = Input::new(bytes);
    let _ = open(&input.path, &mut budget(), &CancellationToken::new());
}

/// `bytes` is a JAR or one class file.
pub fn collect_jar_facts(bytes: &[u8]) {
    let_parser_panics_unwind();
    let input = Input::new(&jar_of(bytes));
    let cancel = CancellationToken::new();
    let Some((mut archive, index)) = open(&input.path, &mut budget(), &cancel) else {
        return;
    };
    let Ok(mut claim) = Claim::new(&UnlimitedMemory, 0) else {
        return;
    };
    let _ = super::collect_jar_facts(
        &mut archive,
        &index.entries,
        &index.class_entries,
        MAX_ENTRY_BYTES,
        &cancel,
        &mut claim,
    );
}

/// `bytes` is a JAR or one class file. Describes its classes as an API comparison does, which
/// reads each one like `describe_class` and stops at the first that it cannot describe.
pub fn describe_class(bytes: &[u8]) {
    let_parser_panics_unwind();
    let input = Input::new(&jar_of(bytes));
    let key = ArtifactKey {
        group_id: "fuzz".to_owned(),
        artifact_id: "fuzz".to_owned(),
        version: "1".to_owned(),
    };
    let _ = super::public_class_api(
        Path::new("/"),
        &input.path,
        key,
        &mut budget(),
        MAX_ENTRY_BYTES,
    );
}
