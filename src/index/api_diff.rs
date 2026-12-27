//! Comparison of the public and protected class API of two artifact versions.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;

use super::{
    ApiChange, ApiChangeKind, ArchiveBudget, ArchiveLimit, ArtifactApiDiff, ArtifactKey,
    ClassApiChange, ClassArchive, ClassDescription, ClassMemberDescription, JarFacts, JarIdentity,
    JarRecord, MavenIndex, exact_binary_jar_path, parse_exact_coordinate, preflight_archive,
    read_class_description_from, read_jar_index_from, relative_slash_path,
};
use crate::blocking::Cancelled;

/// Reads the public and protected classes of one repository JAR through a single archive handle, under
/// the shared archive budget and the multi-release class selection of the index.
pub(super) fn public_class_api(
    root: &Path,
    path: &Path,
    key: ArtifactKey,
    budget: &mut ArchiveBudget,
    max_source_bytes: usize,
) -> Result<BTreeMap<String, ClassDescription>> {
    // The ZIP reader accepts archives the preflight cannot verify (the indexer skips them),
    // so any preflight failure is an error: no archive is read outside the budget.
    let cancel = crate::blocking::current_token();
    let file = preflight_archive(path, budget, &cancel).map_err(|error| {
        if error.is::<ArchiveLimit>() || error.is::<Cancelled>() {
            error
        } else {
            error.context("invalid ZIP/JAR")
        }
    })?;
    let mut archive = ClassArchive::open_zip(path, file)?;
    archive.limit_to(path, budget);
    let index = read_jar_index_from(&mut archive)?;
    let identity = JarIdentity {
        key,
        classifier: None,
        relative_path: relative_slash_path(root, path),
    };
    let jar = JarRecord::new(path, identity, index, JarFacts::default());
    let mut api = BTreeMap::new();
    for class_name in &jar.classes {
        crate::blocking::checkpoint()?;
        let description = read_class_description_from(
            &mut archive,
            &jar,
            jar.summary(),
            class_name,
            max_source_bytes,
            false,
        )?;
        if is_api_visibility(&description.visibility) {
            api.insert(description.class_name.clone(), description);
        }
    }
    budget.charge_inflated(&archive);
    Ok(api)
}

fn is_api_visibility(visibility: &str) -> bool {
    matches!(visibility, "public" | "protected")
}

/// The identity of an API member: its spelling by kind, name and descriptor, and whether it
/// is a constructor, which is spelled like a method that is named after its class.
type ApiMemberKey = (String, bool);

/// The public and protected members of a class.
fn api_members(description: &ClassDescription) -> BTreeMap<ApiMemberKey, &ClassMemberDescription> {
    let method_key = |member: &ClassMemberDescription, is_constructor| {
        let spelling = format!("method:{}{}", member.name, member.descriptor);
        (spelling, is_constructor)
    };
    let constructors = description
        .constructors
        .iter()
        .map(|member| (method_key(member, true), member));
    let methods = description
        .methods
        .iter()
        .map(|member| (method_key(member, false), member));
    let fields = description.fields.iter().map(|member| {
        let spelling = format!("field:{}:{}", member.name, member.descriptor);
        ((spelling, false), member)
    });
    constructors
        .chain(methods)
        .chain(fields)
        .filter(|(_, member)| is_api_visibility(&member.visibility))
        .collect()
}

/// The modifiers that are part of the API contract: visibility, `static`, `final`, `abstract`.
fn api_modifiers(visibility: &str, modifiers: &[String]) -> Vec<String> {
    std::iter::once(visibility)
        .chain(
            modifiers
                .iter()
                .map(String::as_str)
                .filter(|modifier| matches!(*modifier, "static" | "final" | "abstract")),
        )
        .map(str::to_owned)
        .collect()
}

/// Changes of a class and of its members that exist in both versions, in a deterministic
/// order: the class first, then the members by key.
fn api_changes(
    previous: &ClassDescription,
    current: &ClassDescription,
    previous_members: &BTreeMap<ApiMemberKey, &ClassMemberDescription>,
    current_members: &BTreeMap<ApiMemberKey, &ClassMemberDescription>,
) -> Vec<ApiChange> {
    let mut changes = Vec::new();
    let mut compare = |change_kind, member: Option<&str>, previous: Vec<String>, current| {
        if previous != current {
            changes.push(ApiChange {
                change_kind,
                member: member.map(str::to_owned),
                previous,
                current,
            });
        }
    };
    compare(
        ApiChangeKind::ClassModifiersChanged,
        None,
        api_modifiers(&previous.visibility, &previous.modifiers),
        api_modifiers(&current.visibility, &current.modifiers),
    );
    compare(
        ApiChangeKind::PermittedSubclassesChanged,
        None,
        previous.permitted_subclasses.clone(),
        current.permitted_subclasses.clone(),
    );
    for (key, previous_member) in previous_members {
        let Some(current_member) = current_members.get(key) else {
            continue;
        };
        // A bridge method is a compiler artifact without a declaration of its own.
        if [previous_member, current_member]
            .iter()
            .any(|member| member.modifiers.iter().any(|modifier| modifier == "bridge"))
        {
            continue;
        }
        compare(
            ApiChangeKind::MemberModifiersChanged,
            Some(&key.0),
            api_modifiers(&previous_member.visibility, &previous_member.modifiers),
            api_modifiers(&current_member.visibility, &current_member.modifiers),
        );
        compare(
            ApiChangeKind::ThrowsChanged,
            Some(&key.0),
            previous_member.throws.clone(),
            current_member.throws.clone(),
        );
    }
    changes
}

/// The keys of `map` that `other` does not have, in key order.
fn names_only_in<T>(map: &BTreeMap<String, T>, other: &BTreeMap<String, T>) -> Vec<String> {
    map.keys()
        .filter(|name| !other.contains_key(*name))
        .cloned()
        .collect()
}

/// The spellings of the members of `members` that `other` does not have, in key order.
fn members_only_in(
    members: &BTreeMap<ApiMemberKey, &ClassMemberDescription>,
    other: &BTreeMap<ApiMemberKey, &ClassMemberDescription>,
) -> Vec<String> {
    members
        .keys()
        .filter(|member| !other.contains_key(*member))
        .map(|(member, _)| member.clone())
        .collect()
}

/// How the API of a class that exists in both versions changed; `None` when it did not.
fn class_api_change(
    class_name: &str,
    previous: &ClassDescription,
    current: &ClassDescription,
) -> Option<ClassApiChange> {
    let previous_members = api_members(previous);
    let current_members = api_members(current);
    let added_members = members_only_in(&current_members, &previous_members);
    let removed_members = members_only_in(&previous_members, &current_members);
    let previous_interfaces = previous.interfaces.iter().collect::<BTreeSet<_>>();
    let current_interfaces = current.interfaces.iter().collect::<BTreeSet<_>>();
    let added_interfaces = current_interfaces
        .difference(&previous_interfaces)
        .map(|interface| (*interface).clone())
        .collect::<Vec<_>>();
    let removed_interfaces = previous_interfaces
        .difference(&current_interfaces)
        .map(|interface| (*interface).clone())
        .collect::<Vec<_>>();
    let changes = api_changes(previous, current, &previous_members, &current_members);
    if added_members.is_empty()
        && removed_members.is_empty()
        && added_interfaces.is_empty()
        && removed_interfaces.is_empty()
        && changes.is_empty()
        && previous.super_class == current.super_class
    {
        return None;
    }
    Some(ClassApiChange {
        class_name: class_name.to_owned(),
        added_members,
        removed_members,
        previous_super_class: previous.super_class.clone(),
        current_super_class: current.super_class.clone(),
        added_interfaces,
        removed_interfaces,
        changes,
    })
}

impl MavenIndex {
    /// Compares the public and protected class API of two exact binary JAR versions read
    /// directly from the repository `root`. Only those two files are opened, so neither
    /// version needs to be on a project classpath or in any index.
    pub fn compare_artifact_api_at(
        root: &Path,
        max_source_bytes: usize,
        group_id: &str,
        artifact_id: &str,
        previous_version: &str,
        current_version: &str,
    ) -> Result<ArtifactApiDiff> {
        let previous_coordinate = format!("{group_id}:{artifact_id}:{previous_version}");
        let current_coordinate = format!("{group_id}:{artifact_id}:{current_version}");
        let previous_key = parse_exact_coordinate(&previous_coordinate)?;
        let current_key = parse_exact_coordinate(&current_coordinate)?;
        let previous_path = exact_binary_jar_path(root, &previous_key)?;
        let current_path = exact_binary_jar_path(root, &current_key)?;
        let mut budget = ArchiveBudget::configured();
        let previous_api = public_class_api(
            root,
            &previous_path,
            previous_key,
            &mut budget,
            max_source_bytes,
        )?;
        let current_api = public_class_api(
            root,
            &current_path,
            current_key,
            &mut budget,
            max_source_bytes,
        )?;

        Ok(ArtifactApiDiff {
            group_id: group_id.to_owned(),
            artifact_id: artifact_id.to_owned(),
            previous_version: previous_version.to_owned(),
            current_version: current_version.to_owned(),
            added_classes: names_only_in(&current_api, &previous_api),
            removed_classes: names_only_in(&previous_api, &current_api),
            changed_classes: previous_api
                .iter()
                .filter_map(|(class_name, previous_class)| {
                    let current_class = current_api.get(class_name)?;
                    class_api_change(class_name, previous_class, current_class)
                })
                .collect(),
        })
    }
}
