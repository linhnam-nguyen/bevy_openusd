//! BIM property projection for one or more selected semantic entities.

use std::collections::{BTreeMap, HashMap};

use usd_model::{EntitySnapshot, MeasurementMetadata, SemanticProperty};
use usd_semantic::UnitRegistry;
use viewport_protocol::{
    BimParentEntityHint, BimPropertiesReadModel, BimPropertyGroupId, BimPropertyGroupReadModel,
    BimPropertyReadModel, BimPropertyScope, BimUnitOption, CommonValue, SceneAnchor,
    SelectionReadModel,
};

use super::classification::projected_entity_name;
use super::{BimQueryError, BimReadPolicy, BimReadService};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct GroupSortKey {
    bucket: u8,
    name_folded: String,
    name: String,
    id: BimPropertyGroupId,
}

impl GroupSortKey {
    fn new(id: BimPropertyGroupId, name: String) -> Self {
        let bucket = match id {
            BimPropertyGroupId::Semantic => 0,
            BimPropertyGroupId::Instance => 1,
            BimPropertyGroupId::Type => 2,
            BimPropertyGroupId::SourceFallback => match name.as_str() {
                "Other" => 4,
                "Material" => 5,
                _ => 3,
            },
        };
        let name_folded = name.to_lowercase();
        Self {
            bucket,
            name_folded,
            name,
            id,
        }
    }
}

pub(super) fn read_properties<'snapshot>(
    service: &BimReadService<'snapshot>,
    selection: &SelectionReadModel,
    selection_revision: u64,
    policy: BimReadPolicy,
) -> Result<BimPropertiesReadModel, BimQueryError> {
    selection.validate()?;
    let targets = &selection.targets;
    if targets.len() > viewport_protocol::MAX_BIM_SELECTION_TARGETS {
        return Err(BimQueryError::Invalid(
            viewport_protocol::ProtocolValidationError::InvalidInput {
                field: "bim.selection.targets",
            },
        ));
    }
    let mut entities = Vec::with_capacity(targets.len());
    for target in targets {
        entities.push(service.entity_for_anchor(target)?);
    }
    if entities.is_empty() {
        return Ok(BimPropertiesReadModel {
            targets: Vec::new(),
            selection_revision,
            groups: Vec::new(),
            parent_bim_entity: None,
        });
    }

    let mut common: BTreeMap<String, Vec<&SemanticProperty>> = BTreeMap::new();
    for property in &entities[0].properties {
        common
            .entry(property.name.clone())
            .or_default()
            .push(property);
    }
    for entity in entities.iter().skip(1) {
        let properties: HashMap<&str, &SemanticProperty> = entity
            .properties
            .iter()
            .map(|property| (property.name.as_str(), property))
            .collect();
        common.retain(|name, entries| {
            let Some(property) = properties.get(name.as_str()) else {
                return false;
            };
            entries.push(*property);
            true
        });
    }

    let mut grouped: BTreeMap<GroupSortKey, Vec<BimPropertyReadModel>> = BTreeMap::new();
    for (key, values) in common {
        let (group_name, property) = project_property(key, &values, policy);
        let sort_key = GroupSortKey::new(property.group_id, group_name);
        grouped.entry(sort_key).or_default().push(property);
    }
    if grouped.values().map(Vec::len).sum::<usize>() > viewport_protocol::MAX_BIM_PROPERTY_COUNT {
        return Err(BimQueryError::TooManyResults {
            kind: "properties",
            limit: viewport_protocol::MAX_BIM_PROPERTY_COUNT,
        });
    }
    let groups = grouped
        .into_iter()
        .map(|(sort_key, mut properties)| {
            properties.sort_by(|left, right| {
                left.label
                    .to_lowercase()
                    .cmp(&right.label.to_lowercase())
                    .then_with(|| left.label.cmp(&right.label))
                    .then_with(|| left.key.cmp(&right.key))
            });
            BimPropertyGroupReadModel {
                id: sort_key.id,
                name: sort_key.name,
                editable_group: policy.allow_value_edit,
                properties,
            }
        })
        .collect();
    let parent_bim_entity = if entities.len() == 1 {
        if needs_parent_bim_entity_hint(entities[0]) {
            nearest_ancestor_bim_entity_hint(service, &targets[0])
        } else {
            None
        }
    } else {
        None
    };
    Ok(BimPropertiesReadModel {
        targets: targets.to_vec(),
        selection_revision,
        groups,
        parent_bim_entity,
    })
}

pub(super) fn parent_bim_entity_hint(
    service: &BimReadService<'_>,
    anchor: &SceneAnchor,
) -> Option<BimParentEntityHint> {
    if let Ok(selected) = service.entity_for_anchor(anchor)
        && !needs_parent_bim_entity_hint(selected)
    {
        return None;
    }
    nearest_ancestor_bim_entity_hint(service, anchor)
}

fn needs_parent_bim_entity_hint(entity: &EntitySnapshot) -> bool {
    let has_non_material_bim_properties = entity
        .properties
        .iter()
        .any(|property| !is_hoops_material_property(&property.name));
    !entity.semantic.is_bim_entity() || !has_non_material_bim_properties
}

fn nearest_ancestor_bim_entity_hint(
    service: &BimReadService<'_>,
    anchor: &SceneAnchor,
) -> Option<BimParentEntityHint> {
    let mut current = anchor.prim_path.as_str();
    while let Some((parent, _)) = current.rsplit_once('/') {
        if parent.is_empty() {
            break;
        }
        if let Some(key) = service.index.entity_key_for_path(parent)
            && let Some(entity) = service.snapshot.entities.get(key)
            && entity.semantic.is_bim_entity()
        {
            let display_name = entity
                .semantic
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| projected_entity_name(entity));
            return Some(BimParentEntityHint {
                anchor: BimReadService::anchor_for_entity(entity),
                display_name,
                property_count: entity.properties.len().min(u32::MAX as usize) as u32,
            });
        }
        current = parent;
    }
    None
}

fn is_hoops_material_property(name: &str) -> bool {
    name.starts_with("omni:hoops:material:")
}

fn project_property(
    key: String,
    values: &[&SemanticProperty],
    policy: BimReadPolicy,
) -> (String, BimPropertyReadModel) {
    let first = values.first().expect("common property has one value");
    let same_value = values.iter().all(|property| property.value == first.value);
    let measurement = common_measurement(values);
    let units = measurement
        .as_ref()
        .map(|metadata| {
            let registry = UnitRegistry::global();
            registry
                .units_for_quantity(&metadata.quantity)
                .into_iter()
                .filter_map(|unit| {
                    let definition = registry.definition(&unit)?;
                    Some(BimUnitOption {
                        label: unit.as_str().to_owned(),
                        unit,
                        scale_to_canonical: definition.scale_to_canonical(),
                        offset_to_canonical: definition.offset_to_canonical(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let authored_display_name = values.iter().find_map(|property| {
        property
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    });
    let descriptor = usd_semantic::nvidia_revit_property_descriptor_with_display_name(
        &key,
        authored_display_name,
    );
    let group_id = property_group_id(descriptor.scope);
    let group_name = match group_id {
        BimPropertyGroupId::Semantic => "Semantic".to_owned(),
        BimPropertyGroupId::Instance => "Instance".to_owned(),
        BimPropertyGroupId::Type => "Type".to_owned(),
        BimPropertyGroupId::SourceFallback => descriptor
            .group
            .filter(|group| !group.trim().is_empty())
            .unwrap_or_else(|| "Other".to_owned()),
    };
    let current_display_unit = measurement.as_ref().and_then(|metadata| {
        metadata
            .source_unit
            .clone()
            .or_else(|| Some(metadata.canonical_unit.clone()))
    });

    (
        group_name,
        BimPropertyReadModel {
            key,
            label: descriptor.label,
            scope: descriptor.scope,
            group_id,
            value: if same_value {
                CommonValue::Same(first.value.clone())
            } else {
                CommonValue::Multiple
            },
            target_values: values
                .iter()
                .map(|property| property.value.clone())
                .collect(),
            measurement,
            units,
            current_display_unit,
            editable: policy.allow_value_edit,
        },
    )
}

fn property_group_id(scope: BimPropertyScope) -> BimPropertyGroupId {
    match scope {
        BimPropertyScope::Instance => BimPropertyGroupId::Instance,
        BimPropertyScope::Type => BimPropertyGroupId::Type,
        BimPropertyScope::Other => BimPropertyGroupId::SourceFallback,
    }
}

fn common_measurement(values: &[&SemanticProperty]) -> Option<MeasurementMetadata> {
    let first = values.first()?.measurement.as_ref();
    if values
        .iter()
        .all(|property| property.measurement.as_ref() == first)
    {
        first.cloned()
    } else {
        None
    }
}
