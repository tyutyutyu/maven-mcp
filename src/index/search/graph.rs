//! Type hierarchy, class reference and provider searches over the indexed facts.

use std::collections::{BTreeSet, HashSet};

use anyhow::Result;

use crate::{
    blocking::Cancelled,
    index::{
        ClassReference, ClassReferenceKind, HierarchyEdge, IndexedClassFacts, IndexedReference,
        JarRecord, MavenIndex, ProviderDescriptorKind, ProviderFact, ReferenceDirection,
        SCAN_CHECKPOINT_INTERVAL, TypeHierarchyMatch, matches_selector, normalize_class_query,
        note_scanned_unit,
    },
};

/// One step of a hierarchy walk: a type and the node it was reached from.
struct HierarchyNode<'a> {
    name: &'a str,
    previous: Option<usize>,
}

/// The type names from the root of the walk down to `nodes[node]`, starting with that node.
fn hierarchy_ancestry<'a, 'n>(
    nodes: &'n [HierarchyNode<'a>],
    node: usize,
) -> impl Iterator<Item = &'a str> + 'n {
    std::iter::successors(Some(&nodes[node]), |node| {
        node.previous.map(|previous| &nodes[previous])
    })
    .map(|node| node.name)
}

/// Position of one reference fact: `jars[jar].class_facts[class].references[reference]`.
/// The derived order is the order in which the facts are scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReferencePosition {
    jar: usize,
    class: usize,
    reference: usize,
}

/// What a class reference search selects.
struct ReferenceFilter<'a> {
    /// The queried class: the target of inbound references, the source of outbound ones.
    class_name: String,
    direction: ReferenceDirection,
    kind: Option<ClassReferenceKind>,
    member_name: Option<&'a str>,
    descriptor: Option<&'a str>,
}

impl ReferenceFilter<'_> {
    /// Whether the references of `class` can match at all.
    fn matches_source(&self, jar: &JarRecord, class: &IndexedClassFacts) -> bool {
        self.direction != ReferenceDirection::Outbound
            || jar
                .fact_string(class.source_class)
                .eq_ignore_ascii_case(&self.class_name)
    }

    fn matches(&self, jar: &JarRecord, reference: &IndexedReference) -> bool {
        (self.direction == ReferenceDirection::Outbound
            || jar
                .fact_string(reference.target_owner)
                .eq_ignore_ascii_case(&self.class_name))
            && self.kind.is_none_or(|expected| reference.kind == expected)
            && self.member_name.is_none_or(|expected| {
                reference
                    .target_name
                    .is_some_and(|name| jar.fact_string(name) == expected)
            })
            && self.descriptor.is_none_or(|expected| {
                reference
                    .target_descriptor
                    .is_some_and(|value| jar.fact_string(value) == expected)
            })
    }
}

impl MavenIndex {
    pub fn search_type_hierarchy(
        &self,
        type_name: &str,
        transitive: bool,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<TypeHierarchyMatch>, Cancelled> {
        let root = normalize_class_query(type_name);
        if root.is_empty() {
            return Ok(Vec::new());
        }
        let limit = self.limit(limit);
        let selected = self
            .jars
            .iter()
            .map(|jar| jar_selector.is_none_or(|selector| matches_selector(jar, selector)))
            .collect::<Vec<_>>();
        // Breadth first; `nodes` is both the queue and the parent links of the paths.
        let mut nodes = vec![HierarchyNode {
            name: &root,
            previous: None,
        }];
        let mut next = 0;
        let mut examined = 0usize;
        let mut walked_parents = HashSet::new();
        let mut hits = Vec::new();
        'walk: while let Some(parent) = nodes.get(next).map(|node| node.name) {
            if next.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                crate::blocking::checkpoint()?;
            }
            // A parent that another path reached before adds no edge.
            let children = self
                .children_by_parent
                .get_key_value(&parent.to_ascii_lowercase())
                .filter(|(name, _)| walked_parents.insert(name.as_str()));
            for edge in children.into_iter().flat_map(|(_, edges)| edges) {
                if examined.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                    crate::blocking::checkpoint()?;
                }
                examined += 1;
                note_scanned_unit();
                let jar = &self.jars[edge.jar];
                let class = &jar.class_facts[edge.class];
                let child = jar.fact_string(class.source_class);
                if hierarchy_ancestry(&nodes, next).any(|node| node == child) {
                    continue;
                }
                if !selected[edge.jar] && !transitive {
                    continue;
                }
                nodes.push(HierarchyNode {
                    name: child,
                    previous: Some(next),
                });
                if selected[edge.jar] {
                    hits.push((*edge, nodes.len() - 1));
                    if hits.len() == limit {
                        break 'walk;
                    }
                }
            }
            if !transitive {
                break;
            }
            next += 1;
        }
        Ok(hits
            .into_iter()
            .map(|(edge, node)| self.hierarchy_match(&nodes, edge, node))
            .collect())
    }

    /// The match that the walk reached through `edge` as `nodes[node]`.
    fn hierarchy_match(
        &self,
        nodes: &[HierarchyNode<'_>],
        edge: HierarchyEdge,
        node: usize,
    ) -> TypeHierarchyMatch {
        let jar = &self.jars[edge.jar];
        let mut path = hierarchy_ancestry(nodes, node)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        path.reverse();
        TypeHierarchyMatch {
            type_name: nodes[node].name.to_owned(),
            jar: self.summary(jar),
            relation: jar.class_facts[edge.class].parents[edge.parent].relation,
            depth: path.len() - 1,
            path,
        }
    }

    // The signature is public API of the index: every argument is an independent input of the
    // `search_class_references` tool, so a parameter struct would only move the list.
    #[allow(clippy::too_many_arguments)]
    pub fn search_class_references(
        &self,
        class_name: &str,
        direction: ReferenceDirection,
        kind: Option<ClassReferenceKind>,
        member_name: Option<&str>,
        descriptor: Option<&str>,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<ClassReference>, Cancelled> {
        let class_name = normalize_class_query(class_name);
        if class_name.is_empty() {
            return Ok(Vec::new());
        }
        let filter = ReferenceFilter {
            class_name,
            direction,
            kind,
            member_name,
            descriptor,
        };
        let mut hits = self.reference_positions(&filter, jar_selector)?;
        crate::blocking::checkpoint()?;
        self.keep_first_references(&mut hits, self.limit(limit));
        Ok(hits
            .into_iter()
            .map(|position| self.class_reference(position))
            .collect())
    }

    /// Every reference fact of the selected binary JARs that `filter` matches, in scan order.
    fn reference_positions(
        &self,
        filter: &ReferenceFilter<'_>,
        jar_selector: Option<&str>,
    ) -> Result<Vec<ReferencePosition>, Cancelled> {
        let mut hits = Vec::new();
        for (jar_index, jar) in self.jars.iter().enumerate().filter(|(_, jar)| {
            !jar.is_source() && jar_selector.is_none_or(|selector| matches_selector(jar, selector))
        }) {
            for (class_index, class) in jar.class_facts.iter().enumerate() {
                if class_index.is_multiple_of(SCAN_CHECKPOINT_INTERVAL) {
                    crate::blocking::checkpoint()?;
                }
                note_scanned_unit();
                if !filter.matches_source(jar, class) {
                    continue;
                }
                let matching = class
                    .references
                    .iter()
                    .enumerate()
                    .filter(|(_, reference)| filter.matches(jar, reference));
                hits.extend(matching.map(|(reference_index, _)| ReferencePosition {
                    jar: jar_index,
                    class: class_index,
                    reference: reference_index,
                }));
            }
        }
        Ok(hits)
    }

    /// Orders `hits` for the result and keeps the first `limit`.
    fn keep_first_references(&self, hits: &mut Vec<ReferencePosition>, limit: usize) {
        let coordinates = self
            .jars
            .iter()
            .map(JarRecord::coordinate)
            .collect::<Vec<_>>();
        let sort_key = |position: &ReferencePosition| {
            let jar = &self.jars[position.jar];
            let class = &jar.class_facts[position.class];
            let reference = &class.references[position.reference];
            (
                coordinates[position.jar].as_str(),
                jar.fact_string(class.source_class),
                jar.fact_string(reference.target_owner),
                reference.kind,
                reference.target_name.map(|name| jar.fact_string(name)),
                reference
                    .target_descriptor
                    .map(|value| jar.fact_string(value)),
            )
        };
        // The position breaks ties, so the order is total and equal keys keep scan order.
        let order = |left: &ReferencePosition, right: &ReferencePosition| {
            sort_key(left)
                .cmp(&sort_key(right))
                .then_with(|| left.cmp(right))
        };
        if hits.len() > limit {
            hits.select_nth_unstable_by(limit, order);
            hits.truncate(limit);
        }
        hits.sort_unstable_by(order);
    }

    fn class_reference(&self, position: ReferencePosition) -> ClassReference {
        let jar = &self.jars[position.jar];
        let class = &jar.class_facts[position.class];
        let reference = &class.references[position.reference];
        let target_owner = jar.fact_string(reference.target_owner);
        ClassReference {
            source_class: jar.fact_string(class.source_class).to_owned(),
            source_jar: self.summary(jar),
            target_owner: target_owner.to_owned(),
            target_name: reference
                .target_name
                .map(|value| jar.fact_string(value).to_owned()),
            target_descriptor: reference
                .target_descriptor
                .map(|value| jar.fact_string(value).to_owned()),
            kind: reference.kind,
            target_artifacts: self.target_artifacts(target_owner),
        }
    }

    pub fn search_providers(
        &self,
        service: Option<&str>,
        provider: Option<&str>,
        descriptor_kind: Option<ProviderDescriptorKind>,
        jar_selector: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<ProviderFact> {
        let mut results = self
            .jars
            .iter()
            .filter(|jar| jar_selector.is_none_or(|selector| matches_selector(jar, selector)))
            .flat_map(|jar| {
                jar.providers
                    .iter()
                    .filter(|fact| {
                        service.is_none_or(|value| fact.service.eq_ignore_ascii_case(value.trim()))
                    })
                    .filter(|fact| {
                        provider.is_none_or(|value| {
                            fact.provider.as_deref().is_some_and(|candidate| {
                                candidate.eq_ignore_ascii_case(value.trim())
                            })
                        })
                    })
                    .filter(|fact| descriptor_kind.is_none_or(|kind| fact.descriptor_kind == kind))
                    .map(|fact| ProviderFact {
                        service: fact.service.clone(),
                        provider: fact.provider.clone(),
                        descriptor_kind: fact.descriptor_kind,
                        entry: fact.entry.clone(),
                        jar: self.summary(jar),
                    })
            })
            .collect::<Vec<_>>();
        results.sort_by(|left, right| {
            (
                &left.jar.coordinate,
                left.descriptor_kind,
                &left.service,
                &left.provider,
                &left.entry,
            )
                .cmp(&(
                    &right.jar.coordinate,
                    right.descriptor_kind,
                    &right.service,
                    &right.provider,
                    &right.entry,
                ))
        });
        results.dedup_by(|left, right| left == right);
        results.truncate(self.limit(limit));
        results
    }

    pub(in crate::index) fn target_artifacts(&self, class_name: &str) -> Vec<String> {
        self.class_locations
            .get(&class_name.to_lowercase())
            .into_iter()
            .flatten()
            .map(|entry| self.jars[entry.jar].coordinate())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}
