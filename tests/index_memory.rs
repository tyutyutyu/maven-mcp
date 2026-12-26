//! Calibrates the memory figures of the project index against a measured allocation.
//!
//! The whole test binary counts its live heap blocks, so it holds this one test only: another
//! test running beside it would be measured too.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs::File,
    io::Write,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::Result;
use maven_mcp::index::{
    BuildMemory, BuildResources, MavenIndex, MemoryBudgetExceeded, ReactorLayout,
};
use tempfile::TempDir;
use zip::{ZipWriter, write::SimpleFileOptions};

/// `estimated_bytes` may differ from the measured allocation by this share of it.
const ESTIMATE_TOLERANCE: f64 = 0.10;
/// A build may keep claiming this share more than the measured allocation: a claim counts the
/// lookup table entries that artifacts share once per artifact.
const CLAIM_EXCESS: f64 = 0.25;

const JARS: usize = 3;
const CLASSES_PER_JAR: usize = 1_000;
const REFERENCES_PER_CLASS: usize = 12;

static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

/// The system allocator, counting the heap blocks that glibc takes for the live allocations:
/// an 8-byte header, rounded up to 16 bytes, at least 32.
struct CountingAllocator;

fn block(size: usize) -> u64 {
    (size + 8).next_multiple_of(16).max(32) as u64
}

// SAFETY: every call is forwarded to the system allocator unchanged; only a counter is kept.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE_BYTES.fetch_add(block(layout.size()), Ordering::Relaxed);
        // SAFETY: the caller's contract is that of `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(block(layout.size()), Ordering::Relaxed);
        // SAFETY: `pointer` came from `System` with this layout.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE_BYTES.fetch_add(block(new_size), Ordering::Relaxed);
        LIVE_BYTES.fetch_sub(block(layout.size()), Ordering::Relaxed);
        // SAFETY: `pointer` came from `System` with this layout.
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// A budget without a limit that remembers what a build holds.
#[derive(Default)]
struct Claimed(AtomicU64);

impl BuildMemory for Claimed {
    fn grow(&self, bytes: u64) -> Result<(), MemoryBudgetExceeded> {
        self.0.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }

    fn shrink(&self, bytes: u64) {
        self.0.fetch_sub(bytes, Ordering::Relaxed);
    }
}

fn push_u16(bytes: &mut Vec<u8>, value: usize) {
    bytes.extend_from_slice(&u16::try_from(value).unwrap().to_be_bytes());
}

fn push_utf8(bytes: &mut Vec<u8>, value: &str) {
    bytes.push(1);
    push_u16(bytes, value.len());
    bytes.extend_from_slice(value.as_bytes());
}

fn push_class(bytes: &mut Vec<u8>, name_index: usize) {
    bytes.push(7);
    push_u16(bytes, name_index);
}

/// A public class with a super class, an interface, a `SourceFile` attribute and method
/// references into other classes of the fixture.
fn class_file(number: usize) -> (String, Vec<u8>) {
    let name = |number: usize| format!("org/calibration/module/Generated{number:05}");
    let own = name(number);
    let mut pool = Vec::new();
    // #1 to #6: this class, its super class and its interface.
    for (index, class) in [
        own.as_str(),
        "org/calibration/module/AbstractGenerated",
        "java/io/Serializable",
    ]
    .iter()
    .enumerate()
    {
        push_utf8(&mut pool, class);
        push_class(&mut pool, 1 + 2 * index);
    }
    // #7 to #9.
    push_utf8(&mut pool, "SourceFile");
    push_utf8(&mut pool, &format!("Generated{number:05}.java"));
    push_utf8(&mut pool, "(Ljava/lang/String;)Ljava/lang/String;");
    let mut next = 10;
    for reference in 0..REFERENCES_PER_CLASS {
        push_utf8(&mut pool, &name((number + reference + 1) % CLASSES_PER_JAR));
        push_class(&mut pool, next);
        push_utf8(&mut pool, &format!("operation{reference}"));
        // NameAndType and Methodref.
        pool.push(12);
        push_u16(&mut pool, next + 2);
        push_u16(&mut pool, 9);
        pool.push(10);
        push_u16(&mut pool, next + 1);
        push_u16(&mut pool, next + 3);
        next += 5;
    }

    let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 61];
    push_u16(&mut bytes, next);
    bytes.extend_from_slice(&pool);
    push_u16(&mut bytes, 0x0021);
    push_u16(&mut bytes, 2); // this class
    push_u16(&mut bytes, 4); // super class
    push_u16(&mut bytes, 1); // interfaces
    push_u16(&mut bytes, 6);
    push_u16(&mut bytes, 0); // fields
    push_u16(&mut bytes, 0); // methods
    push_u16(&mut bytes, 1); // attributes
    push_u16(&mut bytes, 7);
    bytes.extend_from_slice(&2_u32.to_be_bytes());
    push_u16(&mut bytes, 8);
    (format!("{own}.class"), bytes)
}

fn write_fixture(repository: &Path) -> Result<()> {
    for jar in 0..JARS {
        let directory = repository.join(format!("org/calibration/library{jar}/1.0"));
        std::fs::create_dir_all(&directory)?;
        let file = File::create(directory.join(format!("library{jar}-1.0.jar")))?;
        let mut writer = ZipWriter::new(file);
        for class in 0..CLASSES_PER_JAR {
            let (entry, bytes) = class_file(jar * CLASSES_PER_JAR + class);
            writer.start_file(entry, SimpleFileOptions::default())?;
            writer.write_all(&bytes)?;
        }
        writer.finish()?;
    }
    Ok(())
}

#[test]
fn the_estimate_and_the_claims_match_the_measured_allocation_of_a_3000_class_index() -> Result<()> {
    let repository = TempDir::new()?;
    let root = repository.path().canonicalize()?;
    write_fixture(&root)?;
    let classpath = (0..JARS)
        .map(|jar| {
            root.join(format!(
                "org/calibration/library{jar}/1.0/library{jar}-1.0.jar"
            ))
        })
        .collect::<Vec<_>>();
    let claimed = Claimed::default();
    let build = || {
        MavenIndex::build_scoped_with(
            Some(&root),
            &ReactorLayout {
                root: &root,
                modules: &[],
            },
            &classpath,
            100,
            1 << 20,
            BuildResources {
                persisted: None,
                workers: 1,
                memory: &claimed,
            },
        )
    };
    // The first build also allocates what the process keeps once, which is not the index.
    drop(build()?);
    claimed.0.store(0, Ordering::Relaxed);

    let before = LIVE_BYTES.load(Ordering::Relaxed);
    let index = build()?.index;
    let measured = LIVE_BYTES.load(Ordering::Relaxed) - before;

    assert_eq!(index.stats().class_count, JARS * CLASSES_PER_JAR);
    let estimated = index.estimated_bytes();
    let claimed = claimed.0.load(Ordering::Relaxed);
    eprintln!(
        "MEASUREMENT index_memory classes={} measured_bytes={measured} \
         estimated_bytes={estimated} claimed_bytes={claimed}",
        JARS * CLASSES_PER_JAR
    );
    let ratio = estimated as f64 / measured as f64;
    assert!(
        (ratio - 1.0).abs() <= ESTIMATE_TOLERANCE,
        "estimated {estimated} bytes, measured {measured}"
    );
    let ratio = claimed as f64 / measured as f64;
    assert!(
        (1.0 - ESTIMATE_TOLERANCE..=1.0 + CLAIM_EXCESS).contains(&ratio),
        "claimed {claimed} bytes, measured {measured}"
    );
    Ok(())
}
