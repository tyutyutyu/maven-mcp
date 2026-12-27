//! Index construction: which artifacts are read, on which workers, and what is merged.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use super::{
    ArchiveBudget, ArchiveFile, ArchiveLimit, BuildMemory, Claim, ClassArchive, ClassEntry,
    FreshRecord, HierarchyEdge, JarFacts, JarIdentity, JarIndex, JarRecord, MavenIndex,
    PersistedRecords, ReactorLayout, UnindexedClasspathEntry, UnindexedReason, UnlimitedMemory,
    collect_jar_facts, collect_repository_jars, documented_classifier, index_workers, memory,
    persisted, preflight_archive, preflight_directory, read_jar_index_from, repository_identity,
    repository_root, scoped_identity, source_jar_candidates,
};
use crate::blocking::Cancelled;

/// What one build works with besides the classpath and the result limits.
#[derive(Clone, Copy)]
pub struct BuildResources<'a> {
    /// Records of earlier builds to reuse; without them nothing is stamped or persisted.
    pub persisted: Option<&'a dyn PersistedRecords>,
    /// Most threads that read artifacts.
    pub workers: usize,
    /// Charged with the upper bound of what an artifact adds to the index before it is read,
    /// and with its measured size afterwards.
    pub memory: &'a dyn BuildMemory,
}

impl BuildResources<'_> {
    /// A build from the artifacts alone, on the configured workers and without a budget.
    fn standalone() -> Self {
        Self {
            persisted: None,
            workers: crate::config::max_index_workers(),
            memory: &UnlimitedMemory,
        }
    }
}

/// A project index together with the selected classpath entries it could not include.
#[derive(Debug)]
pub struct ScopedIndex {
    pub index: MavenIndex,
    pub unindexed: Vec<UnindexedClasspathEntry>,
    /// The POMs of the reactor modules whose selected class directory does not exist, in
    /// path order; the index holds nothing of those directories.
    pub unbuilt: Vec<PathBuf>,
    pub records: RecordReuse,
}

/// How a build used the persisted records: how many it reused, how many it read from the
/// archives, and which of the latter may be persisted.
#[derive(Debug, Default)]
pub struct RecordReuse {
    pub reused: Vec<PathBuf>,
    pub built: usize,
    pub fresh: Vec<FreshRecord>,
}

/// One JAR or class directory that the index workers have to read.
struct PendingJar<'a> {
    /// Its place in path order.
    position: usize,
    path: &'a Path,
    identity: &'a JarIdentity,
    validity: Option<persisted::ArtifactValidity>,
}

/// A freshly built record with what is needed to persist it; `None` for a skipped JAR.
fn build_record(
    jar: &PendingJar<'_>,
    mut budget: ArchiveBudget,
    max_entry_bytes: usize,
    cancel: &CancellationToken,
    memory: &dyn BuildMemory,
) -> Result<Option<(JarRecord, Option<FreshRecord>)>> {
    let Some(record) = load_jar_record(
        jar.path,
        jar.identity.clone(),
        max_entry_bytes,
        &mut budget,
        cancel,
        memory,
    )?
    else {
        return Ok(None);
    };
    let fresh = jar
        .validity
        .clone()
        .and_then(|validity| FreshRecord::settled(jar.path, validity, budget.charged));
    Ok(Some((record, fresh)))
}

/// Reads one artifact in one pass: the preflight, the entry index and the class facts.
/// A malformed or unreadable archive is skipped; a resource limit is an error.
pub(super) fn load_jar_record(
    path: &Path,
    identity: JarIdentity,
    max_entry_bytes: usize,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
    memory: &dyn BuildMemory,
) -> Result<Option<JarRecord>> {
    crate::blocking::checkpoint_token(cancel)?;
    let Some(preflight) = preflight_artifact(path, budget, cancel)? else {
        return Ok(None);
    };
    crate::blocking::checkpoint_token(cancel)?;
    // Claimed before the entry names are collected.
    let mut claim = Claim::new(
        memory,
        memory::preflight_bound(
            path,
            budget.charged.entries as u64,
            budget.decoded_name_bytes,
        ),
    )?;
    let Some((mut archive, index)) = open_artifact(path, preflight, budget)? else {
        return Ok(None);
    };
    // Sources and other documented JARs have no class loop that would observe it.
    crate::blocking::checkpoint_token(cancel)?;
    let facts = if documented_classifier(identity.classifier.as_deref()).is_some() {
        JarFacts::default()
    } else {
        collect_jar_facts(
            &mut archive,
            &index.entries,
            &index.class_entries,
            max_entry_bytes,
            cancel,
            &mut claim,
        )?
    };
    budget.charge_inflated(&archive);
    let mut record = JarRecord::new(path, identity, index, facts);
    record.compact();
    claim.settle(memory::jar_bytes(&record))?;
    Ok(Some(record))
}

/// What the preflight of an artifact leaves for opening it.
enum Preflight {
    /// The loaded central directory of a JAR.
    Jar(ArchiveFile),
    ClassDirectory,
}

/// `None` for a malformed archive, which is skipped.
fn preflight_artifact(
    path: &Path,
    budget: &mut ArchiveBudget,
    cancel: &CancellationToken,
) -> Result<Option<Preflight>> {
    let preflight = if path.is_dir() {
        preflight_directory(path, budget, cancel).map(|()| Preflight::ClassDirectory)
    } else {
        preflight_archive(path, budget, cancel).map(Preflight::Jar)
    };
    match preflight {
        Ok(preflight) => Ok(Some(preflight)),
        Err(error) if error.is::<ArchiveLimit>() || error.is::<Cancelled>() => Err(error),
        Err(error) => {
            tracing::warn!(
                reason = %"malformed_archive",
                error_kind = %crate::log_safety::error_category(&error),
                "skipping malformed jar"
            );
            Ok(None)
        }
    }
}

/// Opens the artifact and reads its entry index; `None` for an unreadable one, which is
/// skipped.
fn open_artifact(
    path: &Path,
    preflight: Preflight,
    budget: &ArchiveBudget,
) -> Result<Option<(ClassArchive, JarIndex)>> {
    let opened = match preflight {
        Preflight::Jar(file) => ClassArchive::open_zip(path, file),
        Preflight::ClassDirectory => ClassArchive::open(path),
    }
    .and_then(|mut archive| {
        archive.limit_to(path, budget);
        let content = read_jar_index_from(&mut archive)?;
        Ok((archive, content))
    });
    match opened {
        Ok(opened) => Ok(Some(opened)),
        Err(error) if error.is::<ArchiveLimit>() => Err(error),
        Err(error) => {
            tracing::warn!(
                reason = %"unreadable_archive",
                error_kind = %crate::log_safety::error_category(&error),
                "skipping unreadable jar"
            );
            Ok(None)
        }
    }
}

/// The records of `jars` in relative path order: reused from the persisted ones, or read on
/// the index workers. A skipped JAR has none.
fn read_records(
    mut jars: Vec<(PathBuf, JarIdentity)>,
    max_source_bytes: usize,
    resources: BuildResources<'_>,
) -> Result<(Vec<JarRecord>, RecordReuse)> {
    let BuildResources {
        persisted,
        workers,
        memory,
    } = resources;
    let mut budget = ArchiveBudget::configured();
    jars.sort_by(|left, right| left.0.cmp(&right.0));
    let mut reuse = RecordReuse::default();
    // One slot per JAR in path order. The persisted records are read on this thread
    // only; what they cannot serve is left to the index workers.
    let mut records = Vec::with_capacity(jars.len());
    let mut pending = Vec::new();
    for (position, (path, identity)) in jars.iter().enumerate() {
        crate::blocking::checkpoint()?;
        let validity = persisted.and_then(|_| persisted::ArtifactValidity::capture(path));
        if let (Some(stored), Some(validity)) = (
            persisted.and_then(|records| records.load(path)),
            validity.as_ref(),
        ) && let Some(record) = persisted::restore(
            &stored,
            path,
            identity,
            validity,
            max_source_bytes,
            &mut budget,
            memory,
        )? {
            reuse.reused.push(path.clone());
            records.push(Some(record));
            continue;
        }
        records.push(None);
        pending.push(PendingJar {
            position,
            path,
            identity,
            validity,
        });
    }
    let cancel = crate::blocking::current_token();
    let built = index_workers::map_in_order(&pending, workers, &cancel, |jar| {
        build_record(jar, budget.for_jar(), max_source_bytes, &cancel, memory)
    })?;
    for (jar, built) in pending.iter().zip(built) {
        let Some((record, fresh)) = built else {
            continue;
        };
        reuse.built += usize::from(jar.validity.is_some());
        reuse.fresh.extend(fresh);
        records[jar.position] = Some(record);
    }
    let mut records = records.into_iter().flatten().collect::<Vec<_>>();
    records.sort_unstable_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok((records, reuse))
}

/// Groups every child-to-parent fact by its ASCII-lowercased parent name. Each group is sorted
/// by child name, JAR path, and relation (stable, so equal keys keep JAR and class order),
/// which is the order a hierarchy search reports children in. A group holds one fact per child
/// name, compared without letter case, and artifact coordinate: the first in that order.
fn build_children_by_parent(jars: &[JarRecord]) -> HashMap<String, Vec<HierarchyEdge>> {
    let mut children: HashMap<String, Vec<HierarchyEdge>> = HashMap::new();
    for (jar_index, jar) in jars.iter().enumerate() {
        for (class_index, class) in jar.class_facts.iter().enumerate() {
            for (parent_index, fact) in class.parents.iter().enumerate() {
                children
                    .entry(jar.fact_string(fact.parent).to_ascii_lowercase())
                    .or_default()
                    .push(HierarchyEdge {
                        jar: jar_index,
                        class: class_index,
                        parent: parent_index,
                    });
            }
        }
    }
    let sort_key = |edge: &HierarchyEdge| {
        let jar = &jars[edge.jar];
        let class = &jar.class_facts[edge.class];
        (
            jar.fact_string(class.source_class),
            jar.relative_path.as_str(),
            class.parents[edge.parent].relation,
        )
    };
    for edges in children.values_mut() {
        edges.sort_by_key(sort_key);
        if edges.len() > 1 {
            let mut reported = HashSet::new();
            edges.retain(|edge| {
                let jar = &jars[edge.jar];
                let child = jar.fact_string(jar.class_facts[edge.class].source_class);
                reported.insert((child.to_lowercase(), &jar.key, jar.classifier.as_deref()))
            });
        }
        edges.shrink_to_fit();
    }
    children
}

impl MavenIndex {
    pub fn build(root: &Path, max_results: usize, max_source_bytes: usize) -> Result<Self> {
        let jars = collect_repository_jars(root)
            .into_iter()
            .filter_map(|path| repository_identity(root, &path).map(|identity| (path, identity)))
            .collect::<Vec<_>>();
        Self::build_from_jars(
            root,
            jars,
            max_results,
            max_source_bytes,
            BuildResources::standalone(),
        )
        .map(|(index, _)| index)
    }

    /// Builds an index limited to the effective classpath of one project: artifacts below
    /// `repository_root` and the outputs of the reactor modules in `reactor.modules`, both
    /// packaged JARs and class directories such as `target/classes`. A selected entry that
    /// is missing, outside both, or a reactor output without resolvable module coordinates
    /// is not indexed and is reported in [`ScopedIndex::unindexed`], never dropped silently.
    /// The one exception is a missing `target/classes` or `target/test-classes` of a reactor
    /// module, which is not built yet and is reported in [`ScopedIndex::unbuilt`].
    pub fn build_scoped(
        repository_root: Option<&Path>,
        reactor: &ReactorLayout<'_>,
        classpath: &[PathBuf],
        max_results: usize,
        max_source_bytes: usize,
    ) -> Result<ScopedIndex> {
        Self::build_scoped_with(
            repository_root,
            reactor,
            classpath,
            max_results,
            max_source_bytes,
            BuildResources::standalone(),
        )
    }

    /// Like [`Self::build_scoped`], but reuses every record in `resources.persisted` that was
    /// derived from exactly the current artifact, and returns the freshly read artifacts that
    /// may be persisted.
    pub fn build_scoped_with(
        repository_root: Option<&Path>,
        reactor: &ReactorLayout<'_>,
        classpath: &[PathBuf],
        max_results: usize,
        max_source_bytes: usize,
        resources: BuildResources<'_>,
    ) -> Result<ScopedIndex> {
        // Entries are canonical below, so the root must be too.
        let repository_root = repository_root.map(repository_root::canonicalize_lenient);
        let repository_root = repository_root.as_deref();
        let mut jars = BTreeMap::new();
        let mut unindexed = Vec::new();
        let mut unbuilt = BTreeSet::new();
        for path in classpath {
            crate::blocking::checkpoint()?;
            let path = match path.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    match reactor.unbuilt_output(path) {
                        Some(module) => {
                            unbuilt.insert(module);
                        }
                        None => unindexed.push(UnindexedClasspathEntry {
                            path: path.clone(),
                            reason: UnindexedReason::Missing,
                        }),
                    }
                    continue;
                }
            };
            let identity = match scoped_identity(repository_root, reactor, &path) {
                Ok(identity) => identity,
                Err(reason) => {
                    unindexed.push(UnindexedClasspathEntry { path, reason });
                    continue;
                }
            };
            if let Some((source_path, source_identity)) =
                source_jar_candidates(&path, identity.classifier.as_deref())
                    .into_iter()
                    .filter(|candidate| candidate.is_file())
                    .find_map(|candidate| {
                        scoped_identity(repository_root, reactor, &candidate)
                            .ok()
                            .map(|source_identity| (candidate, source_identity))
                    })
            {
                jars.insert(source_path, source_identity);
            }
            jars.insert(path, identity);
        }
        let root = repository_root.unwrap_or(reactor.root);
        let (index, records) = Self::build_from_jars(
            root,
            jars.into_iter().collect(),
            max_results,
            max_source_bytes,
            resources,
        )?;
        Ok(ScopedIndex {
            index,
            unindexed,
            unbuilt: unbuilt.into_iter().collect(),
            records,
        })
    }

    pub(super) fn build_from_jars(
        root: &Path,
        jars: Vec<(PathBuf, JarIdentity)>,
        max_results: usize,
        max_source_bytes: usize,
        resources: BuildResources<'_>,
    ) -> Result<(Self, RecordReuse)> {
        let mut index = Self {
            root: root.to_owned(),
            jars: Vec::new(),
            source_jars: HashMap::new(),
            class_locations: HashMap::new(),
            unique_class_count: 0,
            children_by_parent: HashMap::new(),
            artifacts: BTreeMap::new(),
            max_results,
            max_source_bytes,
            stale_reactor_outputs: false,
            unbuilt_modules: Vec::new(),
        };
        let (records, reuse) = read_records(jars, max_source_bytes, resources)?;

        // A cancelled job may have skipped jars; its partial records must never become an index.
        crate::blocking::checkpoint()?;
        for record in records {
            index.add_record(record);
        }
        index.jars.shrink_to_fit();
        index.order_class_locations();
        index.children_by_parent = build_children_by_parent(&index.jars);

        Ok((index, reuse))
    }

    /// Appends one record and registers its artifact, its sources or its classes.
    fn add_record(&mut self, record: JarRecord) {
        let key = record.key.clone();
        let jar_index = self.jars.len();
        let documented =
            documented_classifier(record.classifier.as_deref()).map(|c| c.map(str::to_owned));

        self.artifacts
            .entry((key.group_id.clone(), key.artifact_id.clone()))
            .or_default()
            .insert(key.version.clone());
        if let Some(documented) = documented {
            self.source_jars
                .entry(key)
                .or_default()
                .insert(documented, jar_index);
        } else {
            // `classes` holds each name once, so no `(jar, name)` pair repeats.
            for (class_index, class_name) in record.classes.iter().enumerate() {
                self.class_locations
                    .entry(class_name.to_lowercase())
                    .or_default()
                    .push(ClassEntry {
                        jar: jar_index,
                        class: class_index,
                    });
            }
        }
        self.jars.push(record);
    }

    fn order_class_locations(&mut self) {
        let jars = &self.jars;
        let name = |entry: &ClassEntry| jars[entry.jar].classes[entry.class].as_str();
        self.unique_class_count = 0;
        for entries in self.class_locations.values_mut() {
            // Stable, so equal names keep their JAR order.
            entries.sort_by(|left, right| name(left).cmp(name(right)));
            entries.shrink_to_fit();
            self.unique_class_count += entries
                .chunk_by(|left, right| name(left) == name(right))
                .count();
        }
    }
}
