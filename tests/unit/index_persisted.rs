use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    time::{Duration, SystemTime},
};

use tempfile::TempDir;

use super::*;
use crate::index::{
    ArchiveLimits, BuildResources, MavenIndex, MemoryBudgetExceeded, ReactorLayout, RecordReuse,
    ReferenceDirection, ScopedIndex, UnlimitedMemory, scoped_identity,
    tests::{
        LimitedMemory, MULTI_RELEASE_MANIFEST, build_with_workers, hierarchy_class,
        module_info_class, referencing_class, remaining, source_file_class, write_class_directory,
        write_jar, write_module_pom, write_raw_jar,
    },
};

/// An in-memory stand-in for the on-disk cache.
#[derive(Default)]
struct MemoryRecords(RefCell<HashMap<PathBuf, Vec<u8>>>);

impl PersistedRecords for MemoryRecords {
    fn load(&self, path: &Path) -> Option<Vec<u8>> {
        self.0.borrow().get(path).cloned()
    }
}

impl MemoryRecords {
    fn store(&self, scoped: &ScopedIndex) {
        for record in persistable(scoped) {
            self.0.borrow_mut().insert(record.path, record.payload);
        }
    }
}

/// The stored record of `path`, without its header.
fn decoded(records: &MemoryRecords, path: &Path) -> StoredRecord {
    let payload = records.load(path).unwrap();
    decode_payload(split_record(&payload).unwrap().2).unwrap()
}

/// The records of a build as the on-disk cache would get them.
fn persistable(scoped: &ScopedIndex) -> Vec<PersistableRecord> {
    scoped
        .index
        .persistable_records(&scoped.records.fresh, |_| true)
        .unwrap()
}

/// Moves every modification time below `root` an hour into the past.
fn settle(root: &Path) {
    let past = SystemTime::now() - Duration::from_secs(3600);
    for entry in WalkDir::new(root).contents_first(true) {
        let entry = entry.unwrap();
        File::open(entry.path())
            .unwrap()
            .set_modified(past)
            .unwrap();
    }
}

struct Project {
    _directory: TempDir,
    root: PathBuf,
    repository: PathBuf,
    modules: Vec<PathBuf>,
    classpath: Vec<PathBuf>,
}

impl Project {
    /// A reactor with one class-directory module and two repository JARs carrying hierarchy,
    /// reference, provider, `SourceFile` and multi-release facts, plus a sources JAR.
    fn new() -> Self {
        let directory = TempDir::new().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(
            root.join("pom.xml"),
            "<project><groupId>org.reactor</groupId><artifactId>parent</artifactId><version>3.0</version></project>",
        )
        .unwrap();
        let repository = root.join("repo");
        let api = repository.join("org/libs/api/1.0/api-1.0.jar");
        write_jar(
            &api,
            &[
                MULTI_RELEASE_MANIFEST,
                (
                    "org/libs/Base.class",
                    &hierarchy_class("org/libs/Base", "java/lang/Object", &["org/libs/Marker"]),
                ),
                (
                    "META-INF/versions/11/org/libs/Base.class",
                    &hierarchy_class("org/libs/Base", "java/lang/Object", &[]),
                ),
                (
                    "org/libs/Caller.class",
                    &referencing_class("org/libs/Caller", "org/libs/Base"),
                ),
                (
                    "org/libs/BaseKt.class",
                    &source_file_class("org/libs/BaseKt", "Base.java"),
                ),
                ("module-info.class", &module_info_class()),
                ("META-INF/services/org.libs.Spi", b"org.libs.SpiProvider\n"),
            ],
        );
        write_jar(
            &repository.join("org/libs/api/1.0/api-1.0-sources.jar"),
            &[("org/libs/Base.java", b"package org.libs; class Base {}")],
        );
        let util = repository.join("org/libs/util/1.0/util-1.0.jar");
        write_jar(
            &util,
            &[(
                "org/libs/Util.class",
                &hierarchy_class("org/libs/Util", "org/libs/Base", &[]),
            )],
        );
        let module = root.join("core");
        write_module_pom(&module, "core", "3.0");
        let classes = module.join("target/classes");
        write_class_directory(
            &classes,
            &[(
                "org/reactor/Core.class",
                &hierarchy_class("org/reactor/Core", "org/libs/Base", &[]),
            )],
        );
        settle(&root);
        Self {
            modules: vec![module],
            classpath: vec![api, util, classes],
            _directory: directory,
            root,
            repository,
        }
    }

    fn build(
        &self,
        records: Option<&dyn PersistedRecords>,
        max_source_bytes: usize,
    ) -> ScopedIndex {
        MavenIndex::build_scoped_with(
            Some(&self.repository),
            &ReactorLayout {
                root: &self.root,
                modules: &self.modules,
            },
            &self.classpath,
            50,
            max_source_bytes,
            BuildResources {
                persisted: records,
                workers: crate::config::max_index_workers(),
                memory: &UnlimitedMemory,
            },
        )
        .unwrap()
    }
}

/// Everything a search can observe, in a deterministic form.
fn observable(index: &MavenIndex) -> String {
    format!(
        "{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}",
        index.jars,
        index.class_source("org.libs.BaseKt", None, None).unwrap(),
        index.stats(),
        index.search_classes("", None),
        index
            .search_type_hierarchy("org.libs.Base", true, None, None)
            .unwrap(),
        index
            .search_class_references(
                "org.libs.Base",
                ReferenceDirection::Inbound,
                None,
                None,
                None,
                None,
                None
            )
            .unwrap(),
        index.search_providers(None, None, None, None, None),
    )
}

#[test]
fn reused_records_reproduce_the_freshly_built_index() {
    let project = Project::new();
    let records = MemoryRecords::default();

    let fresh = project.build(Some(&records), 1024);
    assert!(fresh.records.reused.is_empty());
    assert_eq!(
        fresh.records.built, 4,
        "three classpath entries and a sources JAR"
    );
    assert_eq!(persistable(&fresh).len(), 4);
    records.store(&fresh);

    let reused = project.build(Some(&records), 1024);
    assert_eq!(reused.records.reused.len(), 4);
    assert_eq!(reused.records.built, 0);
    assert!(reused.records.fresh.is_empty());
    assert_eq!(observable(&reused.index), observable(&fresh.index));
    assert_eq!(
        observable(&reused.index),
        observable(&project.build(None, 1024).index),
        "an index built without a cache is the same"
    );
}

#[test]
fn only_changed_artifacts_are_rebuilt() {
    let project = Project::new();
    let records = MemoryRecords::default();
    records.store(&project.build(Some(&records), 1024));

    write_jar(
        &project.classpath[1],
        &[(
            "org/libs/Replacement.class",
            &hierarchy_class("org/libs/Replacement", "java/lang/Object", &[]),
        )],
    );
    settle(&project.classpath[1]);
    let scoped = project.build(Some(&records), 1024);

    assert_eq!(scoped.records.reused.len(), 3);
    assert_eq!(scoped.records.built, 1);
    assert_eq!(persistable(&scoped).len(), 1);
    let names = scoped
        .index
        .search_classes("org.libs.", None)
        .into_iter()
        .map(|class| class.class_name)
        .collect::<Vec<_>>();
    assert!(names.contains(&"org.libs.Replacement".to_owned()));
    assert!(
        !names.contains(&"org.libs.Util".to_owned()),
        "no stale class: {names:?}"
    );
}

#[test]
fn class_directory_records_track_added_and_deleted_files() {
    let project = Project::new();
    let records = MemoryRecords::default();
    records.store(&project.build(Some(&records), 1024));
    let classes = &project.classpath[2];

    write_class_directory(
        classes,
        &[(
            "org/reactor/Added.class",
            &hierarchy_class("org/reactor/Added", "java/lang/Object", &[]),
        )],
    );
    settle(classes);
    let added = project.build(Some(&records), 1024);
    assert_eq!(added.records.built, 1);
    assert_eq!(added.index.search_classes("org.reactor.", None).len(), 2);
    records.store(&added);

    std::fs::remove_file(classes.join("org/reactor/Core.class")).unwrap();
    settle(classes);
    let deleted = project.build(Some(&records), 1024);
    assert_eq!(deleted.records.built, 1);
    let remaining = deleted.index.search_classes("org.reactor.", None);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].class_name, "org.reactor.Added");
}

#[test]
fn recently_modified_artifacts_are_indexed_but_not_persisted() {
    let project = Project::new();
    write_jar(
        &project.classpath[1],
        &[(
            "org/libs/Util.class",
            &hierarchy_class("org/libs/Util", "java/lang/Object", &[]),
        )],
    );

    let scoped = project.build(Some(&MemoryRecords::default()), 1024);

    assert_eq!(scoped.records.built, 4);
    assert_eq!(persistable(&scoped).len(), 3);
    assert!(
        persistable(&scoped)
            .iter()
            .all(|record| record.path != project.classpath[1])
    );
}

#[test]
fn damaged_foreign_or_differently_limited_records_are_rebuilt() {
    let project = Project::new();
    let records = MemoryRecords::default();
    records.store(&project.build(Some(&records), 1024));

    // A different MAX_SOURCE_BYTES derives different facts, so nothing is reused.
    assert!(
        project
            .build(Some(&records), 2048)
            .records
            .reused
            .is_empty()
    );

    // A record stored under another artifact's path describes another artifact.
    let api = records.load(&project.classpath[0]).unwrap();
    records
        .0
        .borrow_mut()
        .insert(project.classpath[1].clone(), api);
    // A flipped payload byte fails the zlib checksum or the JSON shape.
    let mut damaged = records.load(&project.classpath[2]).unwrap();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 0xff;
    records
        .0
        .borrow_mut()
        .insert(project.classpath[2].clone(), damaged);
    let scoped = project.build(Some(&records), 1024);

    assert_eq!(scoped.records.reused.len(), 2);
    assert_eq!(scoped.records.built, 2);
    assert_eq!(
        observable(&scoped.index),
        observable(&project.build(None, 1024).index)
    );
}

#[test]
fn records_with_dangling_fact_strings_are_rejected() {
    let project = Project::new();
    let records = MemoryRecords::default();
    records.store(&project.build(Some(&records), 1024));
    let mut stored = decoded(&records, &project.classpath[0]);
    assert!(!stored.class_facts.is_empty());

    stored.fact_strings.clear();

    assert!(validate(stored).is_err());
}

#[test]
fn source_file_attributes_survive_persistence_and_are_validated() {
    let project = Project::new();
    let records = MemoryRecords::default();
    records.store(&project.build(Some(&records), 1024));

    let reused = project.build(Some(&records), 1024);
    assert_eq!(reused.records.built, 0);
    let sources = reused
        .index
        .class_source("org.libs.BaseKt", None, None)
        .unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].entry, "org/libs/Base.java");

    let mut stored = decoded(&records, &project.classpath[0]);
    let facts = stored
        .class_facts
        .iter_mut()
        .find(|facts| facts.source_file.is_some())
        .expect("the SourceFile attribute is stored");
    facts.source_file = Some(u32::try_from(stored.fact_strings.len() + 1).unwrap());

    assert!(validate(stored).is_err());
}

#[test]
fn reused_records_are_charged_against_the_index_wide_budget() {
    let charge = PreflightCharge {
        entries: 3,
        name_bytes: 30,
        inflated_bytes: 300,
    };
    let budget = |entries, names, jar_entries| {
        ArchiveLimits {
            entries,
            names,
            jar_entries,
            inflated: 300,
            jar_inflated: 300,
        }
        .budget()
    };
    let path = Path::new("demo-1.0.jar");
    let limit = |result: Result<()>| result.unwrap_err().to_string();

    let mut fits = budget(3, 30, 3);
    charge.charge(path, &mut fits).unwrap();
    assert_eq!(remaining(&fits), (0, 0, 0));
    assert_eq!(
        limit(charge.charge(path, &mut budget(3, 30, 2))),
        "archive `demo-1.0.jar` exceeds `MAX_JAR_ENTRIES` (3 > 2)"
    );
    assert_eq!(
        limit(charge.charge(path, &mut budget(2, 30, 3))),
        "archive `demo-1.0.jar` exceeds `MAX_INDEX_ENTRIES` (3 > 2, counted over all archives)"
    );
    assert_eq!(
        limit(charge.charge(path, &mut budget(3, 29, 3))),
        "archive `demo-1.0.jar` exceeds `MAX_INDEX_NAME_BYTES` (30 > 29, counted over all archives)"
    );
    let mut small_archive = budget(3, 30, 3);
    small_archive.jar_inflated = 299;
    assert_eq!(
        limit(charge.charge(path, &mut small_archive)),
        "archive `demo-1.0.jar` exceeds `MAX_JAR_INFLATED_BYTES` (300 > 299)"
    );
    let mut small_build = ArchiveLimits {
        entries: 3,
        names: 30,
        jar_entries: 3,
        inflated: 299,
        jar_inflated: 300,
    }
    .budget();
    assert_eq!(
        limit(charge.charge(path, &mut small_build)),
        "archive `demo-1.0.jar` exceeds `MAX_INDEX_INFLATED_BYTES` (300 > 299, counted over all archives)"
    );
}

#[test]
fn settled_stamps_are_at_least_the_settling_age_old() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    assert!(is_settled(now - 2 * SETTLED_AGE.as_nanos()));
    assert!(!is_settled(now));
    assert!(!is_settled(now + SETTLED_AGE.as_nanos()), "a future stamp");
}

#[test]
fn a_reused_record_keeps_its_skipped_class_count() {
    let project = Project::new();
    write_jar(
        &project.classpath[1],
        &[("org/libs/Util.class", b"not a classfile")],
    );
    settle(&project.root);
    let records = MemoryRecords::default();

    let fresh = project.build(Some(&records), 1024);
    records.store(&fresh);
    let reused = project.build(Some(&records), 1024);

    assert!(reused.records.reused.contains(&project.classpath[1]));
    assert_eq!(fresh.index.stats().skipped_classes, 1);
    assert_eq!(reused.index.stats().skipped_classes, 1);
}

#[test]
fn a_reused_record_keeps_its_skipped_oversized_class_count() {
    let project = Project::new();
    write_jar(
        &project.classpath[1],
        &[("org/libs/Util.class", &[0u8; 2048])],
    );
    settle(&project.root);
    let records = MemoryRecords::default();

    let fresh = project.build(Some(&records), 1024);
    records.store(&fresh);
    let reused = project.build(Some(&records), 1024);

    assert!(reused.records.reused.contains(&project.classpath[1]));
    assert_eq!(fresh.index.stats().skipped_oversized_classes, 1);
    assert_eq!(reused.index.stats().skipped_oversized_classes, 1);
}

#[test]
fn a_reused_record_keeps_its_replaced_entry_count() {
    let project = Project::new();
    write_raw_jar(
        &project.classpath[1],
        &[
            (b"config/app.conf", b"first"),
            (b"config/app.conf", b"last"),
        ],
    );
    settle(&project.root);
    let records = MemoryRecords::default();

    let fresh = project.build(Some(&records), 1024);
    records.store(&fresh);
    let reused = project.build(Some(&records), 1024);

    assert!(reused.records.reused.contains(&project.classpath[1]));
    assert_eq!(fresh.index.stats().duplicate_entries, 1);
    assert_eq!(reused.index.stats().duplicate_entries, 1);
}

#[test]
fn serial_and_parallel_builds_of_300_jars_persist_identical_records() {
    const JARS: usize = 300;
    let directory = TempDir::new().unwrap();
    let root = directory.path().canonicalize().unwrap();
    for number in 0..JARS {
        let class_name = format!("org/bench/a{number}/Type");
        let class = hierarchy_class(&class_name, "org/bench/Base", &[]);
        let provider = format!("org.bench.a{number}.Type\n");
        let base = root.join(format!("org/bench/a{number:03}/1.0"));
        write_jar(
            &base.join(format!("a{number:03}-1.0.jar")),
            &[
                (&format!("{class_name}.class"), class.as_slice()),
                ("META-INF/services/org.bench.Service", provider.as_bytes()),
            ],
        );
    }
    std::fs::write(
        root.join("org/bench/a000/1.0/a000-1.0-broken.jar"),
        b"not a ZIP archive",
    )
    .unwrap();
    settle(&root);
    let build =
        |workers| build_with_workers(&root, workers, Some(&MemoryRecords::default())).unwrap();
    let persisted = |index: &MavenIndex, records: &RecordReuse| {
        index
            .persistable_records(&records.fresh, |_| true)
            .unwrap()
            .into_iter()
            .map(|record| (record.path, record.payload))
            .collect::<Vec<_>>()
    };

    let (serial, serial_records) = build(1);

    assert_eq!(serial.stats().jar_count, JARS);
    assert_eq!(persisted(&serial, &serial_records).len(), JARS);
    for workers in [crate::config::default_index_workers(), 4, 16] {
        let (parallel, records) = build(workers);
        assert_eq!(parallel.stats(), serial.stats(), "{workers} workers");
        assert_eq!(parallel.estimated_bytes(), serial.estimated_bytes());
        assert_eq!(format!("{:?}", parallel.jars), format!("{:?}", serial.jars));
        assert_eq!(
            persisted(&parallel, &records),
            persisted(&serial, &serial_records)
        );
        assert_eq!(records.built, serial_records.built);
    }
}

#[test]
fn every_compressed_payload_is_accounted_and_a_refused_one_is_dropped() {
    let project = Project::new();
    let scoped = project.build(Some(&MemoryRecords::default()), 1024);

    let mut held = 0;
    let records = scoped
        .index
        .persistable_records(&scoped.records.fresh, |bytes| {
            held += bytes;
            true
        })
        .unwrap();
    assert_eq!(records.len(), 4);
    assert_eq!(
        held,
        records
            .iter()
            .map(|record| record.payload.capacity() as u64)
            .sum::<u64>(),
        "the claim covers every retained byte"
    );

    let mut remaining = 1;
    let kept = scoped
        .index
        .persistable_records(&scoped.records.fresh, |_| {
            std::mem::take(&mut remaining) == 1
        })
        .unwrap();
    assert_eq!(kept.len(), 1);
}

#[test]
fn reused_records_claim_what_fresh_ones_claim() {
    let project = Project::new();
    let records = MemoryRecords::default();
    records.store(&project.build(Some(&records), 1024));
    let build = |persisted: Option<&dyn PersistedRecords>, memory: &LimitedMemory| {
        MavenIndex::build_scoped_with(
            Some(&project.repository),
            &ReactorLayout {
                root: &project.root,
                modules: &project.modules,
            },
            &project.classpath,
            50,
            1024,
            BuildResources {
                persisted,
                workers: 1,
                memory,
            },
        )
    };

    let fresh = LimitedMemory::new(u64::MAX);
    build(None, &fresh).unwrap();
    let reused = LimitedMemory::new(u64::MAX);
    let scoped = build(Some(&records), &reused).unwrap();
    assert_eq!(scoped.records.reused.len(), 4);
    assert_eq!(reused.held(), fresh.held());

    let error = build(Some(&records), &LimitedMemory::new(1_000)).unwrap_err();
    assert!(error.is::<MemoryBudgetExceeded>(), "{error:#}");
}

#[test]
fn a_cached_record_is_claimed_before_it_is_decoded() {
    let project = Project::new();
    let records = MemoryRecords::default();
    records.store(&project.build(Some(&records), 1024));
    let path = &project.classpath[1];
    let identity = scoped_identity(
        Some(&project.repository),
        &ReactorLayout {
            root: &project.root,
            modules: &project.modules,
        },
        path,
    )
    .unwrap();
    let validity = ArtifactValidity::capture(path).unwrap();
    let mut payload = records.load(path).unwrap();
    // Only decoding the record could notice that its body is damaged.
    payload[HEADER_BYTES..].fill(0);
    let restore_with = |payload: &[u8], validity: &ArtifactValidity, limit| {
        restore(
            payload,
            path,
            &identity,
            validity,
            1024,
            &mut ArchiveBudget::configured(),
            &LimitedMemory::new(limit),
        )
    };

    let error = restore_with(&payload, &validity, 100).unwrap_err();

    assert!(error.is::<MemoryBudgetExceeded>(), "{error:#}");
    assert!(
        restore_with(&payload, &validity, u64::MAX)
            .unwrap()
            .is_none(),
        "the damaged body is a miss once it is decoded"
    );
    let changed = ArtifactValidity {
        stamps: vec![(String::new(), 1, 1)],
    };
    assert!(
        restore_with(&payload, &changed, 100).unwrap().is_none(),
        "a record of an earlier artifact claims nothing"
    );
}
