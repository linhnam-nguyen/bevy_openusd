//! Snapshot-owned immutable indexes shared by BIM read operations.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use usd_model::{BimPropertyDescriptor, EntityKey, EntitySnapshot, SemanticSnapshot, SnapshotId};
use viewport_protocol::{
    BimClassificationFieldCatalogue, BimClassificationFieldDescriptor, BimFieldKey,
    BimPropertyScope, ClassificationRecipe, MAX_BIM_CLASSIFICATION_FIELDS,
};

use super::classification::ClassificationIndex;

/// One occurrence of a property name in the immutable snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PropertyPosting {
    pub(super) entity: usize,
    pub(super) property: usize,
}

/// Shared immutable BIM lookup tables for a semantic metadata state.
#[derive(Debug)]
struct BimReadIndexData {
    entity_order: Box<[EntityKey]>,
    by_path: HashMap<String, EntityKey>,
    property_ids: HashMap<String, usize>,
    property_names: Box<[String]>,
    property_descriptors: Box<[BimPropertyDescriptor]>,
    property_postings: Box<[Box<[PropertyPosting]>]>,
    field_catalogue: BimClassificationFieldCatalogue,
    classification_cache: Mutex<Vec<(ClassificationRecipe, Arc<ClassificationIndex>)>>,
}

/// Derived BIM data for one immutable semantic snapshot.
///
/// The index owns only stable lookup data and entity/property positions. The
/// semantic snapshot remains the source of truth for values and protocol
/// projection strings.
#[derive(Debug)]
pub(crate) struct BimReadIndex {
    pub(crate) snapshot_id: SnapshotId,
    data: Arc<BimReadIndexData>,
}

impl BimReadIndex {
    pub(crate) fn build(snapshot: &SemanticSnapshot) -> Self {
        let mut all_entities = snapshot.entities.values().collect::<Vec<_>>();
        all_entities.sort_unstable_by(|left, right| {
            left.prim_path
                .cmp(&right.prim_path)
                .then_with(|| left.key.cmp(&right.key))
        });

        let by_path = all_entities
            .iter()
            .map(|entity| (entity.prim_path.clone(), entity.key.clone()))
            .collect::<HashMap<_, _>>();
        let entity_order = all_entities
            .iter()
            .filter(|entity| entity.semantic.is_bim_entity())
            .map(|entity| entity.key.clone())
            .collect::<Vec<_>>()
            .into_boxed_slice();

        let mut property_ids: HashMap<String, usize> = HashMap::new();
        let mut property_names = Vec::new();
        let mut property_descriptors: Vec<(bool, BimPropertyDescriptor)> = Vec::new();
        let mut postings = Vec::<Vec<PropertyPosting>>::new();
        for (entity_index, key) in entity_order.iter().enumerate() {
            let entity = snapshot
                .entities
                .get(key)
                .expect("BIM entity order must belong to its snapshot");
            for (property_index, property) in entity.properties.iter().enumerate() {
                let has_display_name = property
                    .display_name
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty());
                let property_id = match property_ids.get(&property.name).copied() {
                    Some(property_id) => {
                        if has_display_name && !property_descriptors[property_id].0 {
                            property_descriptors[property_id] = (
                                true,
                                usd_semantic::nvidia_revit_property_descriptor_with_display_name(
                                    &property.name,
                                    property.display_name.as_deref(),
                                ),
                            );
                        }
                        property_id
                    }
                    None => {
                        let property_id = property_names.len();
                        property_ids.insert(property.name.clone(), property_id);
                        property_names.push(property.name.clone());
                        property_descriptors.push((
                            has_display_name,
                            usd_semantic::nvidia_revit_property_descriptor_with_display_name(
                                &property.name,
                                property.display_name.as_deref(),
                            ),
                        ));
                        postings.push(Vec::new());
                        property_id
                    }
                };
                postings[property_id].push(PropertyPosting {
                    entity: entity_index,
                    property: property_index,
                });
            }
        }

        Self {
            snapshot_id: snapshot.snapshot_id.clone(),
            data: Arc::new(BimReadIndexData {
                entity_order,
                by_path,
                property_ids,
                property_names: property_names.into_boxed_slice(),
                property_descriptors: property_descriptors
                    .into_iter()
                    .map(|(_, descriptor)| descriptor)
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
                property_postings: postings
                    .into_iter()
                    .map(Vec::into_boxed_slice)
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
                field_catalogue: build_field_catalogue(snapshot),
                classification_cache: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Rebind this immutable BIM index to a newer snapshot whose BIM entities,
    /// paths, identities, and property metadata are identical (e.g., pure
    /// transform edits), reusing all postings and cached classifications in O(1).
    pub(crate) fn with_snapshot_id(&self, snapshot_id: SnapshotId) -> Self {
        Self {
            snapshot_id,
            data: Arc::clone(&self.data),
        }
    }

    pub(super) fn entity_order(&self) -> &[EntityKey] {
        &self.data.entity_order
    }

    pub(crate) fn entity_key_for_path(&self, path: &str) -> Option<&EntityKey> {
        self.data.by_path.get(path)
    }

    pub(super) fn property_id(&self, name: &str) -> Option<usize> {
        self.data.property_ids.get(name).copied()
    }

    pub(super) fn property_names(&self) -> &[String] {
        &self.data.property_names
    }

    pub(super) fn property_descriptor(&self, property_id: usize) -> Option<&BimPropertyDescriptor> {
        self.data.property_descriptors.get(property_id)
    }

    pub(super) fn property_descriptor_by_name(&self, name: &str) -> Option<&BimPropertyDescriptor> {
        self.property_id(name)
            .and_then(|property_id| self.property_descriptor(property_id))
    }

    pub(super) fn property_postings(&self, property_id: usize) -> &[PropertyPosting] {
        self.data
            .property_postings
            .get(property_id)
            .map_or(&[], AsRef::as_ref)
    }

    pub(super) fn field_catalogue(
        &self,
        semantic_revision: u64,
    ) -> BimClassificationFieldCatalogue {
        let mut catalogue = self.data.field_catalogue.clone();
        catalogue.semantic_revision = semantic_revision;
        catalogue
    }

    pub(super) fn classification(
        &self,
        snapshot: &SemanticSnapshot,
        recipe: &ClassificationRecipe,
    ) -> Arc<ClassificationIndex> {
        let mut cache = self
            .data
            .classification_cache
            .lock()
            .expect("BIM classification cache mutex is not poisoned");
        if let Some((_, index)) = cache.iter().find(|(cached, _)| cached == recipe) {
            return Arc::clone(index);
        }
        let index = Arc::new(ClassificationIndex::build(snapshot, recipe));
        cache.push((recipe.clone(), Arc::clone(&index)));
        index
    }
}

fn build_field_catalogue(snapshot: &SemanticSnapshot) -> BimClassificationFieldCatalogue {
    let entities = snapshot
        .entities
        .values()
        .filter(|entity| entity.semantic.is_bim_entity())
        .collect::<Vec<_>>();
    let mut represented_properties = BTreeSet::new();
    for entity in &entities {
        let classification = &entity.semantic.bim_classification;
        represented_properties.extend(
            [
                classification.category_property.as_deref(),
                classification.family_name_property.as_deref(),
                classification.type_name_property.as_deref(),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|property| !property.is_empty())
            .map(str::to_owned),
        );
    }

    let category_property = verified_classification_property(&entities, |classification| {
        classification.category_property.as_deref()
    });
    let family_property = verified_classification_property(&entities, |classification| {
        classification.family_name_property.as_deref()
    });
    let type_property = verified_classification_property(&entities, |classification| {
        classification.type_name_property.as_deref()
    });
    let mut fields = BTreeMap::new();
    if category_property.is_some() {
        fields.insert(
            BimFieldKey::Category,
            classification_descriptor(BimFieldKey::Category, "Category", category_property),
        );
    }
    if family_property.is_some() {
        fields.insert(
            BimFieldKey::Family,
            classification_descriptor(BimFieldKey::Family, "Family", family_property),
        );
    }
    if type_property.is_some() {
        fields.insert(
            BimFieldKey::Type,
            classification_descriptor(BimFieldKey::Type, "Type", type_property),
        );
    }

    let mut property_metadata: BTreeMap<String, Option<String>> = BTreeMap::new();
    for entity in entities {
        for property in &entity.properties {
            let name = property.name.trim();
            if name.is_empty()
                || name.len() > viewport_protocol::MAX_BIM_FIELD_KEY_BYTES
                || name.contains('\0')
            {
                continue;
            }
            let entry = property_metadata
                .entry(name.to_owned())
                .or_insert_with(|| property.display_name.clone());
            if entry
                .as_deref()
                .is_none_or(|existing| existing.trim().is_empty())
                && property
                    .display_name
                    .as_deref()
                    .is_some_and(|candidate| !candidate.trim().is_empty())
            {
                *entry = property.display_name.clone();
            }
        }
    }
    for (name, display_name) in property_metadata {
        let field = BimFieldKey::Property(name.clone());
        if represented_properties.contains(name.as_str()) || fields.contains_key(&field) {
            continue;
        }
        if fields.len() >= MAX_BIM_CLASSIFICATION_FIELDS {
            break;
        }
        let descriptor = usd_semantic::nvidia_revit_property_descriptor_with_display_name(
            &name,
            display_name.as_deref(),
        );
        let mut field_descriptor = BimClassificationFieldDescriptor::new(
            field.clone(),
            descriptor.label,
            descriptor.scope,
        );
        if let Some(group) = descriptor.group {
            field_descriptor = field_descriptor.with_group(group);
        }
        fields.insert(field, field_descriptor);
    }

    BimClassificationFieldCatalogue {
        semantic_revision: 0,
        fields: fields.into_values().collect(),
    }
}

fn verified_classification_property<'a, F>(
    entities: &'a [&'a EntitySnapshot],
    source: F,
) -> Option<&'a str>
where
    F: Fn(&'a usd_model::BimClassificationInfo) -> Option<&'a str>,
{
    entities.iter().find_map(|entity| {
        let property = source(&entity.semantic.bim_classification)?;
        let normalized = property.trim();
        (!normalized.is_empty()
            && entity
                .properties
                .iter()
                .any(|candidate| candidate.name.trim() == normalized))
        .then_some(normalized)
    })
}

fn classification_descriptor(
    key: BimFieldKey,
    label: &'static str,
    source_property: Option<&str>,
) -> BimClassificationFieldDescriptor {
    let scope = source_property
        .map(usd_semantic::nvidia_revit_property_descriptor)
        .map_or(BimPropertyScope::Other, |descriptor| descriptor.scope);
    BimClassificationFieldDescriptor::new(key, label, scope)
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/index_test_support.rs"]
mod test_support;
