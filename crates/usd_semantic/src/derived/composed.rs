//! Pass 3: composed physical occurrence extraction, placement-chain keys,
//! engineering binding resolution, runtime occurrence mapping, and composed
//! dependency edges.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use openusd::sdf::{FieldKey, Path as SdfPath};
use openusd::usd::{Prim, Stage};
use openusd::vt::Value;
use openusd_schemas::geom::XformCache;
use usd_model::{
    DependencyEdge, DependencyEdgeKind, DependencyNodeRef, EdgeProvenance, EngineeringEntityKey,
    EngineeringRole, ExtractionDiagnostic, OccurrenceEngineeringBinding, PhysicalOccurrenceKey,
    PhysicalOccurrenceRecord, RuntimeOccurrenceRef, TransformSignature,
};

use crate::config::SemanticConfig;
use crate::derived::authored::AuthoredExtraction;
use crate::derived::authored_edges::material_binding_purpose;
use crate::derived::engineering::EngineeringExtraction;
use crate::derived::value::decode_text_value;
use crate::derived::{DerivedExtractionInput, PLACEHOLDER_DIGEST, ParticipatingLayers};
use crate::geometry::extract_geometry;
use crate::transform::{
    compute_world_transform_matrix, extract_transform, transform_signature_from_matrix,
};

const BIND_MATERIAL_AS_FIELD: &str = "bindMaterialAs";
const POINT_INSTANCER_TYPE: &str = "PointInstancer";

pub(super) struct ComposedPassContext<'a> {
    pub(super) stage: &'a Stage,
    pub(super) layers: &'a ParticipatingLayers,
    pub(super) traversed_paths: &'a [SdfPath],
    pub(super) authored: &'a AuthoredExtraction,
    pub(super) engineering: &'a EngineeringExtraction,
    pub(super) input: &'a DerivedExtractionInput<'a>,
    pub(super) config: &'a SemanticConfig,
}

pub(super) fn extract_physical_occurrences(
    ctx: &ComposedPassContext<'_>,
    dependencies: &mut Vec<DependencyEdge>,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<BTreeMap<PhysicalOccurrenceKey, PhysicalOccurrenceRecord>> {
    let mut xform_cache = XformCache::default();
    let mut occurrences: BTreeMap<PhysicalOccurrenceKey, PhysicalOccurrenceRecord> =
        BTreeMap::new();
    let mut occ_key_by_prim_path: BTreeMap<String, PhysicalOccurrenceKey> = BTreeMap::new();
    let mut effective_owner_by_prim: BTreeMap<String, Option<EngineeringEntityKey>> =
        BTreeMap::new();
    let mut placement_boundaries: BTreeSet<String> = BTreeSet::new();
    let mut valid_prim_paths: Vec<SdfPath> = Vec::new();

    for path in ctx.traversed_paths {
        if path.is_abs_root() {
            continue;
        }
        let prim = ctx
            .stage
            .prim(path.clone())
            .with_context(|| format!("opening composed prim '{}'", path.as_str()))?;
        if prim.is_prototype()? || prim.is_in_prototype()? {
            continue;
        }

        let prim_path = path.as_str().to_owned();
        let is_instance = prim.is_instance()?;
        let is_instance_proxy = prim.is_instance_proxy()?;
        let prototype_path = prim.prototype()?.map(|proto| proto.as_str().to_owned());

        let stack = prim
            .prim_stack()
            .with_context(|| format!("reading prim_stack for '{prim_path}'"))?;

        if is_placement_boundary(is_instance, &stack)? {
            placement_boundaries.insert(prim_path.clone());
        }

        let placement_chain =
            build_placement_chain(&ctx.input.placement_prefix, path, &placement_boundaries);
        let occ_key =
            PhysicalOccurrenceKey::try_new(placement_chain.clone(), prim_path.clone(), None)
                .with_context(|| format!("constructing PhysicalOccurrenceKey for '{prim_path}'"))?;

        let parent_owner = path
            .parent()
            .filter(|parent| !parent.is_abs_root())
            .and_then(|parent| effective_owner_by_prim.get(parent.as_str()))
            .cloned()
            .flatten();

        let (binding, owning_engineering_key, type_key, propagated_owner) = resolve_binding(
            ctx.layers,
            &stack,
            ctx.authored,
            ctx.engineering,
            parent_owner,
        );
        effective_owner_by_prim.insert(prim_path.clone(), propagated_owner);

        let local_transform = extract_transform(ctx.stage, path, ctx.config)
            .with_context(|| format!("extracting local transform for '{prim_path}'"))?;
        let world_matrix = compute_world_transform_matrix(&mut xform_cache, ctx.stage, path)
            .with_context(|| format!("computing world transform for '{prim_path}'"))?;
        let world_transform = transform_signature_from_matrix(world_matrix, ctx.config);
        let geometry = extract_geometry(ctx.stage, path, ctx.config)
            .with_context(|| format!("extracting geometry signature for '{prim_path}'"))?;

        let runtime_occurrences = resolve_runtime_occurrences(&prim_path, ctx.input);

        if let OccurrenceEngineeringBinding::VerifiedInstance { key } = &binding {
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::Engineering { key: key.clone() },
                target: DependencyNodeRef::PhysicalOccurrence {
                    key: occ_key.clone(),
                },
                kind: DependencyEdgeKind::InstanceToOccurrence,
                provenance: EdgeProvenance::Composed {
                    stage_path: prim_path.clone(),
                },
            });
        }

        if let Some(parent_path) = path.parent()
            && !parent_path.is_abs_root()
            && let Some(parent_occ_key) = occ_key_by_prim_path.get(parent_path.as_str())
        {
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::PhysicalOccurrence {
                    key: parent_occ_key.clone(),
                },
                target: DependencyNodeRef::PhysicalOccurrence {
                    key: occ_key.clone(),
                },
                kind: DependencyEdgeKind::ParentChild,
                provenance: EdgeProvenance::Composed {
                    stage_path: prim_path.clone(),
                },
            });
        }

        occurrences.insert(
            occ_key.clone(),
            PhysicalOccurrenceRecord {
                key: occ_key.clone(),
                prim_path: prim_path.clone(),
                binding,
                owning_engineering_key: owning_engineering_key.clone(),
                type_key,
                prototype_path,
                is_instance,
                is_instance_proxy,
                local_transform: local_transform.clone(),
                world_transform: world_transform.clone(),
                geometry,
                runtime_occurrences,
                signature: PLACEHOLDER_DIGEST,
            },
        );
        occ_key_by_prim_path.insert(prim_path.clone(), occ_key.clone());
        valid_prim_paths.push(path.clone());

        if prim
            .type_name()?
            .is_some_and(|name| name.as_str() == POINT_INSTANCER_TYPE)
        {
            let instancer_ctx = PointInstancerContext {
                prim: &prim,
                prim_path: &prim_path,
                instancer_occ_key: &occ_key,
                placement_chain: &placement_chain,
                owning_engineering_key: &owning_engineering_key,
                local_transform: &local_transform,
                world_transform: &world_transform,
            };
            emit_point_instancer_occurrences(&instancer_ctx, &mut occurrences, dependencies)?;
        }
    }

    for path in &valid_prim_paths {
        let prim = ctx.stage.prim(path.clone()).with_context(|| {
            format!("re-opening prim '{}' for relationship edges", path.as_str())
        })?;
        let Some(source_occ_key) = occ_key_by_prim_path.get(path.as_str()) else {
            continue;
        };
        emit_composed_relationship_edges(
            ctx.stage,
            &prim,
            source_occ_key,
            &occ_key_by_prim_path,
            dependencies,
            diagnostics,
        )?;
    }

    Ok(occurrences)
}

fn is_placement_boundary(is_instance: bool, stack: &[openusd::usd::SpecSite]) -> Result<bool> {
    if is_instance {
        return Ok(true);
    }
    for site in stack {
        let guard = site
            .layer
            .try_borrow()
            .with_context(|| format!("borrowing layer '{}'", site.layer.identifier()))?;
        let data = guard.data();
        if data.has_field(&site.path, FieldKey::References.as_str())
            || data.has_field(&site.path, FieldKey::Payload.as_str())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn build_placement_chain(
    placement_prefix: &[String],
    path: &SdfPath,
    placement_boundaries: &BTreeSet<String>,
) -> Vec<String> {
    let mut chain = placement_prefix.to_vec();
    let mut ancestors: Vec<String> = path
        .ancestors_below_root()
        .map(|ancestor| ancestor.as_str().to_owned())
        .collect();
    // `ancestors_below_root` yields nearest first; reverse to root-to-leaf order.
    ancestors.reverse();
    for ancestor in ancestors {
        if placement_boundaries.contains(&ancestor) {
            chain.push(ancestor);
        }
    }
    chain
}

fn resolve_binding(
    layers: &ParticipatingLayers,
    stack: &[openusd::usd::SpecSite],
    authored: &AuthoredExtraction,
    engineering: &EngineeringExtraction,
    parent_owner: Option<EngineeringEntityKey>,
) -> (
    OccurrenceEngineeringBinding,
    Option<EngineeringEntityKey>,
    Option<EngineeringEntityKey>,
    Option<EngineeringEntityKey>,
) {
    for site in stack {
        let Some(logical_id) = layers.logical_id_for(site.layer.identifier()) else {
            continue;
        };
        let exact_path = site.path.as_str().to_owned();
        let stripped_path = site.path.strip_variant_selections().as_str().to_owned();

        let matched = authored
            .authored_identities_by_origin
            .get(&(logical_id.to_owned(), exact_path))
            .or_else(|| {
                authored
                    .authored_identities_by_origin
                    .get(&(logical_id.to_owned(), stripped_path))
            });

        if let Some(key) = matched {
            if let Some(reason) = authored.colliding_keys.get(key) {
                return (
                    OccurrenceEngineeringBinding::UnresolvedCollision {
                        conflicting_key: key.clone(),
                        reason: reason.clone(),
                    },
                    None,
                    None,
                    None,
                );
            }
            return match key.role() {
                EngineeringRole::Instance => {
                    let type_key = engineering
                        .engineering_entities
                        .get(key)
                        .and_then(|record| record.type_key.clone());
                    (
                        OccurrenceEngineeringBinding::VerifiedInstance { key: key.clone() },
                        Some(key.clone()),
                        type_key,
                        Some(key.clone()),
                    )
                }
                EngineeringRole::Type => (
                    OccurrenceEngineeringBinding::VerifiedType { key: key.clone() },
                    None,
                    Some(key.clone()),
                    None,
                ),
            };
        }
    }

    (
        OccurrenceEngineeringBinding::GenericTechnical,
        parent_owner.clone(),
        None,
        parent_owner,
    )
}

fn resolve_runtime_occurrences(
    prim_path: &str,
    input: &DerivedExtractionInput<'_>,
) -> Vec<RuntimeOccurrenceRef> {
    let mut refs: Vec<RuntimeOccurrenceRef> = Vec::new();
    if let Some(bindings) = input.runtime_occurrence_bindings.get(prim_path)
        && !bindings.is_empty()
    {
        refs.extend(bindings.iter().cloned());
    }

    let mut matched_scene_member = false;
    for (member_id, member_prim_path) in &input.scene_member_paths {
        if let Some(local_prim_path) = member_relative_prim_path(prim_path, member_prim_path) {
            matched_scene_member = true;
            refs.push(RuntimeOccurrenceRef::SceneMember {
                member_id: member_id.clone(),
                local_prim_path: local_prim_path.to_owned(),
            });
        }
    }

    if matched_scene_member || refs.is_empty() {
        refs.push(RuntimeOccurrenceRef::PrimPath {
            prim_path: prim_path.to_owned(),
        });
    }

    refs.sort();
    refs.dedup();
    refs
}

fn member_relative_prim_path<'a>(prim_path: &'a str, member_prim_path: &str) -> Option<&'a str> {
    let member_root = member_prim_path.trim_end_matches('/');
    if member_root.is_empty() {
        return None;
    }
    if prim_path == member_root {
        return Some("/");
    }
    let suffix = prim_path.strip_prefix(member_root)?;
    suffix.starts_with('/').then_some(suffix)
}

struct PointInstancerContext<'a> {
    prim: &'a Prim,
    prim_path: &'a str,
    instancer_occ_key: &'a PhysicalOccurrenceKey,
    placement_chain: &'a [String],
    owning_engineering_key: &'a Option<EngineeringEntityKey>,
    local_transform: &'a TransformSignature,
    world_transform: &'a TransformSignature,
}

fn emit_point_instancer_occurrences(
    ctx: &PointInstancerContext<'_>,
    occurrences: &mut BTreeMap<PhysicalOccurrenceKey, PhysicalOccurrenceRecord>,
    dependencies: &mut Vec<DependencyEdge>,
) -> Result<()> {
    let Some(Value::IntVec(proto_indices)) = ctx.prim.attribute("protoIndices").get::<Value>()?
    else {
        return Ok(());
    };
    let ids = match ctx.prim.attribute("ids").get::<Value>()? {
        Some(Value::Int64Vec(values)) => Some(values),
        _ => None,
    };

    for index in 0..proto_indices.len() {
        let instance_index = u32::try_from(index)
            .with_context(|| format!("point instance index {index} exceeds u32"))?;
        let authored_id = ids.as_ref().and_then(|values| values.get(index).copied());
        let point_instance_id =
            Some(authored_id.unwrap_or_else(|| i64::try_from(index).unwrap_or(i64::MAX)));
        let key = PhysicalOccurrenceKey::try_new(
            ctx.placement_chain.to_vec(),
            ctx.prim_path.to_owned(),
            point_instance_id,
        )
        .with_context(|| {
            format!(
                "constructing PointInstancer occurrence key for '{}' index={instance_index}",
                ctx.prim_path
            )
        })?;
        occurrences
            .entry(key.clone())
            .or_insert_with(|| PhysicalOccurrenceRecord {
                key: key.clone(),
                prim_path: ctx.prim_path.to_owned(),
                binding: OccurrenceEngineeringBinding::GenericTechnical,
                owning_engineering_key: ctx.owning_engineering_key.clone(),
                type_key: None,
                prototype_path: None,
                is_instance: false,
                is_instance_proxy: false,
                local_transform: ctx.local_transform.clone(),
                world_transform: ctx.world_transform.clone(),
                geometry: None,
                runtime_occurrences: vec![RuntimeOccurrenceRef::PointInstance {
                    instancer_path: ctx.prim_path.to_owned(),
                    instance_index,
                    authored_id,
                }],
                signature: PLACEHOLDER_DIGEST,
            });
        dependencies.push(DependencyEdge {
            source: DependencyNodeRef::PhysicalOccurrence {
                key: ctx.instancer_occ_key.clone(),
            },
            target: DependencyNodeRef::PhysicalOccurrence { key },
            kind: DependencyEdgeKind::ParentChild,
            provenance: EdgeProvenance::Composed {
                stage_path: ctx.prim_path.to_owned(),
            },
        });
    }
    Ok(())
}

fn emit_composed_relationship_edges(
    stage: &Stage,
    prim: &Prim,
    source_occ_key: &PhysicalOccurrenceKey,
    occ_key_by_prim_path: &BTreeMap<String, PhysicalOccurrenceKey>,
    dependencies: &mut Vec<DependencyEdge>,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<()> {
    let prim_path = prim.path().as_str().to_owned();
    let mut relationships = prim
        .authored_relationships()
        .with_context(|| format!("listing authored relationships on '{prim_path}'"))?;
    relationships.sort_by(|left, right| left.name().cmp(right.name()));

    for relationship in relationships {
        let rel_name = relationship.name().to_owned();
        let targets = relationship.targets().with_context(|| {
            format!("reading targets for relationship '{prim_path}.{rel_name}'")
        })?;
        if targets.is_empty() {
            continue;
        }

        let material_purpose = material_binding_purpose(&rel_name);
        let material_strength = if material_purpose.is_some() {
            relationship
                .metadata::<Value>(BIND_MATERIAL_AS_FIELD)
                .ok()
                .flatten()
                .and_then(|value| decode_text_value(&value))
        } else {
            None
        };

        for (index, target_path) in targets.into_iter().enumerate() {
            let target_str = target_path.as_str().to_owned();
            let target_prim_path = target_path.prim_path();
            let is_prim_target = target_path.as_str() == target_prim_path.as_str();
            let resolves = stage
                .prim(target_prim_path)
                .ok()
                .and_then(|target_prim| target_prim.is_valid().ok())
                .unwrap_or(false);

            let (target_node, provenance) = if resolves {
                let node = if is_prim_target
                    && let Some(target_occ_key) = occ_key_by_prim_path.get(&target_str)
                {
                    DependencyNodeRef::PhysicalOccurrence {
                        key: target_occ_key.clone(),
                    }
                } else {
                    DependencyNodeRef::StagePrim {
                        prim_path: target_str,
                    }
                };
                (
                    node,
                    EdgeProvenance::Composed {
                        stage_path: prim_path.clone(),
                    },
                )
            } else {
                let reason = format!(
                    "relationship '{rel_name}' target '{target_str}' does not resolve to an existing stage prim"
                );
                diagnostics.push(ExtractionDiagnostic::UncertainDependency {
                    prim_path: prim_path.clone(),
                    detail: reason.clone(),
                });
                (
                    DependencyNodeRef::StagePrim {
                        prim_path: target_str,
                    },
                    EdgeProvenance::Uncertain { reason },
                )
            };

            let order_index = u32::try_from(index)
                .with_context(|| format!("relationship target index {index} exceeds u32"))?;
            let kind = if let Some(purpose) = material_purpose.as_ref() {
                DependencyEdgeKind::MaterialBinding {
                    purpose: purpose.clone(),
                    strength: material_strength.clone(),
                    order_index,
                }
            } else {
                DependencyEdgeKind::Relationship {
                    name: rel_name.clone(),
                    order_index,
                }
            };

            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::PhysicalOccurrence {
                    key: source_occ_key.clone(),
                },
                target: target_node,
                kind,
                provenance,
            });
        }
    }

    Ok(())
}
