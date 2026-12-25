//! Authored-layer dependency edge extraction for hierarchy, composition arcs,
//! material bindings, and ordered relationships.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use openusd::sdf::{AbstractData, FieldKey, Path as SdfPath, Payload};
use openusd::vt::Value;
use usd_model::{
    CompositionArcKind, DependencyEdge, DependencyEdgeKind, DependencyNodeRef, EdgeProvenance,
    TechnicalSpecKey, TechnicalSpecKind, TypedAuthoredField,
};

use crate::derived::authored::{map_spec_type, property_name_from_path};
use crate::derived::value::{
    decode_text_value, extract_container_targets, extract_ordered_path_targets,
    format_payload_target, format_reference_target,
};

const BIND_MATERIAL_AS_FIELD: &str = "bindMaterialAs";
const MATERIAL_BINDING_PREFIX: &str = "material:binding:";
const MATERIAL_BINDING_NAME: &str = "material:binding";

pub(super) fn material_binding_purpose(relationship_name: &str) -> Option<Option<String>> {
    if relationship_name == MATERIAL_BINDING_NAME {
        return Some(None);
    }
    relationship_name
        .strip_prefix(MATERIAL_BINDING_PREFIX)
        .filter(|suffix| !suffix.is_empty())
        .map(|suffix| Some(suffix.to_owned()))
}

pub(super) fn emit_authored_edges(
    layer_id: &str,
    path: &SdfPath,
    spec_key: &TechnicalSpecKey,
    spec_kind: TechnicalSpecKind,
    fields: &BTreeMap<String, TypedAuthoredField>,
    data: &dyn AbstractData,
    dependencies: &mut Vec<DependencyEdge>,
) -> Result<()> {
    let provenance = EdgeProvenance::Authored {
        layer_id: layer_id.to_owned(),
        spec_path: path.as_str().to_owned(),
    };

    if spec_kind == TechnicalSpecKind::Prim
        && let Some(parent_path) = path.parent()
        && let Some(parent_raw_kind) = data.spec_type(&parent_path)
        && let Some(parent_kind) = map_spec_type(parent_raw_kind)
    {
        let parent_key = TechnicalSpecKey::try_new(
            layer_id.to_owned(),
            parent_path.as_str().to_owned(),
            parent_kind,
        )?;
        dependencies.push(DependencyEdge {
            source: DependencyNodeRef::TechnicalSpec { key: parent_key },
            target: DependencyNodeRef::TechnicalSpec {
                key: spec_key.clone(),
            },
            kind: DependencyEdgeKind::ParentChild,
            provenance: provenance.clone(),
        });
    }

    if spec_kind == TechnicalSpecKind::PseudoRoot
        && let Some(sublayers) = data
            .try_field(path, FieldKey::SubLayers.as_str())
            .with_context(|| format!("reading subLayers at '{}'", path.as_str()))?
    {
        for (index, sublayer) in extract_container_targets(FieldKey::SubLayers.as_str(), &sublayers)
            .into_iter()
            .enumerate()
        {
            let order_index = checked_order_index(index)?;
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::TechnicalSpec {
                    key: spec_key.clone(),
                },
                target: DependencyNodeRef::Asset {
                    identifier: sublayer,
                },
                kind: DependencyEdgeKind::Composition {
                    arc_kind: CompositionArcKind::SubLayer,
                    order_index,
                },
                provenance: provenance.clone(),
            });
        }
    }

    if matches!(
        spec_kind,
        TechnicalSpecKind::Prim | TechnicalSpecKind::Variant
    ) {
        emit_prim_composition_edges(path, spec_key, data, &provenance, dependencies)?;
    }

    if spec_kind == TechnicalSpecKind::Relationship {
        emit_relationship_edges(path, spec_key, fields, data, &provenance, dependencies)?;
    }

    Ok(())
}

fn emit_relationship_edges(
    path: &SdfPath,
    spec_key: &TechnicalSpecKey,
    fields: &BTreeMap<String, TypedAuthoredField>,
    data: &dyn AbstractData,
    provenance: &EdgeProvenance,
    dependencies: &mut Vec<DependencyEdge>,
) -> Result<()> {
    let rel_name = property_name_from_path(path);
    let Some(rel_field) = fields.get(&rel_name) else {
        return Ok(());
    };
    if let Some(purpose) = material_binding_purpose(&rel_name) {
        let strength = data
            .try_field(path, BIND_MATERIAL_AS_FIELD)
            .with_context(|| format!("reading bindMaterialAs at '{}'", path.as_str()))?
            .and_then(|value| decode_text_value(&value));
        for (index, target) in rel_field.ordered_targets.iter().enumerate() {
            let order_index = checked_order_index(index)?;
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::TechnicalSpec {
                    key: spec_key.clone(),
                },
                target: DependencyNodeRef::StagePrim {
                    prim_path: target.clone(),
                },
                kind: DependencyEdgeKind::MaterialBinding {
                    purpose: purpose.clone(),
                    strength: strength.clone(),
                    order_index,
                },
                provenance: provenance.clone(),
            });
        }
    } else {
        for (index, target) in rel_field.ordered_targets.iter().enumerate() {
            let order_index = checked_order_index(index)?;
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::TechnicalSpec {
                    key: spec_key.clone(),
                },
                target: DependencyNodeRef::StagePrim {
                    prim_path: target.clone(),
                },
                kind: DependencyEdgeKind::Relationship {
                    name: rel_name.clone(),
                    order_index,
                },
                provenance: provenance.clone(),
            });
        }
    }
    Ok(())
}

fn emit_prim_composition_edges(
    path: &SdfPath,
    spec_key: &TechnicalSpecKey,
    data: &dyn AbstractData,
    provenance: &EdgeProvenance,
    dependencies: &mut Vec<DependencyEdge>,
) -> Result<()> {
    if let Some(raw_refs) = data
        .try_field(path, FieldKey::References.as_str())
        .with_context(|| format!("reading references at '{}'", path.as_str()))?
        && let Value::ReferenceListOp(op) = raw_refs.as_ref()
    {
        for (index, reference) in op.flatten().into_iter().enumerate() {
            let order_index = checked_order_index(index)?;
            let target = if reference.asset_path.is_empty() {
                DependencyNodeRef::StagePrim {
                    prim_path: reference.prim_path.as_str().to_owned(),
                }
            } else {
                DependencyNodeRef::Asset {
                    identifier: format_reference_target(&reference),
                }
            };
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::TechnicalSpec {
                    key: spec_key.clone(),
                },
                target,
                kind: DependencyEdgeKind::Composition {
                    arc_kind: CompositionArcKind::Reference,
                    order_index,
                },
                provenance: provenance.clone(),
            });
        }
    }

    if let Some(raw_payload) = data
        .try_field(path, FieldKey::Payload.as_str())
        .with_context(|| format!("reading payload at '{}'", path.as_str()))?
    {
        let payloads: Vec<Payload> = match raw_payload.as_ref() {
            Value::PayloadListOp(op) => op.flatten(),
            Value::Payload(payload) => vec![payload.clone()],
            _ => Vec::new(),
        };
        for (index, payload) in payloads.into_iter().enumerate() {
            let order_index = checked_order_index(index)?;
            let target = if payload.asset_path.is_empty() {
                DependencyNodeRef::StagePrim {
                    prim_path: payload.prim_path.as_str().to_owned(),
                }
            } else {
                DependencyNodeRef::Asset {
                    identifier: format_payload_target(&payload),
                }
            };
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::TechnicalSpec {
                    key: spec_key.clone(),
                },
                target,
                kind: DependencyEdgeKind::Composition {
                    arc_kind: CompositionArcKind::Payload,
                    order_index,
                },
                provenance: provenance.clone(),
            });
        }
    }

    for (field_key, arc_kind) in [
        (FieldKey::InheritPaths, CompositionArcKind::Inherits),
        (FieldKey::Specializes, CompositionArcKind::Specializes),
    ] {
        if let Some(raw_paths) = data
            .try_field(path, field_key.as_str())
            .with_context(|| format!("reading {} at '{}'", field_key.as_str(), path.as_str()))?
        {
            for (index, target_path) in extract_ordered_path_targets(raw_paths.as_ref())
                .into_iter()
                .enumerate()
            {
                let order_index = checked_order_index(index)?;
                dependencies.push(DependencyEdge {
                    source: DependencyNodeRef::TechnicalSpec {
                        key: spec_key.clone(),
                    },
                    target: DependencyNodeRef::StagePrim {
                        prim_path: target_path,
                    },
                    kind: DependencyEdgeKind::Composition {
                        arc_kind: arc_kind.clone(),
                        order_index,
                    },
                    provenance: provenance.clone(),
                });
            }
        }
    }

    if let Some(raw_variants) = data
        .try_field(path, FieldKey::VariantSelection.as_str())
        .with_context(|| format!("reading variantSelection at '{}'", path.as_str()))?
        && let Value::VariantSelectionMap(map) = raw_variants.as_ref()
    {
        let mut entries: Vec<(&String, &String)> = map.iter().collect();
        entries.sort_by(|left, right| left.0.cmp(right.0));
        for (index, (set_name, selection)) in entries.into_iter().enumerate() {
            let order_index = checked_order_index(index)?;
            dependencies.push(DependencyEdge {
                source: DependencyNodeRef::TechnicalSpec {
                    key: spec_key.clone(),
                },
                target: DependencyNodeRef::StagePrim {
                    prim_path: format!("{}{{{set_name}={selection}}}", path.as_str()),
                },
                kind: DependencyEdgeKind::Composition {
                    arc_kind: CompositionArcKind::VariantSelection {
                        set_name: set_name.clone(),
                        selection: selection.clone(),
                    },
                    order_index,
                },
                provenance: provenance.clone(),
            });
        }
    }

    Ok(())
}

fn checked_order_index(index: usize) -> Result<u32> {
    u32::try_from(index).with_context(|| format!("ordered dependency index {index} exceeds u32"))
}
