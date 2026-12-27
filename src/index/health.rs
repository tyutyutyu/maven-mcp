//! The files of one artifact version in the local repository.

use std::{collections::BTreeSet, fs::File, path::Path};

use anyhow::{Context, Result};
use zip::ZipArchive;

use super::{
    ArchiveBudget, ArchiveLimit, ArtifactFileStatus, ArtifactHealth, ArtifactKey, ClassArchive,
    MavenIndex, contained_artifact_path, documented_classifier, parse_exact_coordinate,
    preflight_archive, read_jar_index_from,
};
use crate::blocking::Cancelled;

fn is_checksum_file(file_name: &str) -> bool {
    [".md5", ".sha1", ".sha256", ".sha512"]
        .iter()
        .any(|suffix| file_name.ends_with(suffix))
}

fn artifact_file_status(
    key: &ArtifactKey,
    file_name: &str,
    path: &Path,
) -> Option<ArtifactFileStatus> {
    let (stem, extension) = file_name.rsplit_once('.')?;
    if !matches!(extension, "jar" | "pom" | "module" | "xml") {
        return None;
    }
    let expected_stem = format!("{}-{}", key.artifact_id, key.version);
    let classifier = stem
        .strip_prefix(&expected_stem)
        .and_then(|suffix| suffix.strip_prefix('-'))
        .filter(|suffix| !suffix.is_empty())
        .map(str::to_owned)
        .or_else(|| (stem != expected_stem).then(|| "snapshot_variant".to_owned()));
    let readable = (extension == "jar").then(|| {
        File::open(path)
            .ok()
            .and_then(|file| ZipArchive::new(file).ok())
            .is_some()
    });
    Some(ArtifactFileStatus {
        file_name: file_name.to_owned(),
        kind: extension.to_owned(),
        classifier,
        readable,
        skipped_oversized_classes: None,
    })
}

/// The effective class files of one binary JAR above `max_entry_bytes`, the ones the index
/// skips for their size; `None` when the archive cannot be read or its central directory is
/// above the preflight limits. An entry read that exceeds an archive limit is an error.
/// Each JAR has its own budget, so the count does not depend on the other files.
fn count_oversized_classes(path: &Path, max_entry_bytes: usize) -> Result<Option<usize>> {
    let cancel = crate::blocking::current_token();
    let file = match preflight_archive(path, &mut ArchiveBudget::configured(), &cancel) {
        Ok(file) => file,
        Err(error) if error.is::<Cancelled>() => return Err(error),
        Err(_) => return Ok(None),
    };
    let Ok(mut archive) = ClassArchive::open_zip(path, file) else {
        return Ok(None);
    };
    let class_entries = match read_jar_index_from(&mut archive) {
        Ok(index) => index.class_entries,
        Err(error) if error.is::<ArchiveLimit>() => return Err(error),
        Err(_) => return Ok(None),
    };
    let mut oversized = 0;
    for entry_path in class_entries.values() {
        crate::blocking::checkpoint()?;
        if archive
            .indexed_entry(entry_path)
            .is_ok_and(|entry| entry.size() > max_entry_bytes as u64)
        {
            oversized += 1;
        }
    }
    Ok(Some(oversized))
}

impl MavenIndex {
    pub fn artifact_health(&self, coordinate: &str) -> Result<ArtifactHealth> {
        Self::artifact_health_at(&self.root, coordinate, self.max_source_bytes)
    }

    pub fn artifact_health_at(
        root: &Path,
        coordinate: &str,
        max_source_bytes: usize,
    ) -> Result<ArtifactHealth> {
        let key = parse_exact_coordinate(coordinate)?;
        let coordinate = format!("{}:{}:{}", key.group_id, key.artifact_id, key.version);
        let directory = contained_artifact_path(root, &key, None)?.filter(|path| path.is_dir());
        let Some(directory) = directory else {
            return Ok(ArtifactHealth {
                coordinate,
                found: false,
                snapshot: key.version.ends_with("-SNAPSHOT"),
                files: Vec::new(),
                checksums: Vec::new(),
                last_updated_markers: Vec::new(),
                repository_ids: Vec::new(),
            });
        };

        let mut files = Vec::new();
        let mut checksums = Vec::new();
        let mut last_updated_markers = Vec::new();
        let mut repository_ids = BTreeSet::new();
        for entry in std::fs::read_dir(&directory)
            .with_context(|| format!("cannot inspect local artifact {coordinate}"))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if is_checksum_file(&file_name) {
                checksums.push(file_name);
            } else if file_name.ends_with(".lastUpdated") {
                last_updated_markers.push(file_name);
            } else if file_name == "_remote.repositories" {
                for line in std::fs::read_to_string(entry.path())?.lines() {
                    if line.trim_start().starts_with('#') {
                        continue;
                    }
                    if let Some((_, repository)) = line.split_once('>')
                        && let Some((repository_id, _)) = repository.split_once('=')
                        && !repository_id.trim().is_empty()
                    {
                        repository_ids.insert(repository_id.trim().to_owned());
                    }
                }
            } else if let Some(mut status) = artifact_file_status(&key, &file_name, &entry.path()) {
                if status.kind == "jar"
                    && documented_classifier(status.classifier.as_deref()).is_none()
                {
                    status.skipped_oversized_classes =
                        count_oversized_classes(&entry.path(), max_source_bytes)?;
                }
                files.push(status);
            }
        }
        files.sort();
        checksums.sort();
        last_updated_markers.sort();
        Ok(ArtifactHealth {
            coordinate,
            found: true,
            snapshot: key.version.ends_with("-SNAPSHOT"),
            files,
            checksums,
            last_updated_markers,
            repository_ids: repository_ids.into_iter().collect(),
        })
    }
}
