//! Strong, deterministic cache revision identity.
//!
//! Combines canonical source closure bytes, composition context (occurrence
//! placement overrides and authored variant selections), projection recipe,
//! and renderer/cache schema versions. Never relies on Git SHA alone or
//! machine-specific absolute paths.

use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use openusd::{
    sdf::FieldKey,
    usd::{PrimPredicate, Stage},
};
use serde::{Deserialize, Serialize};
use usd_model::HashDigest;
use usd_project::{SceneId, SceneMemberTarget};
use viewport_protocol::RuntimeProfile;

use super::contract::{
    PROJECT_CACHE_INDEX_SCHEMA_VERSION, ProjectCacheTarget, SCENE_CACHE_DESCRIPTOR_SCHEMA_VERSION,
    SCENE_CACHE_INDEX_SCHEMA_VERSION, SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
};
use crate::project::assets::closure::target_content_hash;

const CACHE_REVISION_IDENTITY_DOMAIN: &[u8] = b"nemeton.cache-revision-identity.v1\0";
const COMPOSITION_CONTEXT_DOMAIN: &[u8] = b"nemeton.composition-context.v1\0";
const SCHEMA_DIGEST_DOMAIN: &[u8] = b"nemeton.cache-schema-digest.v1\0";

/// Strong cache revision identity binding canonical source closure,
/// composition context/occurrence overrides, projection recipe, and schema.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CacheRevisionIdentity {
    pub(crate) target: ProjectCacheTarget,
    pub(crate) source_closure_digest: HashDigest,
    pub(crate) composition_context_digest: HashDigest,
    pub(crate) projection_recipe_digest: HashDigest,
    pub(crate) schema_digest: HashDigest,
}

impl CacheRevisionIdentity {
    /// Deterministic BLAKE3 digest of all identity components.
    pub(crate) fn digest(&self) -> HashDigest {
        let mut hasher = blake3::Hasher::new();
        hasher.update(CACHE_REVISION_IDENTITY_DOMAIN);
        let target_key = self.target.key();
        hasher.update(&(target_key.len() as u64).to_le_bytes());
        hasher.update(target_key.as_bytes());
        hasher.update(self.source_closure_digest.as_bytes());
        hasher.update(self.composition_context_digest.as_bytes());
        hasher.update(self.projection_recipe_digest.as_bytes());
        hasher.update(self.schema_digest.as_bytes());
        HashDigest::new(*hasher.finalize().as_bytes())
    }

    pub(crate) fn storage_key(&self) -> String {
        self.digest().to_hex()
    }
}

/// Deterministic digest of all persistent Scene cache schema versions.
pub(crate) fn current_cache_schema_digest() -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(SCHEMA_DIGEST_DOMAIN);
    hasher.update(b"sealed-source-provenance-v2\0");
    // A retained revision created before interval qualification may contain
    // valid CAS bytes with the wrong source provenance.
    hasher.update(b"qualified-incremental-interval-v1\0");
    // Old v3 member metadata could be defaulted or derived from the wrong occurrence.
    hasher.update(b"qualified-composed-hierarchy-v1\0");
    hasher.update(&SCENE_CACHE_DESCRIPTOR_SCHEMA_VERSION.to_le_bytes());
    hasher.update(&SCENE_CACHE_INDEX_SCHEMA_VERSION.to_le_bytes());
    hasher.update(&SCENE_SPATIAL_INDEX_SCHEMA_VERSION.to_le_bytes());
    hasher.update(&PROJECT_CACHE_INDEX_SCHEMA_VERSION.to_le_bytes());
    hasher.update(&super::compatibility::PROJECT_RUNTIME_CACHE_COMPATIBILITY_VERSION.to_le_bytes());
    hasher.update(&super::compatibility::RUNTIME_PROJECTION_VERSION.to_le_bytes());
    HashDigest::new(*hasher.finalize().as_bytes())
}

/// Combine runtime profile and configuration hash into a deterministic
/// projection recipe digest.
pub(crate) fn projection_recipe_digest(
    profile: RuntimeProfile,
    config_hash: HashDigest,
) -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nemeton.projection-recipe.v1\0");
    let profile_bytes = serde_json::to_vec(&profile).expect("RuntimeProfile is serializable");
    hasher.update(&(profile_bytes.len() as u64).to_le_bytes());
    hasher.update(&profile_bytes);
    hasher.update(config_hash.as_bytes());
    HashDigest::new(*hasher.finalize().as_bytes())
}

// A per-Scene source-to-revision registry row. The persisted checksum detects
// accidental corruption, not a coordinated rewrite of this trusted local cache.
// This row is an accelerator, not authority to publish a cache generation.
#[derive(Serialize, Deserialize)]
struct SceneSourceQualification {
    schema: u32,
    identity: CacheRevisionIdentity,
    proof: usd_bevy::live::SourceFingerprint,
}

#[derive(Serialize, Deserialize)]
struct QualificationEnvelope {
    payload: String,
    digest: HashDigest,
}

/// Validated registry evidence scoped to one activation preparation request.
/// Consumers must still check their descriptor and the publication boundary.
pub(crate) type QualifiedSceneSource = (CacheRevisionIdentity, usd_bevy::live::SourceFingerprint);

fn decode_scene_source_qualification(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
) -> Result<Option<SceneSourceQualification>> {
    let store = super::SceneCacheStore::new(project_root);
    let Some(bytes) = store.read_source_qualification(scene_id)? else {
        return Ok(None);
    };
    let envelope: QualificationEnvelope = serde_json::from_slice(&bytes)?;
    ensure!(
        envelope.digest == HashDigest::new(*blake3::hash(envelope.payload.as_bytes()).as_bytes()),
        "source qualification checksum mismatch"
    );
    let record: SceneSourceQualification = serde_json::from_str(&envelope.payload)?;
    let target = ProjectCacheTarget::Scene {
        id: scene_id.to_string(),
    };
    if record.schema != 1
        || record.identity.target != target
        || record.identity.schema_digest != current_cache_schema_digest()
        || record.identity.projection_recipe_digest
            != projection_recipe_digest(profile, config_hash)
    {
        return Ok(None);
    }
    Ok(Some(record))
}

pub(crate) fn load_scene_source_qualification(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
) -> Result<Option<(CacheRevisionIdentity, usd_bevy::live::SourceFingerprint)>> {
    let Some(record) =
        decode_scene_source_qualification(project_root, scene_id, profile, config_hash)?
    else {
        return Ok(None);
    };
    let scene = crate::project::scene::authoring::scene_path(project_root, scene_id);
    let current = target_content_hash(project_root, &record.identity.target)?;
    if current != record.identity.source_closure_digest {
        return Ok(None);
    }
    record.proof.validate_current(&scene)?;
    if target_content_hash(project_root, &record.identity.target)? != current {
        return Ok(None);
    }
    Ok(Some((record.identity, record.proof)))
}

/// Verify the persisted `source-qualification.json` envelope and recipe
/// metadata without re-hashing the on-disk USD dependency closure.
pub(in crate::cache) fn read_scene_source_qualification_identity(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
) -> Result<Option<CacheRevisionIdentity>> {
    Ok(
        decode_scene_source_qualification(project_root, scene_id, profile, config_hash)?
            .map(|record| record.identity),
    )
}

// Called only after successful generation publication using the exact sealed,
// unedited source consumed by extraction. No Git SHA-only shortcuts.
pub(crate) fn remember_scene_source_qualification(
    project_root: &Path,
    scene_id: SceneId,
    identity: &CacheRevisionIdentity,
    live: &usd_bevy::LiveStage,
) -> Result<()> {
    let scene = crate::project::scene::authoring::scene_path(project_root, scene_id);
    let proof = live.opened_source_proof()?.fingerprint();
    proof.validate_current(&scene)?;
    ensure!(
        target_content_hash(project_root, &identity.target)? == identity.source_closure_digest,
        "managed source changed before fingerprint publication"
    );
    let payload = serde_json::to_string(&SceneSourceQualification {
        schema: 1,
        identity: identity.clone(),
        proof,
    })?;
    let envelope = QualificationEnvelope {
        digest: HashDigest::new(*blake3::hash(payload.as_bytes()).as_bytes()),
        payload,
    };
    super::SceneCacheStore::new(project_root)
        .write_source_qualification(scene_id, &serde_json::to_vec(&envelope)?)
}

/// Compute a strong, deterministic [`CacheRevisionIdentity`] for a managed
/// Project Scene and report whether it was satisfied by a validated persisted
/// source-qualification proof (`true`) or computed from a fresh stage open
/// (`false`).
pub(in crate::cache) fn compute_scene_revision_identity_with_qualification(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
) -> Result<(CacheRevisionIdentity, bool)> {
    if let Ok(Some((identity, _))) =
        load_scene_source_qualification(project_root, scene_id, profile, config_hash)
    {
        return Ok((identity, true));
    }
    let scene = crate::project::scene::authoring::scene_path(project_root, scene_id);
    let live = usd_bevy::LiveStage::open_document(&scene)
        .context("capture composed Scene dependency closure")?;
    let identity =
        scene_revision_identity_from_snapshot(project_root, scene_id, profile, config_hash, &live)?;
    Ok((identity, false))
}

/// Compute a strong, deterministic [`CacheRevisionIdentity`] for a managed
/// Project Scene.
///
/// Fails closed if the canonical Scene layer, its imported closure, or its
/// authored composition context cannot be read.
pub(crate) fn compute_scene_revision_identity(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
) -> Result<CacheRevisionIdentity> {
    compute_scene_revision_identity_with_qualification(project_root, scene_id, profile, config_hash)
        .map(|(identity, _)| identity)
}

fn finalize_scene_revision_identity(
    target: ProjectCacheTarget,
    source_closure_digest: HashDigest,
    authored_context: HashDigest,
    complete: &super::generic::SourceIdentity,
    profile: RuntimeProfile,
    config_hash: HashDigest,
) -> CacheRevisionIdentity {
    let mut context = blake3::Hasher::new();
    context.update(b"nemeton.qualified-composition.v2\0");
    context.update(authored_context.as_bytes());
    context.update(complete.closure_digest.as_bytes());
    context.update(complete.resolver_digest.as_bytes());
    let composition_context_digest = HashDigest::new(*context.finalize().as_bytes());
    CacheRevisionIdentity {
        target,
        source_closure_digest,
        composition_context_digest,
        projection_recipe_digest: projection_recipe_digest(profile, config_hash),
        schema_digest: current_cache_schema_digest(),
    }
}

/// Derive the full revision from the sealed source actually consumed by the builder.
pub(crate) fn scene_revision_identity_from_snapshot(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
    live: &usd_bevy::LiveStage,
) -> Result<CacheRevisionIdentity> {
    let target = ProjectCacheTarget::Scene {
        id: scene_id.to_string(),
    };
    let source_closure_digest = target_content_hash(project_root, &target)?;
    let scene = crate::project::scene::authoring::scene_path(project_root, scene_id);
    let complete = super::generic::source_identity_from_opened_stage(live)?;
    anyhow::ensure!(
        complete.entry_path == std::fs::canonicalize(scene)?,
        "sealed Scene source is not the selected canonical entry"
    );
    let authored_context = compute_scene_composition_context(&live.stage, scene_id)?;
    Ok(finalize_scene_revision_identity(
        target,
        source_closure_digest,
        authored_context,
        &complete,
        profile,
        config_hash,
    ))
}

/// Deterministic map of prim path -> variant set name -> selected variant.
pub(in crate::cache) type StageVariantSelections = BTreeMap<String, BTreeMap<String, String>>;

/// Derive the full revision from an already-computed sealed
/// [`super::generic::SourceIdentity`], root-layer stage, and pre-collected
/// `variants`, without reopening `LiveStage::open_document` or rehashing the
/// sealed dependency closure.
#[allow(clippy::too_many_arguments)]
pub(in crate::cache) fn scene_revision_identity_from_sealed_source_and_root(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
    complete: &super::generic::SourceIdentity,
    root_stage: &Stage,
    variants: &StageVariantSelections,
) -> Result<CacheRevisionIdentity> {
    let target = ProjectCacheTarget::Scene {
        id: scene_id.to_string(),
    };
    let source_closure_digest = target_content_hash(project_root, &target)?;
    let scene = crate::project::scene::authoring::scene_path(project_root, scene_id);
    anyhow::ensure!(
        complete.entry_path == std::fs::canonicalize(scene)?,
        "sealed Scene source is not the selected canonical entry"
    );
    let authored_context =
        compute_scene_composition_context_from_parts(root_stage, scene_id, variants)?;
    Ok(finalize_scene_revision_identity(
        target,
        source_closure_digest,
        authored_context,
        complete,
        profile,
        config_hash,
    ))
}

/// Derive the full revision from the sealed non-root source of `live` combined
/// with `root_bytes`/`root_stage` and pre-collected `variants`, without
/// reopening `LiveStage::open_document`.
#[allow(clippy::too_many_arguments)]
pub(in crate::cache) fn scene_revision_identity_from_sealed_live_and_root(
    project_root: &Path,
    scene_id: SceneId,
    profile: RuntimeProfile,
    config_hash: HashDigest,
    live: &usd_bevy::LiveStage,
    root_bytes: &[u8],
    root_stage: &Stage,
    variants: &StageVariantSelections,
) -> Result<CacheRevisionIdentity> {
    let stage_composition = compute_stage_composition_context_from_parts(root_stage, variants)?;
    let complete = super::generic::source_identity_from_opened_stage_with_root(
        live,
        Some(root_bytes),
        stage_composition,
    )?;
    scene_revision_identity_from_sealed_source_and_root(
        project_root,
        scene_id,
        profile,
        config_hash,
        &complete,
        root_stage,
        variants,
    )
}

/// Hash the deterministic composition context for one managed Scene:
/// - ordered occurrence placements & transforms (`SceneMember`),
/// - authored variant selections on owned prims,
/// - stage metrics (`metersPerUnit`, `upAxis`, `startTimeCode`, `endTimeCode`,
///   `timeCodesPerSecond`).
fn compute_scene_composition_context(stage: &Stage, scene_id: SceneId) -> Result<HashDigest> {
    let variants = collect_stage_variant_selections(stage)?;
    compute_scene_composition_context_from_parts(stage, scene_id, &variants)
}

fn compute_scene_composition_context_from_parts(
    root_stage: &Stage,
    scene_id: SceneId,
    variants: &StageVariantSelections,
) -> Result<HashDigest> {
    let mut members =
        crate::project::scene::authoring::read_scene_members_from_stage(root_stage, scene_id)
            .with_context(|| {
                format!("read sealed Scene members for composition identity {scene_id}")
            })?;
    members.sort_by_key(|member| member.id);
    let mut hasher = blake3::Hasher::new();
    hasher.update(COMPOSITION_CONTEXT_DOMAIN);
    hasher.update(&(members.len() as u64).to_le_bytes());
    for member in &members {
        let member_id = member.id.to_string();
        hasher.update(&(member_id.len() as u64).to_le_bytes());
        hasher.update(member_id.as_bytes());
        let (target_kind, target_id) = match member.target {
            SceneMemberTarget::Scene(id) => (b"scene".as_slice(), id.to_string()),
            SceneMemberTarget::Model(id) => (b"model".as_slice(), id.to_string()),
        };
        hasher.update(target_kind);
        hasher.update(&(target_id.len() as u64).to_le_bytes());
        hasher.update(target_id.as_bytes());
        let transform_bytes = serde_json::to_vec(&member.transform)
            .context("serialize Scene member placement transform")?;
        hasher.update(&(transform_bytes.len() as u64).to_le_bytes());
        hasher.update(&transform_bytes);
    }

    hash_stage_composition_context_from_parts(root_stage, variants, &mut hasher);
    Ok(HashDigest::new(*hasher.finalize().as_bytes()))
}

/// Compute a deterministic, path-independent composition context digest for
/// any OpenUSD [`Stage`] (used by standalone USD caching as well as managed
/// Scenes).
pub(crate) fn compute_stage_composition_context(stage: &Stage) -> Result<HashDigest> {
    let variants = collect_stage_variant_selections(stage)?;
    compute_stage_composition_context_from_parts(stage, &variants)
}

pub(in crate::cache) fn compute_stage_composition_context_from_parts(
    stage: &Stage,
    variants: &StageVariantSelections,
) -> Result<HashDigest> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(COMPOSITION_CONTEXT_DOMAIN);
    hash_stage_composition_context_from_parts(stage, variants, &mut hasher);
    Ok(HashDigest::new(*hasher.finalize().as_bytes()))
}

fn stage_has_any_variant_field(stage: &Stage) -> bool {
    const VARIANT_FIELDS: [&str; 2] = [
        FieldKey::VariantSetNames.as_str(),
        FieldKey::VariantSelection.as_str(),
    ];
    let check_layer = |handle: &openusd::sdf::LayerHandle| -> bool {
        let Ok(guard) = handle.try_borrow() else {
            return true;
        };
        let data = guard.data();
        data.spec_paths()
            .into_iter()
            .any(|path| data.field_mask(&path, &VARIANT_FIELDS) != 0)
    };
    let mut seen = HashSet::new();
    let root = stage.root_layer();
    seen.insert(root.identifier().to_owned());
    if check_layer(&root) {
        return true;
    }
    for id in stage
        .layer_stack()
        .into_iter()
        .chain(stage.layer_identifiers())
    {
        if !seen.insert(id.clone()) {
            continue;
        }
        match stage.layer(&id) {
            Ok(Some(handle)) => {
                if check_layer(&handle) {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

/// Collect all authored variant selections across `stage`, short-circuiting in
/// O(specs) layer-mask inspection when no loaded layer declares variant fields.
pub(in crate::cache) fn collect_stage_variant_selections(
    stage: &Stage,
) -> Result<StageVariantSelections> {
    if !stage_has_any_variant_field(stage) {
        return Ok(BTreeMap::new());
    }
    let mut variants = BTreeMap::<String, BTreeMap<String, String>>::new();
    let mut prim_paths = Vec::new();
    stage.traverse(PrimPredicate::DEFAULT, |path| {
        if !path.is_abs_root() {
            prim_paths.push(path.clone());
        }
    })?;
    prim_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    for path in prim_paths {
        let prim = stage.prim(path.clone())?;
        let mut set_names = prim.variant_sets().names()?;
        set_names.sort();
        for name in set_names {
            if let Some(selected) = prim.variant_set(&name).selection()? {
                variants
                    .entry(path.as_str().to_owned())
                    .or_default()
                    .insert(name, selected);
            }
        }
    }
    Ok(variants)
}

fn hash_stage_composition_context_from_parts(
    stage: &Stage,
    variants: &StageVariantSelections,
    hasher: &mut blake3::Hasher,
) {
    hasher.update(&(variants.len() as u64).to_le_bytes());
    for (prim_path, sets) in variants {
        hasher.update(&(prim_path.len() as u64).to_le_bytes());
        hasher.update(prim_path.as_bytes());
        hasher.update(&(sets.len() as u64).to_le_bytes());
        for (set_name, selection) in sets {
            hasher.update(&(set_name.len() as u64).to_le_bytes());
            hasher.update(set_name.as_bytes());
            hasher.update(&(selection.len() as u64).to_le_bytes());
            hasher.update(selection.as_bytes());
        }
    }

    hasher.update(&stage.time_codes_per_second().to_bits().to_le_bytes());
    hasher.update(&stage.frames_per_second().to_bits().to_le_bytes());
    let has_range = stage.has_authored_time_code_range();
    hasher.update(&[u8::from(has_range)]);
    if has_range {
        hasher.update(&stage.start_time_code().to_bits().to_le_bytes());
        hasher.update(&stage.end_time_code().to_bits().to_le_bytes());
    }
}
