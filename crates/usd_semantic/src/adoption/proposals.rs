//! Deterministic bottom-up recurring hierarchy proposal clustering for generic
//! USD selective adoption inspection.

use std::collections::{BTreeMap, BTreeSet};

use openusd::sdf::Path as SdfPath;
use usd_model::HashDigest;

use crate::adoption::inspect::{
    ClosureInventory, PrimWritability, ScalarReadOutcome, read_authored_scalar_value,
};
use crate::adoption::selector::{
    AdoptionSelectorInput, CompiledAdoptionSelector, MAX_WILDCARDS_PER_PATTERN,
};
use crate::adoption::{AdoptionPropertySource, BoundaryProposal, ProposalConfidence};
use crate::profile::enrichment::EnrichmentError;

const STRUCTURAL_SIGNATURE_DOMAIN: &[u8] = b"USDHub generic adoption structural signature v1\0";
const PROPOSAL_ID_DOMAIN: &[u8] = b"USDHub generic adoption proposal id v1\0";
const MAX_SAMPLE_PRIM_PATHS: usize = 8;

struct WritableNodeInfo {
    inventory_idx: usize,
    layer_index: usize,
    authored_prim_path: SdfPath,
    parent_path: String,
    depth: usize,
    type_name: Option<String>,
    custom_attrs: Vec<String>,
    direct_child_nodes: Vec<usize>,
    sig_hash: HashDigest,
    subtree_has_child_custom_attrs: bool,
}

/// Computes deterministic bottom-up boundary proposals from a read-only closure inventory.
pub(super) fn build_bottom_up_proposals(
    inventory: &ClosureInventory,
) -> Result<Vec<BoundaryProposal>, EnrichmentError> {
    let mut nodes: Vec<WritableNodeInfo> = Vec::new();
    let mut node_index_by_path: BTreeMap<String, usize> = BTreeMap::new();

    for (inv_idx, prim) in inventory.prims.iter().enumerate() {
        let PrimWritability::WritableOwned {
            layer_index,
            authored_prim_path,
            ..
        } = &prim.writability
        else {
            continue;
        };

        let custom_attrs: Vec<String> = inventory.layer_attrs_by_prim[*layer_index]
            .get(authored_prim_path)
            .map(|attrs| {
                attrs
                    .iter()
                    .map(|(name, _)| name.clone())
                    .filter(|name| !is_standard_geometry_or_xform_attr(name))
                    .collect()
            })
            .unwrap_or_default();

        let parent_path = prim
            .sdf_path
            .parent()
            .map_or_else(|| "/".to_owned(), |parent| parent.as_str().to_owned());
        let depth = prim.sdf_path.prim_element_count();

        let node_idx = nodes.len();
        node_index_by_path.insert(prim.prim_path.clone(), node_idx);
        nodes.push(WritableNodeInfo {
            inventory_idx: inv_idx,
            layer_index: *layer_index,
            authored_prim_path: authored_prim_path.clone(),
            parent_path,
            depth,
            type_name: prim.type_name.clone(),
            custom_attrs,
            direct_child_nodes: Vec::new(),
            sig_hash: HashDigest::new([0; HashDigest::BYTE_LEN]),
            subtree_has_child_custom_attrs: false,
        });
    }

    // Link direct writable children to their writable parents.
    for child_idx in 0..nodes.len() {
        let parent_path = nodes[child_idx].parent_path.clone();
        if let Some(&parent_idx) = node_index_by_path.get(&parent_path) {
            nodes[parent_idx].direct_child_nodes.push(child_idx);
        }
    }

    // Bottom-up post-order pass: depth descending, lexical prim path tie-break.
    let mut post_order: Vec<usize> = (0..nodes.len()).collect();
    post_order.sort_by(|&left, &right| {
        nodes[right].depth.cmp(&nodes[left].depth).then_with(|| {
            inventory.prims[nodes[left].inventory_idx]
                .prim_path
                .cmp(&inventory.prims[nodes[right].inventory_idx].prim_path)
        })
    });

    for node_idx in post_order {
        let mut child_sigs: Vec<(String, HashDigest)> = nodes[node_idx]
            .direct_child_nodes
            .iter()
            .map(|&child_idx| {
                let ty = nodes[child_idx]
                    .type_name
                    .clone()
                    .unwrap_or_else(|| "<untyped>".to_owned());
                (ty, nodes[child_idx].sig_hash)
            })
            .collect();
        child_sigs.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

        let child_has_attrs = nodes[node_idx].direct_child_nodes.iter().any(|&child_idx| {
            !nodes[child_idx].custom_attrs.is_empty()
                || nodes[child_idx].subtree_has_child_custom_attrs
        });
        nodes[node_idx].subtree_has_child_custom_attrs = child_has_attrs;
        nodes[node_idx].sig_hash = compute_structural_signature(
            nodes[node_idx].type_name.as_deref(),
            &child_sigs,
            &nodes[node_idx].custom_attrs,
        );
    }

    // Pass 1: group recurring sibling structures under the same parent.
    let mut sibling_groups: BTreeMap<(String, Option<String>, HashDigest), Vec<usize>> =
        BTreeMap::new();
    for (node_idx, node) in nodes.iter().enumerate() {
        sibling_groups
            .entry((
                node.parent_path.clone(),
                node.type_name.clone(),
                node.sig_hash,
            ))
            .or_default()
            .push(node_idx);
    }

    let mut recurring_member_nodes: BTreeSet<usize> = BTreeSet::new();
    for members in sibling_groups.values() {
        if members.len() >= 2 {
            recurring_member_nodes.extend(members.iter().copied());
        }
    }

    let mut proposals: Vec<BoundaryProposal> = Vec::new();
    let mut emitted_selectors: BTreeSet<AdoptionSelectorInput> = BTreeSet::new();
    let mut covered_nodes: BTreeSet<usize> = BTreeSet::new();

    for ((parent_path, type_name, _sig), members) in sibling_groups {
        if members.len() < 2 {
            continue;
        }
        // Suppress raw geometry leaf groups with no custom attributes when their parent
        // is already part of a recurring composite group.
        let is_unattributed_geometry_leaf = members.iter().all(|&idx| {
            nodes[idx].direct_child_nodes.is_empty()
                && nodes[idx].custom_attrs.is_empty()
                && is_geometry_prim_type(nodes[idx].type_name.as_deref())
        });
        let parent_is_recurring = node_index_by_path
            .get(&parent_path)
            .is_some_and(|parent_idx| recurring_member_nodes.contains(parent_idx));
        if is_unattributed_geometry_leaf && parent_is_recurring {
            continue;
        }

        let prim_pattern = if parent_path == "/" {
            "/*".to_owned()
        } else {
            format!("{parent_path}/*")
        };
        let selector = AdoptionSelectorInput {
            subtree_root: parent_path.clone(),
            prim_pattern,
            prim_type_filter: type_name.clone(),
        };
        if let Some(proposal) = finalize_proposal(
            inventory,
            &nodes,
            &members,
            selector,
            format!(
                "{} sibling prims under {} share an identical structural signature.",
                members.len(),
                parent_path
            ),
            &mut emitted_selectors,
        )? {
            covered_nodes.extend(members.iter().copied());
            proposals.push(proposal);
        }
    }

    // Pass 2: group recurring structures across different sibling subtrees.
    let mut cross_groups: BTreeMap<(Option<String>, HashDigest), Vec<usize>> = BTreeMap::new();
    for (node_idx, node) in nodes.iter().enumerate() {
        if covered_nodes.contains(&node_idx) {
            continue;
        }
        if node.direct_child_nodes.is_empty() && node.custom_attrs.is_empty() {
            continue;
        }
        cross_groups
            .entry((node.type_name.clone(), node.sig_hash))
            .or_default()
            .push(node_idx);
    }

    for ((type_name, _sig), members) in cross_groups {
        if members.len() < 2 {
            continue;
        }
        let member_paths: Vec<&str> = members
            .iter()
            .map(|&idx| inventory.prims[nodes[idx].inventory_idx].prim_path.as_str())
            .collect();
        let lca = lowest_common_ancestor(&member_paths);
        let lca_depth = if lca == "/" {
            0
        } else {
            lca[1..].split('/').count()
        };
        let depths: BTreeSet<usize> = members
            .iter()
            .map(|&idx| nodes[idx].depth.saturating_sub(lca_depth))
            .collect();
        let pattern = if depths.len() == 1 {
            let delta = *depths.iter().next().unwrap_or(&1);
            if delta >= 1 && delta <= MAX_WILDCARDS_PER_PATTERN {
                let wildcards = vec!["*"; delta].join("/");
                if lca == "/" {
                    format!("/{wildcards}")
                } else {
                    format!("{lca}/{wildcards}")
                }
            } else if lca == "/" {
                "/**".to_owned()
            } else {
                format!("{lca}/**")
            }
        } else if lca == "/" {
            "/**".to_owned()
        } else {
            format!("{lca}/**")
        };

        let selector = AdoptionSelectorInput {
            subtree_root: lca.clone(),
            prim_pattern: pattern,
            prim_type_filter: type_name.clone(),
        };
        if let Some(proposal) = finalize_proposal(
            inventory,
            &nodes,
            &members,
            selector,
            format!(
                "{} prims across subtrees under {} share an identical structural signature.",
                members.len(),
                lca
            ),
            &mut emitted_selectors,
        )? {
            covered_nodes.extend(members.iter().copied());
            proposals.push(proposal);
        }
    }

    // Pass 3: surface distinct single-occurrence prims carrying custom attributes as Uncertain.
    for (node_idx, node) in nodes.iter().enumerate() {
        if covered_nodes.contains(&node_idx) || node.custom_attrs.is_empty() {
            continue;
        }
        let prim_path = inventory.prims[node.inventory_idx].prim_path.clone();
        let selector = AdoptionSelectorInput {
            subtree_root: prim_path.clone(),
            prim_pattern: prim_path.clone(),
            prim_type_filter: node.type_name.clone(),
        };
        if let Some(proposal) = finalize_proposal(
            inventory,
            &nodes,
            &[node_idx],
            selector,
            format!(
                "Single writable prim at {prim_path} carries {} authored custom attribute(s).",
                node.custom_attrs.len()
            ),
            &mut emitted_selectors,
        )? {
            proposals.push(proposal);
        }
    }

    proposals.sort_by(|left, right| {
        confidence_rank(left.confidence)
            .cmp(&confidence_rank(right.confidence))
            .then_with(|| right.matched_prim_count.cmp(&left.matched_prim_count))
            .then_with(|| {
                left.suggested_selector
                    .prim_pattern
                    .cmp(&right.suggested_selector.prim_pattern)
            })
            .then_with(|| left.proposal_id.cmp(&right.proposal_id))
    });

    Ok(proposals)
}

fn finalize_proposal(
    inventory: &ClosureInventory,
    nodes: &[WritableNodeInfo],
    members: &[usize],
    selector: AdoptionSelectorInput,
    recurrence_evidence: String,
    emitted_selectors: &mut BTreeSet<AdoptionSelectorInput>,
) -> Result<Option<BoundaryProposal>, EnrichmentError> {
    if !emitted_selectors.insert(selector.clone()) {
        return Ok(None);
    }
    let Ok(compiled) = CompiledAdoptionSelector::compile(0, &selector) else {
        return Ok(None);
    };

    let matched_writable_nodes: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            let prim = &inventory.prims[node.inventory_idx];
            compiled.matches(&prim.prim_path, prim.type_name.as_deref())
        })
        .map(|(idx, _)| idx)
        .collect();
    if matched_writable_nodes.is_empty() {
        return Ok(None);
    }

    let mut sample_prim_paths: Vec<String> = matched_writable_nodes
        .iter()
        .map(|&idx| inventory.prims[nodes[idx].inventory_idx].prim_path.clone())
        .collect();
    sample_prim_paths.sort();
    let matched_prim_count = sample_prim_paths.len() as u64;
    sample_prim_paths.truncate(MAX_SAMPLE_PRIM_PATHS);

    let (recommended_id_properties, has_unique_authored_attr) =
        compute_recommended_id_properties(inventory, nodes, &matched_writable_nodes)?;

    let mut evidence: Vec<String> = vec![recurrence_evidence];
    let sample_node = &nodes[members[0]];
    if !sample_node.direct_child_nodes.is_empty() {
        evidence.push(format!(
            "Each matched prim contains {} direct writable child prim(s).",
            sample_node.direct_child_nodes.len()
        ));
    }
    if !sample_node.custom_attrs.is_empty() {
        evidence.push(format!(
            "Matched prims author custom attribute(s): {}.",
            sample_node.custom_attrs.join(", ")
        ));
    }
    if has_unique_authored_attr {
        evidence.push(
            "At least one authored attribute has unique non-empty values across all matched prims."
                .to_owned(),
        );
    }

    let mut uncertainty_notes: Vec<String> = Vec::new();
    let any_child_custom_attrs = matched_writable_nodes
        .iter()
        .any(|&idx| nodes[idx].subtree_has_child_custom_attrs);
    if members.len() == 1 {
        uncertainty_notes.push(
            "Only 1 prim matches this structure; recurring-structure evidence is unavailable."
                .to_owned(),
        );
    }
    if any_child_custom_attrs {
        uncertainty_notes.push(
            "Matched prims contain descendant prims with authored custom attributes; confirm whether this level or a deeper descendant represents the engineering entity boundary."
                .to_owned(),
        );
    }
    if matched_writable_nodes.len() > members.len() {
        uncertainty_notes.push(format!(
            "The suggested pattern matches {} prims including {} sibling(s) with a different internal structure.",
            matched_writable_nodes.len(),
            matched_writable_nodes.len() - members.len()
        ));
    }
    if !has_unique_authored_attr {
        uncertainty_notes.push(
            "No authored attribute is unique across all matched prims; verify an upstream identifier or confirm whether prim names are appropriate."
                .to_owned(),
        );
    }

    let confidence = if members.len() == 1 || matched_writable_nodes.len() > members.len() {
        ProposalConfidence::Uncertain
    } else if has_unique_authored_attr && !any_child_custom_attrs {
        ProposalConfidence::High
    } else {
        ProposalConfidence::Medium
    };

    let type_label = selector.prim_type_filter.as_deref().unwrap_or("any type");
    let label = format!("{} ({type_label})", selector.prim_pattern);
    let structural_summary = format!(
        "{matched_prim_count} {type_label} prim(s) with {} direct child(ren) and {} custom attribute(s)",
        sample_node.direct_child_nodes.len(),
        sample_node.custom_attrs.len()
    );
    let proposal_id = compute_proposal_id(&selector);

    Ok(Some(BoundaryProposal {
        proposal_id,
        label,
        suggested_selector: selector,
        matched_prim_count,
        sample_prim_paths,
        structural_summary,
        evidence,
        uncertainty_notes,
        confidence,
        recommended_id_properties,
    }))
}

fn compute_recommended_id_properties(
    inventory: &ClosureInventory,
    nodes: &[WritableNodeInfo],
    matched_nodes: &[usize],
) -> Result<(Vec<AdoptionPropertySource>, bool), EnrichmentError> {
    let mut candidate_attr_names: BTreeSet<String> = BTreeSet::new();
    for &node_idx in matched_nodes {
        let node = &nodes[node_idx];
        if let Some(attrs) =
            inventory.layer_attrs_by_prim[node.layer_index].get(&node.authored_prim_path)
        {
            for (name, _) in attrs {
                if !is_standard_geometry_or_xform_attr(name) {
                    candidate_attr_names.insert(name.clone());
                }
            }
        }
    }

    let mut recommended: Vec<AdoptionPropertySource> = Vec::new();
    for attr_name in candidate_attr_names {
        let mut seen_values: BTreeSet<String> = BTreeSet::new();
        let mut all_valid_and_unique = true;

        for &node_idx in matched_nodes {
            let node = &nodes[node_idx];
            let (target, layer) = &inventory.opened_layers[node.layer_index];
            let Ok(attr_path) = node.authored_prim_path.append_property(attr_name.as_str()) else {
                all_valid_and_unique = false;
                break;
            };
            match read_authored_scalar_value(target, layer.data(), &attr_path, false)? {
                ScalarReadOutcome::Valid(val) => {
                    if !seen_values.insert(val) {
                        all_valid_and_unique = false;
                        break;
                    }
                }
                _ => {
                    all_valid_and_unique = false;
                    break;
                }
            }
        }

        if all_valid_and_unique {
            recommended.push(AdoptionPropertySource::Attribute { name: attr_name });
        }
    }

    let has_unique_authored_attr = !recommended.is_empty();

    let mut seen_names: BTreeSet<&str> = BTreeSet::new();
    let mut all_names_unique = !matched_nodes.is_empty();
    for &node_idx in matched_nodes {
        let Some(name) = nodes[node_idx].authored_prim_path.name() else {
            all_names_unique = false;
            break;
        };
        if !seen_names.insert(name) {
            all_names_unique = false;
            break;
        }
    }
    if all_names_unique {
        recommended.push(AdoptionPropertySource::PrimName);
    }

    Ok((recommended, has_unique_authored_attr))
}

fn compute_structural_signature(
    type_name: Option<&str>,
    sorted_children: &[(String, HashDigest)],
    custom_attrs: &[String],
) -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(STRUCTURAL_SIGNATURE_DOMAIN);
    feed_str(&mut hasher, type_name.unwrap_or(""));
    hasher.update(&(sorted_children.len() as u64).to_le_bytes());
    for (child_ty, child_sig) in sorted_children {
        feed_str(&mut hasher, child_ty);
        hasher.update(child_sig.as_bytes());
    }
    hasher.update(&(custom_attrs.len() as u64).to_le_bytes());
    for attr in custom_attrs {
        feed_str(&mut hasher, attr);
    }
    HashDigest::new(*hasher.finalize().as_bytes())
}

fn compute_proposal_id(selector: &AdoptionSelectorInput) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PROPOSAL_ID_DOMAIN);
    feed_str(&mut hasher, &selector.subtree_root);
    feed_str(&mut hasher, &selector.prim_pattern);
    feed_str(
        &mut hasher,
        selector.prim_type_filter.as_deref().unwrap_or(""),
    );
    let digest = HashDigest::new(*hasher.finalize().as_bytes());
    format!("proposal-{}", &digest.to_hex()[..16])
}

fn feed_str(hasher: &mut blake3::Hasher, text: &str) {
    hasher.update(&(text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
}

fn lowest_common_ancestor(paths: &[&str]) -> String {
    let Some((first, rest)) = paths.split_first() else {
        return "/".to_owned();
    };
    let mut prefix: Vec<&str> = first
        .strip_prefix('/')
        .unwrap_or(first)
        .split('/')
        .collect();
    // Exclude the leaf itself so the LCA is an ancestor directory.
    if !prefix.is_empty() {
        prefix.pop();
    }
    for path in rest {
        let segs: Vec<&str> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
        let common = prefix
            .iter()
            .zip(&segs)
            .take_while(|(left, right)| left == right)
            .count();
        prefix.truncate(common);
        if prefix.is_empty() {
            return "/".to_owned();
        }
    }
    if prefix.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", prefix.join("/"))
    }
}

fn confidence_rank(confidence: ProposalConfidence) -> u8 {
    match confidence {
        ProposalConfidence::High => 0,
        ProposalConfidence::Medium => 1,
        ProposalConfidence::Uncertain => 2,
    }
}

fn is_standard_geometry_or_xform_attr(name: &str) -> bool {
    name.starts_with("xformOp:")
        || name.starts_with("primvars:")
        || matches!(
            name,
            "xformOpOrder"
                | "points"
                | "faceVertexCounts"
                | "faceVertexIndices"
                | "normals"
                | "extent"
                | "visibility"
                | "purpose"
                | "doubleSided"
                | "orientation"
                | "subdivisionScheme"
                | "proxyPrim"
                | "size"
                | "radius"
                | "height"
                | "axis"
        )
}

fn is_geometry_prim_type(type_name: Option<&str>) -> bool {
    matches!(
        type_name,
        Some(
            "Mesh" | "Cube" | "Sphere" | "Cylinder" | "Cone" | "Capsule" | "BasisCurves" | "Points"
        )
    )
}
