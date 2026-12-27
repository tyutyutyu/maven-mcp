//! The POM descriptor of one artifact.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{
    MavenIndex, PomCoordinate, PomDependency, PomDescriptor, PomDescriptorLookup, PomExclusion,
    contained_artifact_path, parse_exact_coordinate,
};

impl PomDescriptor {
    fn from_raw(coordinate: String, raw: RawPomProject) -> Self {
        let mut dependencies = convert_dependencies(raw.dependencies);
        let managed = convert_dependencies(raw.dependency_management.dependencies);
        let (mut bom_imports, mut dependency_management): (Vec<_>, Vec<_>) =
            managed.into_iter().partition(|dependency| {
                dependency.r#type.as_deref() == Some("pom")
                    && dependency.scope.as_deref() == Some("import")
            });
        dependencies.sort();
        dependency_management.sort();
        bom_imports.sort();

        Self {
            coordinate,
            group_id: raw.group_id,
            artifact_id: raw.artifact_id,
            version: raw.version,
            packaging: raw.packaging.unwrap_or_else(|| "jar".to_owned()),
            parent: raw.parent.map(|parent| PomCoordinate {
                group_id: Some(parent.group_id),
                artifact_id: parent.artifact_id,
                version: Some(parent.version),
            }),
            properties: crate::redaction::redact_properties(raw.properties),
            dependencies,
            dependency_management,
            bom_imports,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawPomProject {
    group_id: Option<String>,
    #[serde(default)]
    artifact_id: String,
    version: Option<String>,
    packaging: Option<String>,
    parent: Option<RawPomParent>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
    #[serde(default)]
    dependencies: RawPomDependencies,
    #[serde(default)]
    dependency_management: RawPomDependencyManagement,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPomParent {
    group_id: String,
    artifact_id: String,
    version: String,
}

#[derive(Debug, Deserialize, Default)]
struct RawPomDependencies {
    #[serde(rename = "dependency", default)]
    dependencies: Vec<RawPomDependency>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawPomDependencyManagement {
    #[serde(default)]
    dependencies: RawPomDependencies,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPomDependency {
    group_id: String,
    artifact_id: String,
    version: Option<String>,
    #[serde(rename = "type")]
    dependency_type: Option<String>,
    classifier: Option<String>,
    scope: Option<String>,
    optional: Option<String>,
    #[serde(default)]
    exclusions: RawPomExclusions,
}

#[derive(Debug, Deserialize, Default)]
struct RawPomExclusions {
    #[serde(rename = "exclusion", default)]
    exclusions: Vec<RawPomExclusion>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPomExclusion {
    group_id: String,
    artifact_id: String,
}

fn convert_dependencies(raw: RawPomDependencies) -> Vec<PomDependency> {
    raw.dependencies
        .into_iter()
        .map(|dependency| {
            let mut exclusions = dependency
                .exclusions
                .exclusions
                .into_iter()
                .map(|exclusion| PomExclusion {
                    group_id: exclusion.group_id,
                    artifact_id: exclusion.artifact_id,
                })
                .collect::<Vec<_>>();
            exclusions.sort();
            PomDependency {
                group_id: dependency.group_id,
                artifact_id: dependency.artifact_id,
                version: dependency.version,
                r#type: dependency.dependency_type,
                classifier: dependency.classifier,
                scope: dependency.scope,
                optional: dependency.optional.as_deref() == Some("true"),
                exclusions,
            }
        })
        .collect()
}

impl MavenIndex {
    pub fn pom_descriptor(&self, coordinate: &str) -> Result<PomDescriptorLookup> {
        Self::pom_descriptor_at(&self.root, coordinate)
    }

    pub fn pom_descriptor_at(root: &Path, coordinate: &str) -> Result<PomDescriptorLookup> {
        let key = parse_exact_coordinate(coordinate)?;
        let coordinate = format!("{}:{}:{}", key.group_id, key.artifact_id, key.version);
        let pom_name = format!("{}-{}.pom", key.artifact_id, key.version);
        let Some(path) = contained_artifact_path(root, &key, Some(&pom_name))? else {
            return Ok(PomDescriptorLookup {
                coordinate,
                found: false,
                descriptor: None,
            });
        };

        let xml = crate::config::read_bounded_xml(&path).map_err(|error| {
            let operation = if error.is::<quick_xml::Error>() {
                "parse"
            } else {
                "read"
            };
            anyhow::anyhow!("cannot {operation} POM for {coordinate}: {error:#}")
        })?;
        let raw: RawPomProject = quick_xml::de::from_str(&xml)
            .with_context(|| format!("cannot parse POM for {coordinate}"))?;
        let descriptor = PomDescriptor::from_raw(coordinate.clone(), raw);
        Ok(PomDescriptorLookup {
            coordinate,
            found: true,
            descriptor: Some(descriptor),
        })
    }
}
