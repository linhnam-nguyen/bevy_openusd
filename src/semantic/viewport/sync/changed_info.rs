use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use openusd::usd::{PrimPredicate, Stage};
use usd_model::{EntityKey, EntitySnapshot, SemanticSnapshot, SnapshotSource};
use usd_semantic::SemanticExtractor;

use super::super::types::SemanticIncrementalUpdate;
use super::action::{SemanticDelta, SubtreeUpdateError};

pub(in crate::semantic::viewport) fn changed_info_update(
    stage: &Stage,
    extractor: &SemanticExtractor,
    previous_snapshot: impl Into<Arc<SemanticSnapshot>>,
    batch: &usd_bevy::StageChangeBatch,
    source: SnapshotSource,
) -> Result<SemanticDelta, SubtreeUpdateError> {
    let previous_snapshot = previous_snapshot.into();
    let mut affected_paths = HashSet::new();
    for change in &batch.changes {
        for path in &change.changed_info {
            let prim = usd_bevy::prim_of(path);
            affected_paths.insert(usd_bevy::normalize_prim_path(prim));
        }
    }

    // 1. Capture old affected keys and paths from previous_snapshot before mutation
    let mut old_affected_keys = HashSet::new();
    let mut old_affected_paths = HashSet::new();
    for (key, entity) in &previous_snapshot.entities {
        if affected_paths.contains(&entity.prim_path) {
            old_affected_keys.insert(key.clone());
            old_affected_paths.insert(entity.prim_path.clone());
        }
    }

    let mut working_entities = previous_snapshot.entities.clone();
    for key in &old_affected_keys {
        working_entities.remove(key);
    }

    // 2. Extract current affected entities and check for internal duplicates
    let mut current_entities: HashMap<EntityKey, EntitySnapshot> = HashMap::new();
    let mut path_by_key: HashMap<EntityKey, String> = HashMap::new();
    let mut sorted_paths: Vec<_> = affected_paths.into_iter().collect();
    sorted_paths.sort();

    for path in &sorted_paths {
        if let Some(usd_path) = resolve_default_predicate_prim(stage, path)? {
            let entity = extractor
                .extract_entity(stage, &usd_path)
                .map_err(|e| SubtreeUpdateError::ExtractionFailed(e.into()))?;
            if let Some(existing_path) =
                path_by_key.insert(entity.key.clone(), entity.prim_path.clone())
            {
                return Err(SubtreeUpdateError::EntityKeyCollision(format!(
                    "EntityKey collision among extracted prims: '{}' and '{}' both generated key {:?}",
                    existing_path, entity.prim_path, entity.key
                )));
            }
            current_entities.insert(entity.key.clone(), entity);
        }
    }

    // 3. Reject collisions with unaffected entities in working_entities
    for (key, entity) in &current_entities {
        if let Some(existing) = working_entities.get(key) {
            return Err(SubtreeUpdateError::EntityKeyCollision(format!(
                "EntityKey collision: extracted entity at '{}' collided with unaffected entity at '{}' (key: {:?})",
                entity.prim_path, existing.prim_path, key
            )));
        }
    }

    // 4. Compute upserts and removed_paths
    let mut upserts = Vec::new();
    let mut current_paths_set = HashSet::new();
    for (key, entity) in current_entities {
        current_paths_set.insert(entity.prim_path.clone());
        working_entities.insert(key, entity.clone());
        upserts.push(entity);
    }
    upserts.sort_by(|a, b| a.prim_path.cmp(&b.prim_path));

    let mut removed_paths: Vec<String> = old_affected_paths
        .into_iter()
        .filter(|path| !current_paths_set.contains(path))
        .collect();
    removed_paths.sort();

    let snapshot = Arc::new(extractor.snapshot_from_entities(source, working_entities));
    let request = SemanticIncrementalUpdate {
        snapshot_id: snapshot.snapshot_id.clone(),
        source: snapshot.source.clone(),
        config_hash: snapshot.config_hash,
        upserts,
        removed_paths,
    };
    Ok(SemanticDelta { request, snapshot })
}

fn resolve_default_predicate_prim(
    stage: &Stage,
    path: &str,
) -> Result<Option<openusd::sdf::Path>, SubtreeUpdateError> {
    let Ok(usd_path) = openusd::sdf::path(path) else {
        return Ok(None);
    };
    if usd_path.is_abs_root() || usd_path.is_property() {
        return Ok(None);
    }
    let prim = stage
        .prim(usd_path.clone())
        .map_err(|e| SubtreeUpdateError::ExtractionFailed(e.into()))?;
    if !prim
        .is_valid()
        .map_err(|e| SubtreeUpdateError::ExtractionFailed(e.into()))?
        || prim
            .is_prototype()
            .map_err(|e| SubtreeUpdateError::ExtractionFailed(e.into()))?
        || prim
            .is_in_prototype()
            .map_err(|e| SubtreeUpdateError::ExtractionFailed(e.into()))?
        || prim
            .is_instance_proxy()
            .map_err(|e| SubtreeUpdateError::ExtractionFailed(e.into()))?
    {
        return Ok(None);
    }
    let status = stage
        .prim_status(&usd_path)
        .map_err(|e| SubtreeUpdateError::ExtractionFailed(e.into()))?;
    Ok(PrimPredicate::DEFAULT.matches(status).then_some(usd_path))
}
