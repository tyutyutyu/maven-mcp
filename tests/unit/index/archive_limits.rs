//! Archive preflight and the entry, name and inflation limits.

use super::*;

#[test]
fn artifact_pom_enforces_xml_byte_and_structure_limits() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("x", b"")]);
    let index = build_index(&root, 10, 1024);
    let pom = jar.with_extension("pom");
    for (xml, limit) in [
        (
            " ".repeat(crate::config::DEFAULT_MAX_XML_BYTES + 1),
            "MAX_XML_BYTES",
        ),
        (
            format!(
                "{}{}",
                "<a>".repeat(crate::config::MAX_XML_DEPTH + 1),
                "</a>".repeat(crate::config::MAX_XML_DEPTH + 1)
            ),
            "MAX_XML_DEPTH",
        ),
    ] {
        std::fs::write(&pom, xml).unwrap();
        assert!(
            index
                .pom_descriptor("org.example:demo:1.0")
                .unwrap_err()
                .to_string()
                .contains(limit)
        );
    }
}

#[test]
fn archive_preflight_enforces_entry_and_name_boundaries_including_directories() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("tiny.jar");
    let mut writer = ZipWriter::new(File::create(&path).unwrap());
    writer
        .add_directory("dir/", SimpleFileOptions::default())
        .unwrap();
    writer
        .start_file("x", SimpleFileOptions::default())
        .unwrap();
    writer.finish().unwrap();
    let limits = || ArchiveLimits {
        entries: 2,
        names: 5,
        jar_entries: 2,
        ..ArchiveLimits::configured()
    };
    let mut exact = limits().budget();
    preflight_archive(&path, &mut exact, &CancellationToken::new()).unwrap();
    let (entries, names, _) = remaining(&exact);
    assert_eq!((entries, names), (0, 0));
    for (limited, expected) in [
        (
            ArchiveLimits {
                jar_entries: 1,
                ..limits()
            },
            "MAX_JAR_ENTRIES",
        ),
        (
            ArchiveLimits {
                entries: 1,
                ..limits()
            },
            "MAX_INDEX_ENTRIES",
        ),
        (
            ArchiveLimits {
                names: 4,
                ..limits()
            },
            "MAX_INDEX_NAME_BYTES",
        ),
    ] {
        assert!(
            preflight_archive(&path, &mut limited.budget(), &CancellationToken::new())
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
    }
    let mut total = ArchiveLimits {
        entries: 4,
        names: 10,
        jar_entries: 2,
        ..ArchiveLimits::configured()
    }
    .budget();
    preflight_archive(&path, &mut total, &CancellationToken::new()).unwrap();
    preflight_archive(&path, &mut total, &CancellationToken::new()).unwrap();
    assert!(
        preflight_archive(&path, &mut total, &CancellationToken::new())
            .unwrap_err()
            .to_string()
            .contains("MAX_INDEX_ENTRIES")
    );
    let mut total_names = ArchiveLimits {
        entries: 10,
        names: 9,
        jar_entries: 2,
        ..ArchiveLimits::configured()
    }
    .budget();
    preflight_archive(&path, &mut total_names, &CancellationToken::new()).unwrap();
    assert!(
        preflight_archive(&path, &mut total_names, &CancellationToken::new())
            .unwrap_err()
            .to_string()
            .contains("MAX_INDEX_NAME_BYTES")
    );
    for length in [
        crate::config::MAX_ENTRY_NAME_BYTES,
        crate::config::MAX_ENTRY_NAME_BYTES + 1,
    ] {
        write_jar(&path, &[(&"a".repeat(length), b"")]);
        let result = preflight_archive(
            &path,
            &mut ArchiveBudget::configured(),
            &CancellationToken::new(),
        );
        assert_eq!(
            result.is_ok(),
            length == crate::config::MAX_ENTRY_NAME_BYTES
        );
    }
}

#[test]
fn an_archive_limit_names_the_archive_file_the_variable_and_the_observed_value() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_jar(&jar, &[("a", b""), ("b", b""), ("c", b"")]);
    let classes = root.path().join("classes");
    fs::create_dir(&classes).unwrap();
    fs::write(classes.join("a"), b"").unwrap();
    fs::write(classes.join("b"), b"").unwrap();
    let mut budget = ArchiveLimits {
        jar_entries: 1,
        ..ArchiveLimits::configured()
    }
    .budget();
    let cancel = CancellationToken::new();

    let error = preflight_archive(&jar, &mut budget, &cancel).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(
        error.to_string(),
        "archive `demo-1.0.jar` exceeds `MAX_JAR_ENTRIES` (3 > 1)"
    );
    // A class directory is counted only until it is past the limit.
    assert_eq!(
        preflight_directory(&classes, &mut budget, &cancel)
            .unwrap_err()
            .to_string(),
        "archive `classes` exceeds `MAX_JAR_ENTRIES` (2 > 1)"
    );
}

#[test]
fn archive_preflight_supports_zip64_and_bounds_central_directory_bytes() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("zip64.jar");
    write_jar(&path, &[("a", b""), ("b", b"")]);
    let mut bytes = std::fs::read(&path).unwrap();
    let mut end = bytes.split_off(bytes.len() - 22);
    let size = u32::from_le_bytes(end[12..16].try_into().unwrap()) as u64;
    let offset = u32::from_le_bytes(end[16..20].try_into().unwrap()) as u64;
    let zip64_offset = bytes.len() as u64;
    let mut zip64 = vec![0; 56];
    zip64[..4].copy_from_slice(b"PK\x06\x06");
    zip64[4..12].copy_from_slice(&44u64.to_le_bytes());
    zip64[12..14].copy_from_slice(&45u16.to_le_bytes());
    zip64[14..16].copy_from_slice(&45u16.to_le_bytes());
    zip64[24..32].copy_from_slice(&2u64.to_le_bytes());
    zip64[32..40].copy_from_slice(&2u64.to_le_bytes());
    zip64[40..48].copy_from_slice(&size.to_le_bytes());
    zip64[48..56].copy_from_slice(&offset.to_le_bytes());
    bytes.extend(zip64);
    bytes.extend(b"PK\x06\x07");
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(zip64_offset.to_le_bytes());
    bytes.extend(1u32.to_le_bytes());
    end[8..12].fill(255);
    end[12..20].fill(255);
    bytes.extend(end);
    std::fs::write(&path, &bytes).unwrap();
    preflight_archive(
        &path,
        &mut ArchiveBudget::configured(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut archive = ClassArchive::open(&path).unwrap();
    assert_eq!(
        read_jar_index_from(&mut archive).unwrap().entries,
        ["a", "b"]
    );
    let size_offset = zip64_offset as usize + 40;
    bytes[size_offset..size_offset + 8]
        .copy_from_slice(&(MAX_CENTRAL_DIRECTORY_BYTES + 1).to_le_bytes());
    std::fs::write(&path, bytes).unwrap();
    assert!(
        preflight_archive(
            &path,
            &mut ArchiveBudget::configured(),
            &CancellationToken::new()
        )
        .unwrap_err()
        .to_string()
        .contains("MAX_CENTRAL_DIRECTORY_BYTES")
    );
}

#[test]
fn archive_preflight_rejects_many_tiny_entries_and_forged_counts() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("tiny.jar");
    let mut writer = ZipWriter::new(File::create(&path).unwrap());
    for i in 0..10_000 {
        writer
            .start_file(format!("{i}/"), SimpleFileOptions::default())
            .unwrap();
    }
    writer.finish().unwrap();
    let limits = || ArchiveLimits {
        entries: 10_000,
        names: 100_000,
        jar_entries: 10_000,
        ..ArchiveLimits::configured()
    };
    preflight_archive(&path, &mut limits().budget(), &CancellationToken::new()).unwrap();
    assert!(
        preflight_archive(
            &path,
            &mut ArchiveLimits {
                jar_entries: 9999,
                ..limits()
            }
            .budget(),
            &CancellationToken::new()
        )
        .unwrap_err()
        .is::<ArchiveLimit>()
    );
    let mut bytes = std::fs::read(&path).unwrap();
    let end = bytes.len() - 22;
    bytes[end + 8..end + 12].fill(0);
    std::fs::write(&path, bytes).unwrap();
    assert!(
        preflight_archive(
            &path,
            &mut ArchiveLimits {
                entries: 9999,
                ..limits()
            }
            .budget(),
            &CancellationToken::new()
        )
        .unwrap_err()
        .to_string()
        .contains("MAX_INDEX_ENTRIES")
    );
}

/// One raw deflate stream that expands to `mebibytes` MiB of zero bytes.
fn zero_stream(mebibytes: usize) -> Vec<u8> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&vec![0; 1 << 20]).unwrap();
    encoder.flush().unwrap();
    // A flushed block ends on a byte boundary, so it can be repeated; `03 00` ends the stream.
    let mut stream = encoder.get_ref().repeat(mebibytes);
    stream.extend([0x03, 0x00]);
    stream
}

const FORGED_SIZE_ERROR: &str =
    "archive `demo-1.0.jar` exceeds its declared uncompressed entry size";

#[test]
fn a_forged_declared_size_stops_the_build_without_inflating_the_entry() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_crafted_jar(
        &jar,
        &["org/example/Big.class".to_owned()],
        &zero_stream(500),
        0,
        100,
    );

    let error = MavenIndex::build(root.path(), 10, 1 << 20).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(error.to_string(), FORGED_SIZE_ERROR);

    let mut archive = ClassArchive::open(&jar).unwrap();
    let mut bytes = Vec::new();
    let error = archive
        .indexed_entry("org/example/Big.class")
        .unwrap()
        .read_bounded(1 << 30, &mut bytes)
        .unwrap_err();
    assert_eq!(error.to_string(), FORGED_SIZE_ERROR);
    assert!(bytes.len() <= 100 && bytes.capacity() < 1 << 20);
}

#[test]
fn a_forged_declared_size_fails_entry_reads_with_the_archive_name() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_crafted_jar(&jar, &["big.txt".to_owned()], &zero_stream(200), 0, 100);
    let index = build_index(&root, 10, 1 << 20);

    let entry = index.jar_entry("demo-1.0.jar", "big.txt").unwrap_err();
    assert_eq!(entry.to_string(), FORGED_SIZE_ERROR);
    let content = index.search_jar_content("needle", None, None).unwrap_err();
    assert_eq!(content.to_string(), FORGED_SIZE_ERROR);
}

#[test]
fn diagnosing_a_forged_manifest_fails_with_the_archive_name() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_crafted_jar(
        &jar,
        &["META-INF/MANIFEST.MF".to_owned()],
        &zero_stream(1),
        0,
        100,
    );

    let error =
        MavenIndex::artifact_health_at(root.path(), "org.example:demo:1.0", 1 << 20).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(error.to_string(), FORGED_SIZE_ERROR);
}

#[test]
fn classifier_jars_sharing_a_sources_jar_share_its_budget_in_one_call() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("org/example/demo/1.0");
    let class = source_file_class("org/example/Success", "Result.kt");
    for file_name in [
        "demo-1.0.jar",
        "demo-1.0-jakarta.jar",
        "demo-1.0-native.jar",
    ] {
        write_jar(
            &base.join(file_name),
            &[("org/example/Success.class", &class)],
        );
    }
    write_jar(
        &base.join("demo-1.0-sources.jar"),
        &[("org/example/Result.kt", RESULT_KT.as_bytes())],
    );
    let index = build_index(&root, 10, 64 * 1024);
    let total = 3 * RESULT_KT.len() as u64;
    let exceeded = format!(
        "archive `demo-1.0-sources.jar` exceeds `MAX_JAR_INFLATED_BYTES` ({total} > {})",
        total - 1
    );
    let sources = |limit| {
        index.class_source_within(
            "org.example.Success",
            None,
            None,
            &mut SourceBudgets::new(limit),
        )
    };
    let declarations = |limit| {
        index.declaration_source_within(
            "org.example.Success",
            None,
            None,
            None,
            None,
            &mut SourceBudgets::new(limit),
        )
    };

    assert_eq!(sources(total).unwrap().len(), 3);
    assert_eq!(sources(total - 1).unwrap_err().to_string(), exceeded);
    assert_eq!(declarations(total).unwrap().results.len(), 3);
    assert_eq!(declarations(total - 1).unwrap_err().to_string(), exceeded);
}

#[test]
fn entries_sharing_one_stream_are_limited_per_archive_and_per_build() {
    const ENTRIES: usize = 100;
    const SIZE: usize = 64 * 1024;
    let total = (ENTRIES * SIZE) as u64;
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_shared_stream_jar(&jar, ENTRIES, SIZE);
    let load = |budget: &mut ArchiveBudget| {
        let cancel = CancellationToken::new();
        load_jar_record(
            &jar,
            demo_identity(),
            SIZE,
            budget,
            &cancel,
            &UnlimitedMemory,
        )
    };
    let budget = |jar_inflated, inflated| {
        ArchiveLimits {
            jar_inflated,
            inflated,
            ..ArchiveLimits::configured()
        }
        .budget()
    };

    let mut exact = budget(total, total);
    let record = load(&mut exact).unwrap().unwrap();
    // The entries are zero bytes, not class files, but each one was inflated.
    assert_eq!(record.skipped_classes, ENTRIES);
    assert_eq!(remaining(&exact).2, 0);

    let error = load(&mut budget(total - 1, total)).unwrap_err();
    assert!(error.is::<ArchiveLimit>(), "{error:#}");
    assert_eq!(
        error.to_string(),
        format!(
            "archive `demo-1.0.jar` exceeds `MAX_JAR_INFLATED_BYTES` ({total} > {})",
            total - 1
        )
    );

    // The second archive of a build finds one byte less than it needs.
    let mut build = budget(total, 2 * total - 1);
    load(&mut build).unwrap();
    assert_eq!(
        load(&mut build).unwrap_err().to_string(),
        format!(
            "archive `demo-1.0.jar` exceeds `MAX_INDEX_INFLATED_BYTES` ({} > {}, counted over all archives)",
            2 * total,
            2 * total - 1
        )
    );

    let api = public_class_api(
        root.path(),
        &jar,
        demo_identity().key,
        &mut budget(SIZE as u64 - 1, total),
        SIZE,
    );
    assert!(api.unwrap_err().is::<ArchiveLimit>());
}

#[test]
fn entry_reads_of_one_open_archive_share_its_budget() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("demo-1.0.jar");
    write_jar(&jar, &[("a", b"1234"), ("b", b"5678")]);
    let mut archive = ClassArchive::open(&jar).unwrap();
    archive.inflated = InflateBudget::within_jar(&jar, 7);
    let mut read = |name| {
        let mut bytes = Vec::new();
        archive
            .indexed_entry(name)
            .unwrap()
            .read_bounded(16, &mut bytes)
            .map(|()| bytes)
    };

    assert_eq!(read("a").unwrap(), b"1234");
    assert!(read("b").unwrap_err().is::<ArchiveLimit>());
}

/// The byte range of the central directory of a ZIP without an archive comment.
fn central_directory(path: &Path) -> (u64, u64) {
    let bytes = std::fs::read(path).unwrap();
    let end = &bytes[bytes.len() - 22..];
    let field = |at: usize| u64::from(u32::from_le_bytes(end[at..at + 4].try_into().unwrap()));
    (field(16), field(16) + field(12))
}

#[test]
fn an_index_build_reads_each_central_directory_from_its_file_once() {
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Demo");
    let directory_name = "p".repeat(40);
    // The large directory starts before the 64 KiB tail that the preflight reads first, the
    // small one lies within it.
    for (artifact, classes) in [("large", 2_000), ("small", 3)] {
        let names = (0..classes)
            .map(|number| format!("org/example/{directory_name}/Demo{number:04}.class"))
            .collect::<Vec<_>>();
        let entries = names
            .iter()
            .map(|name| (name.as_str(), class.as_slice()))
            .collect::<Vec<_>>();
        write_jar(
            &root
                .path()
                .join(format!("org/example/{artifact}/1.0/{artifact}-1.0.jar")),
            &entries,
        );
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let _observation = probe::observe(root.path(), move |path, event| {
        observed.lock().unwrap().push((path.to_owned(), event));
    });

    let (index, _) = build_with_workers(root.path(), 4, None).unwrap();

    assert_eq!(index.stats().class_count, 2_003);
    let seen = seen.lock().unwrap();
    for jar in &index.jars {
        let events = seen.iter().filter(|(path, _)| *path == jar.path);
        let (start, end) = central_directory(&jar.path);
        let mut opens = 0;
        let mut reads = vec![0; usize::try_from(end - start).unwrap()];
        for (_, event) in events {
            match *event {
                probe::Event::Opened => opens += 1,
                probe::Event::FileRead {
                    start: from,
                    end: to,
                } => {
                    for offset in from.max(start)..to.min(end) {
                        reads[usize::try_from(offset - start).unwrap()] += 1;
                    }
                }
                probe::Event::ClassFile => {}
            }
        }
        assert_eq!(opens, 1, "{}", jar.relative_path);
        assert!(
            reads.iter().all(|&count| count == 1),
            "{}: every directory byte must be read exactly once",
            jar.relative_path
        );
    }
    let (start, end) = central_directory(&index.jars[0].path);
    assert!(
        end - start > archive_scan::TAIL_BYTES,
        "the large directory exceeds the tail"
    );
}
