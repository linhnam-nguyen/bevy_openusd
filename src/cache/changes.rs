//! Conservative USD change classification for incremental Scene cache updates.
//!
//! Routes high-value non-geometry and localized edits (BIM/semantic metadata,
//! transform-only, localized geometry, material/texture and animation) to
//! incremental cache updates. Structural resyncs and uncertain source intervals
//! use a clean full build: a resulting subtree cannot prove old dependency safety.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use openusd::sdf;
use openusd::vt::{Value, ValueKind};
use usd_model::HashDigest;
use usd_project::SceneId;
use viewport_protocol::RuntimeProfile;

use super::contract::{ProjectCacheTarget, SceneCacheEntryKind, SceneCacheIndex};
use super::descriptor::ProjectCacheIdentity;
use super::identity::{
    CacheRevisionIdentity, StageVariantSelections, collect_stage_variant_selections,
    compute_stage_composition_context_from_parts,
    scene_revision_identity_from_sealed_live_and_root,
    scene_revision_identity_from_sealed_source_and_root,
};
use crate::document::stages::metadata::{
    is_stage_timeline_property, stage_has_dirty_non_root_layers,
};
use crate::project::scene::authoring::{
    open_root_layer_only_stage_from_bytes, stage_root_layer_has_sublayers,
};

const MAX_HINT_CHANGES: usize = 4096;

/// Persisted change hint passed from a canonical save to the Scene cache builder.
///
/// Always optional and advisory: if the base revision is missing, incompatible,
/// or corrupt, or if the change chain is truncated/uncertain, the builder falls
/// back to a clean full build producing identical canonical output.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SceneDeltaHint {
    pub(crate) base_revision_identity: Option<HashDigest>,
    pub(crate) result_revision_identity: Option<HashDigest>,
    pub(crate) changes: Vec<usd_bevy::StageChange>,
    pub(crate) truncated: bool,
}

impl SceneDeltaHint {
    pub(crate) fn from_persisted(
        base_revision_identity: Option<HashDigest>,
        result_revision_identity: Option<HashDigest>,
        snapshot: usd_bevy::PersistedChangeSnapshot,
    ) -> Self {
        Self {
            base_revision_identity,
            result_revision_identity,
            changes: snapshot.changes,
            truncated: snapshot.truncated,
        }
    }

    /// Combine hints of two existing queued jobs. Unknown history cannot be
    /// silently discarded, and the earlier result must equal the later base.
    pub(crate) fn coalesce(earlier: Option<Self>, later: Option<Self>) -> Option<Self> {
        let mut earlier = earlier?;
        let later = later?;
        if !earlier.has_complete_interval()
            || !later.has_complete_interval()
            || earlier.result_revision_identity != later.base_revision_identity
            || earlier.changes.len().saturating_add(later.changes.len()) > MAX_HINT_CHANGES
        {
            return None;
        }
        earlier.changes.extend(later.changes);
        earlier.result_revision_identity = later.result_revision_identity;
        Some(earlier)
    }

    fn has_complete_interval(&self) -> bool {
        !self.truncated
            && !self.changes.is_empty()
            && self.changes.len() <= MAX_HINT_CHANGES
            && self.base_revision_identity.is_some()
            && self.result_revision_identity.is_some()
    }

    pub(crate) fn targets_revision(&self, target: &CacheRevisionIdentity) -> bool {
        self.has_complete_interval() && self.result_revision_identity == Some(target.digest())
    }

    /// Exact interval endpoints and compatible interpretation of retained bytes.
    pub(crate) fn matches_revisions(
        &self,
        base: &CacheRevisionIdentity,
        target: &CacheRevisionIdentity,
    ) -> bool {
        self.targets_revision(target)
            && self.base_revision_identity == Some(base.digest())
            && base.target == target.target
            && base.projection_recipe_digest == target.projection_recipe_digest
            && base.schema_digest == target.schema_digest
    }
}

/// The verified canonical pre-save endpoint, never a mutable cache pointer.
pub(crate) struct SceneDeltaBase {
    revision: CacheRevisionIdentity,
    stage_context: HashDigest,
    variants: StageVariantSelections,
    base_root_stage: openusd::usd::Stage,
}

fn value_contains_asset_path(value: &Value) -> bool {
    match value {
        Value::AssetPath(_)
        | Value::AssetPathVec(_)
        | Value::ReferenceListOp(_)
        | Value::PayloadListOp(_)
        | Value::Payload(_) => true,
        Value::TimeSamples(samples) => samples
            .iter()
            .any(|(_, sample)| value_contains_asset_path(sample)),
        Value::Dictionary(entries) | Value::UnregisteredDictionary(entries) => {
            entries.values().any(value_contains_asset_path)
        }
        Value::ValueVec(values) => values.iter().any(value_contains_asset_path),
        _ => false,
    }
}

fn value_kind_may_hold_asset_path(kind: ValueKind) -> bool {
    matches!(
        kind,
        ValueKind::AssetPath
            | ValueKind::AssetPathVec
            | ValueKind::Dictionary
            | ValueKind::UnregisteredDictionary
            | ValueKind::ValueVec
            | ValueKind::TimeSamples
            | ValueKind::ReferenceListOp
            | ValueKind::PayloadListOp
            | ValueKind::Payload
    )
}

fn stage_root_property_may_hold_asset_path(stage: &openusd::usd::Stage, info_path: &str) -> bool {
    let Ok(spec_path) = sdf::path(info_path) else {
        return true;
    };
    let root = stage.root_layer();
    let Ok(guard) = root.try_borrow() else {
        return true;
    };
    let data = guard.data();
    let Some(fields) = data.list_fields(&spec_path) else {
        return false;
    };
    for field in fields {
        if field == sdf::FieldKey::TypeName.as_str() {
            match data.try_field(&spec_path, &field) {
                Ok(Some(value)) => {
                    if matches!(
                        value.as_ref(),
                        Value::Token(name)
                            if sdf::ValueTypeName::ASSET.has_alias(name)
                                || sdf::ValueTypeName::ASSET_ARRAY.has_alias(name)
                    ) {
                        return true;
                    }
                }
                Ok(None) => {}
                Err(_) => return true,
            }
            continue;
        }
        if field == sdf::FieldKey::Clips.as_str() {
            return true;
        }
        match data.field_kind(&spec_path, &field) {
            Ok(Some(kind)) if !value_kind_may_hold_asset_path(kind) => continue,
            Ok(Some(_)) | Ok(None) => {}
            Err(_) => return true,
        }
        match data.try_field(&spec_path, &field) {
            Ok(Some(value)) => {
                if value_contains_asset_path(value.as_ref()) {
                    return true;
                }
            }
            Ok(None) => {}
            Err(_) => return true,
        }
    }
    false
}

/// Conservatively verify that persisted edits touch only non-structural,
/// non-variant, non-timeline, non-asset-path root-layer properties so the
/// sealed non-root dependency closure and variant map remain invariant without
/// reopening the full composed stage.
fn changes_preserve_sealed_closure_and_variants(
    live: &usd_bevy::LiveStage,
    baseline_root: Option<&openusd::usd::Stage>,
    changes: &usd_bevy::PersistedChangeSnapshot,
) -> bool {
    if changes.truncated
        || changes.changes.is_empty()
        || changes.changes.len() > MAX_HINT_CHANGES
        || stage_has_dirty_non_root_layers(&live.stage)
        || stage_root_layer_has_sublayers(&live.stage)
    {
        return false;
    }
    for change in &changes.changes {
        if !change.resynced.is_empty() {
            return false;
        }
        for info_path in &change.changed_info {
            let Some(property) = usd_bevy::property_of(info_path) else {
                return false;
            };
            if property == "info:sourceAsset" || is_stage_timeline_property(property) {
                return false;
            }
            if classify_property_name(property) == PropertyChangeClass::Unknown {
                return false;
            }
            if stage_root_property_may_hold_asset_path(&live.stage, info_path)
                || baseline_root.is_some_and(|base_root| {
                    stage_root_property_may_hold_asset_path(base_root, info_path)
                })
            {
                return false;
            }
        }
    }
    true
}

/// Capture the actual source revision before canonical save, while authoring
/// is leased. This remains advisory: cache qualification may never reject save.
pub(crate) fn capture_scene_delta_base(
    project_root: &Path,
    scene_id: SceneId,
    live: &usd_bevy::LiveStage,
) -> Option<SceneDeltaBase> {
    let changes = live.snapshot_persisted_changes();
    if !changes_preserve_sealed_closure_and_variants(live, None, &changes) {
        return None;
    }
    let result = (|| -> Result<SceneDeltaBase> {
        let path = crate::project::scene::authoring::scene_path(project_root, scene_id);
        let baseline = live
            .persisted_source_root_bytes()
            .context("no persisted notice baseline")?;
        let disk_root = fs::read(&path).context("read canonical root bytes before save")?;
        let baseline_bytes: &[u8] = baseline.as_ref();
        ensure!(
            baseline_bytes == disk_root.as_slice(),
            "canonical root changed outside the persisted notice interval"
        );
        live.opened_source_proof()?
            .validate_non_root_and_bindings(&path)?;
        let base_root_stage = open_root_layer_only_stage_from_bytes("delta-base", baseline_bytes)?
            .context("sublayered Scene root requires full cache rebuild")?;
        ensure!(
            changes_preserve_sealed_closure_and_variants(live, Some(&base_root_stage), &changes),
            "baseline root property edits require full cache rebuild"
        );
        let variants = collect_stage_variant_selections(&live.stage)?;
        let config_hash = super::hydration::default_project_cache_config_hash();
        let revision = scene_revision_identity_from_sealed_live_and_root(
            project_root,
            scene_id,
            RuntimeProfile::NativeMedium,
            config_hash,
            live,
            baseline_bytes,
            &base_root_stage,
            &variants,
        )?;
        let stage_context =
            compute_stage_composition_context_from_parts(&base_root_stage, &variants)?;
        Ok(SceneDeltaBase {
            revision,
            stage_context,
            variants,
            base_root_stage,
        })
    })();
    match result {
        Ok(base) => Some(base),
        Err(error) => {
            log::debug!("Scene delta base unavailable; using full cache rebuild: {error:#}");
            None
        }
    }
}

/// Precomputed target revision identity derived from an already-open sealed
/// live stage after verified canonical persistence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PrecomputedAdvanceIdentity {
    Scene(CacheRevisionIdentity),
    Project {
        config_hash: HashDigest,
        target_content_hash: HashDigest,
        revision_digest: HashDigest,
    },
}

/// Advisory delta hint and precomputed post-save revision identities derived
/// from the verified canonical save without reopening the composed USD stage.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SavedSceneCacheQualification {
    pub(crate) delta_hint: Option<SceneDeltaHint>,
    pub(crate) precomputed_identities: HashMap<String, PrecomputedAdvanceIdentity>,
}

/// Collect every root-layer field that can influence external dependency
/// discovery, resolver lookups, composition arcs, variant selections, or
/// prim activation so precomputed sealed identities fail closed if any of
/// these changed relative to the originally opened root layer.
fn collect_root_dependency_fields(
    stage: &openusd::usd::Stage,
) -> Result<BTreeMap<(String, String), Value>> {
    let root = stage.root_layer();
    let guard = root
        .try_borrow()
        .context("borrow root layer to verify external closure invariance")?;
    let data = guard.data();
    let mut snapshot = BTreeMap::new();
    let mut dep_prims = BTreeSet::new();

    for spec_path in data.spec_paths() {
        let Some(fields) = data.list_fields(&spec_path) else {
            continue;
        };
        let path_str = spec_path.as_str();
        let in_variant = path_str.contains('{');
        let mut spec_has_dependency = in_variant;
        for field in fields {
            let is_structural_or_dep_field = in_variant
                || matches!(
                    field.as_str(),
                    "active"
                        | "assetInfo"
                        | "clips"
                        | "clipSets"
                        | "colorConfiguration"
                        | "expressionVariables"
                        | "inheritPaths"
                        | "instanceable"
                        | "layerRelocates"
                        | "payload"
                        | "references"
                        | "relocates"
                        | "specializes"
                        | "subLayers"
                        | "subLayerOffsets"
                        | "variantSelection"
                        | "variantSetNames"
                );
            if is_structural_or_dep_field {
                if let Some(value) = data.try_field(&spec_path, &field)? {
                    snapshot.insert((path_str.to_owned(), field), value.into_owned());
                    spec_has_dependency = true;
                }
                continue;
            }
            if field == sdf::FieldKey::TypeName.as_str() {
                if let Some(value) = data.try_field(&spec_path, &field)?
                    && matches!(
                        value.as_ref(),
                        Value::Token(name)
                            if sdf::ValueTypeName::ASSET.has_alias(name)
                                || sdf::ValueTypeName::ASSET_ARRAY.has_alias(name)
                    )
                {
                    snapshot.insert((path_str.to_owned(), field), value.into_owned());
                    spec_has_dependency = true;
                }
                continue;
            }
            match data.field_kind(&spec_path, &field)? {
                Some(kind) if !value_kind_may_hold_asset_path(kind) => continue,
                Some(_) | None => {}
            }
            if let Some(value) = data.try_field(&spec_path, &field)?
                && value_contains_asset_path(value.as_ref())
            {
                snapshot.insert((path_str.to_owned(), field), value.into_owned());
                spec_has_dependency = true;
            }
        }
        if spec_has_dependency {
            let mut ancestor = spec_path.prim_path();
            while !ancestor.is_abs_root() {
                dep_prims.insert(ancestor.clone());
                let Some(parent) = ancestor.parent() else {
                    break;
                };
                ancestor = parent;
            }
        }
    }

    for prim_path in dep_prims {
        if let Some(value) = data.try_field(&prim_path, sdf::FieldKey::Specifier.as_str())? {
            snapshot.insert(
                (
                    prim_path.as_str().to_owned(),
                    sdf::FieldKey::Specifier.as_str().to_owned(),
                ),
                value.into_owned(),
            );
        }
    }
    Ok(snapshot)
}

/// Called only after canonical save succeeds, before releasing the authoring
/// lease. Include generated timeline notices emitted during save. The new
/// snapshot must match the saved live root and the original non-root closure.
/// A changed stage context uses full rebuild (including generated time-range
/// changes which may not have a precise sparse notice), while still
/// precomputing sealed post-save revision identities whenever the non-root
/// closure and root dependency fields remain invariant.
pub(crate) fn complete_scene_delta_save(
    project_root: &Path,
    scene_id: SceneId,
    live: &usd_bevy::LiveStage,
    base: Option<SceneDeltaBase>,
) -> SavedSceneCacheQualification {
    let changes = live.snapshot_persisted_changes();
    let result = (|| -> Result<(
        SavedSceneCacheQualification,
        Option<openusd::ar::SharedBuffer>,
    )> {
        ensure!(
            !stage_has_dirty_non_root_layers(&live.stage)
                && !stage_root_layer_has_sublayers(&live.stage),
            "dirty non-root or sublayered stage requires full reopening"
        );
        let path = crate::project::scene::authoring::scene_path(project_root, scene_id);
        let saved_bytes = fs::read(&path).context("read canonical root bytes after save")?;
        live.opened_source_proof()?
            .validate_non_root_and_bindings(&path)?;
        let saved_root_stage = open_root_layer_only_stage_from_bytes("delta-saved", &saved_bytes)?
            .context("sublayered saved Scene root requires full cache rebuild")?;
        ensure!(
            usd_bevy::authoring::export_stage_string(&live.stage)?
                == usd_bevy::authoring::export_stage_string(&saved_root_stage)?,
            "saved canonical root differs from live authored root"
        );

        let delta_changes_valid = base.as_ref().is_some_and(|base| {
            live.persisted_source_root_bytes().is_some()
                && changes_preserve_sealed_closure_and_variants(
                    live,
                    Some(&base.base_root_stage),
                    &changes,
                )
        });
        if !delta_changes_valid {
            let opened_root_bytes = live
                .opened_root_bytes()
                .context("live stage has no sealed opened root bytes")?;
            let opened_root_stage = open_root_layer_only_stage_from_bytes(
                "sealed-opened",
                opened_root_bytes.as_ref(),
            )?
            .context("sublayered opened Scene root requires full reopening")?;
            ensure!(
                collect_root_dependency_fields(&opened_root_stage)?
                    == collect_root_dependency_fields(&saved_root_stage)?,
                "saved root layer changed external dependencies or composition arcs"
            );
        }

        let variants = match base.as_ref() {
            Some(base) if delta_changes_valid => base.variants.clone(),
            _ => collect_stage_variant_selections(&live.stage)?,
        };
        let stage_composition =
            compute_stage_composition_context_from_parts(&saved_root_stage, &variants)?;
        ensure!(
            stage_composition
                == compute_stage_composition_context_from_parts(&live.stage, &variants)?,
            "saved canonical stage context differs from live stage"
        );

        let complete = super::generic::source_identity_from_opened_stage_with_root(
            live,
            Some(&saved_bytes),
            stage_composition,
        )?;
        let config_hash = super::hydration::default_project_cache_config_hash();
        let target = scene_revision_identity_from_sealed_source_and_root(
            project_root,
            scene_id,
            RuntimeProfile::NativeMedium,
            config_hash,
            &complete,
            &saved_root_stage,
            &variants,
        )?;

        let mut precomputed_identities = HashMap::new();
        precomputed_identities.insert(
            ProjectCacheTarget::Scene {
                id: scene_id.to_string(),
            }
            .key(),
            PrecomputedAdvanceIdentity::Scene(target.clone()),
        );

        if let Ok(manifest) =
            crate::project::catalog::manifest_store::ManifestStore::read_validated(project_root)
            && manifest.raw().root == usd_project::ProjectRoot::Scene(scene_id)
            && let Ok(project_identity) = ProjectCacheIdentity::for_project(
                project_root,
                ProjectCacheTarget::ProjectRoot,
                RuntimeProfile::NativeMedium,
                config_hash,
            )
            && let Ok(revision_digest) = project_identity
                .revision_digest_from_sealed_source_identity(project_root, &complete)
        {
            precomputed_identities.insert(
                ProjectCacheTarget::ProjectRoot.key(),
                PrecomputedAdvanceIdentity::Project {
                    config_hash,
                    target_content_hash: project_identity.target_content_hash,
                    revision_digest,
                },
            );
        }

        let (delta_hint, next_root) = if delta_changes_valid {
            let base = base.expect("delta_changes_valid requires Some(base)");
            let hint = SceneDeltaHint::from_persisted(
                Some(base.revision.digest()),
                Some(target.digest()),
                changes,
            );
            let qualified_hint = (base.stage_context == stage_composition
                && hint.has_complete_interval())
            .then_some(hint);
            (
                qualified_hint,
                Some(openusd::ar::SharedBuffer::new(saved_bytes)),
            )
        } else {
            (None, None)
        };

        Ok((
            SavedSceneCacheQualification {
                delta_hint,
                precomputed_identities,
            },
            next_root,
        ))
    })();
    match result {
        Ok((qualification, root)) => {
            live.complete_persisted_save(root);
            qualification
        }
        Err(error) => {
            log::debug!(
                "Scene save cache qualification unavailable; falling back to reopen: {error:#}"
            );
            live.complete_persisted_save(None);
            SavedSceneCacheQualification::default()
        }
    }
}

/// Reason why incremental classification or execution fell back to a clean full build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FullRebuildReason {
    MissingBaseRevision,
    BaseRevisionCorruptOrIncompatible,
    UnqualifiedChangeChain,
    TruncatedOrEmptyChangeChain,
    InvalidPath,
    RootResync,
    MemberCompositionChanged,
    ExternalOrRootCompositionChanged,
    StageRootMetadataChanged,
    UnknownPrimInfoChange,
    UnknownTransformTarget,
    UnknownGeometryTarget,
    UnrecognizedProperty,
    StructuralResync,
    MemberEntriesChanged,
}

/// Deterministic incremental update plan derived from persisted USD notices.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum IncrementalUpdatePlan {
    FullRebuild { reason: FullRebuildReason },
    Incremental(IncrementalWorkSet),
}

/// Minimal sets of owned prims requiring targeted updates.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct IncrementalWorkSet {
    pub(crate) metadata_prims: BTreeSet<String>,
    pub(crate) transform_prims: BTreeSet<String>,
    pub(crate) geometry_prims: BTreeSet<String>,
    pub(crate) material_prims: BTreeSet<String>,
    pub(crate) refresh_all_materials: bool,
    pub(crate) animation_prims: BTreeSet<String>,
    pub(crate) refresh_all_animations: bool,
}

impl IncrementalWorkSet {
    pub(crate) fn is_empty(&self) -> bool {
        self.metadata_prims.is_empty()
            && self.transform_prims.is_empty()
            && self.geometry_prims.is_empty()
            && self.material_prims.is_empty()
            && !self.refresh_all_materials
            && self.animation_prims.is_empty()
            && !self.refresh_all_animations
    }
}

/// Coarse property impact class used by [`classify_scene_changes`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PropertyChangeClass {
    MetadataOnly,
    TransformOnly,
    Geometry,
    Material,
    Animation,
    Unknown,
}

/// Classify a single USD property name into its conservative cache impact class.
///
/// Any property not recognized as a known safe category returns
/// [`PropertyChangeClass::Unknown`] so callers fall back to a full rebuild
/// rather than risking stale derived artifacts.
pub(crate) fn classify_property_name(property: &str) -> PropertyChangeClass {
    // BIM / semantic metadata and authored presentation labels.
    if property.starts_with("bim:")
        || property.starts_with("ifc:")
        || property.starts_with("custom:")
        || property.starts_with("usdhub:")
        || property.starts_with("classification:")
        || property.starts_with("pset:")
        || property.starts_with("customData:")
        || matches!(
            property,
            "ui:displayName"
                | "customData"
                | "comment"
                | "documentation"
                | "visibility"
                | "purpose"
        )
    {
        return PropertyChangeClass::MetadataOnly;
    }

    // Transform-only attributes (occurrence transform without geometry re-encoding).
    if property == "xformOpOrder" || property.starts_with("xformOp:") {
        return PropertyChangeClass::TransformOnly;
    }

    // Material / shader / texture / display-color attributes.
    if property == "material:binding"
        || property.starts_with("material:binding:")
        || property.starts_with("inputs:")
        || property.starts_with("outputs:")
        || matches!(
            property,
            "primvars:displayColor"
                | "primvars:displayOpacity"
                | "info:id"
                | "info:implementationSource"
                | "info:sourceAsset"
        )
    {
        return PropertyChangeClass::Material;
    }

    // Skeletal / blend-shape / stage-time animation attributes.
    if matches!(
        property,
        "translations"
            | "rotations"
            | "scales"
            | "blendShapeWeights"
            | "skel:animationSource"
            | "skel:skeleton"
            | "skel:joints"
            | "skel:blendShapes"
            | "skel:blendShapeTargets"
            | "primvars:skel:jointIndices"
            | "primvars:skel:jointWeights"
            | "primvars:skel:geomBindTransform"
            | "startTimeCode"
            | "endTimeCode"
            | "timeCodesPerSecond"
            | "framesPerSecond"
    ) {
        return PropertyChangeClass::Animation;
    }

    // Geometry vertices, topology, normals, and render primvars.
    if property.starts_with("primvars:st")
        || property.starts_with("primvars:uv")
        || property.starts_with("primvars:normals")
        || property.starts_with("primvars:tangents")
        || matches!(
            property,
            "points"
                | "faceVertexCounts"
                | "faceVertexIndices"
                | "normals"
                | "extent"
                | "subdivisionScheme"
                | "orientation"
                | "doubleSided"
                | "cornerIndices"
                | "cornerSharpnesses"
                | "creaseIndices"
                | "creaseLengths"
                | "creaseSharpnesses"
                | "holeIndices"
                | "radius"
                | "size"
                | "height"
                | "axis"
        )
    {
        return PropertyChangeClass::Geometry;
    }

    PropertyChangeClass::Unknown
}

/// Classify a persisted [`SceneDeltaHint`] against a verified base [`SceneCacheIndex`]
/// and current Scene member roots.
pub(crate) fn classify_scene_changes(
    hint: &SceneDeltaHint,
    base_index: &SceneCacheIndex,
    member_roots: &HashSet<String>,
) -> IncrementalUpdatePlan {
    if hint.truncated || hint.changes.is_empty() {
        return IncrementalUpdatePlan::FullRebuild {
            reason: FullRebuildReason::TruncatedOrEmptyChangeChain,
        };
    }

    let owned_prims: HashSet<&str> = base_index
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            SceneCacheEntryKind::OwnedPrim { prim_path } => Some(prim_path.as_str()),
            SceneCacheEntryKind::ChildScene { .. } | SceneCacheEntryKind::ChildModel { .. } => None,
        })
        .collect();

    let owned_mesh_prims: HashSet<&str> = base_index
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            SceneCacheEntryKind::OwnedPrim { prim_path } if entry.geometry.is_some() => {
                Some(prim_path.as_str())
            }
            _ => None,
        })
        .collect();

    let mut work = IncrementalWorkSet::default();

    // A structural resync does not reveal the old dependency role of a
    // removed/replaced prim. A clean full build is the bounded safe policy
    // until old AND new cross-subtree dependencies can be qualified.
    for change in &hint.changes {
        for resync in &change.resynced {
            if usd_bevy::validate_prim_path(resync).is_err() {
                return IncrementalUpdatePlan::FullRebuild {
                    reason: FullRebuildReason::InvalidPath,
                };
            }
            let normalized = usd_bevy::normalize_prim_path(resync);
            let reason = if normalized == "/" || normalized == "/SceneRoot" {
                FullRebuildReason::RootResync
            } else if touches_member_root(&normalized, member_roots) {
                FullRebuildReason::MemberCompositionChanged
            } else if !usd_bevy::is_descendant_or_self("/SceneRoot", &normalized) {
                FullRebuildReason::ExternalOrRootCompositionChanged
            } else {
                FullRebuildReason::StructuralResync
            };
            return IncrementalUpdatePlan::FullRebuild { reason };
        }
    }

    for change in &hint.changes {
        for info_path in &change.changed_info {
            let prim = usd_bevy::normalize_prim_path(usd_bevy::prim_of(info_path));
            let Some(property) = usd_bevy::property_of(info_path) else {
                return IncrementalUpdatePlan::FullRebuild {
                    reason: FullRebuildReason::UnknownPrimInfoChange,
                };
            };
            if touches_member_root(&prim, member_roots) {
                return IncrementalUpdatePlan::FullRebuild {
                    reason: FullRebuildReason::MemberCompositionChanged,
                };
            }
            let class = classify_property_name(property);
            if prim == "/" || prim == "/SceneRoot" {
                if class == PropertyChangeClass::Animation {
                    work.refresh_all_animations = true;
                    continue;
                }
                return IncrementalUpdatePlan::FullRebuild {
                    reason: FullRebuildReason::StageRootMetadataChanged,
                };
            }
            if !usd_bevy::is_descendant_or_self("/SceneRoot", &prim) {
                match class {
                    PropertyChangeClass::Material => {
                        work.refresh_all_materials = true;
                        continue;
                    }
                    PropertyChangeClass::Animation => {
                        work.refresh_all_animations = true;
                        continue;
                    }
                    _ => {
                        return IncrementalUpdatePlan::FullRebuild {
                            reason: FullRebuildReason::ExternalOrRootCompositionChanged,
                        };
                    }
                }
            }

            match class {
                PropertyChangeClass::MetadataOnly => {
                    if owned_prims.contains(prim.as_str()) {
                        work.metadata_prims.insert(prim);
                    }
                }
                PropertyChangeClass::TransformOnly => {
                    if owned_prims.contains(prim.as_str()) {
                        work.transform_prims.insert(prim);
                    } else {
                        return IncrementalUpdatePlan::FullRebuild {
                            reason: FullRebuildReason::UnknownTransformTarget,
                        };
                    }
                }
                PropertyChangeClass::Geometry => {
                    if owned_prims.contains(prim.as_str()) {
                        work.geometry_prims.insert(prim);
                    } else {
                        return IncrementalUpdatePlan::FullRebuild {
                            reason: FullRebuildReason::UnknownGeometryTarget,
                        };
                    }
                }
                PropertyChangeClass::Material => {
                    if owned_mesh_prims.contains(prim.as_str()) {
                        work.material_prims.insert(prim);
                    } else {
                        // A Material or Shader prim (or ancestor binding) changed:
                        // refresh material payloads without re-extracting geometry.
                        work.refresh_all_materials = true;
                    }
                }
                PropertyChangeClass::Animation => {
                    if owned_mesh_prims.contains(prim.as_str()) {
                        work.animation_prims.insert(prim);
                    } else {
                        // A SkelAnimation or Skeleton prim changed: refresh animation
                        // blobs without re-extracting static geometry.
                        work.refresh_all_animations = true;
                    }
                }
                PropertyChangeClass::Unknown => {
                    return IncrementalUpdatePlan::FullRebuild {
                        reason: FullRebuildReason::UnrecognizedProperty,
                    };
                }
            }
        }
    }

    IncrementalUpdatePlan::Incremental(work)
}

fn touches_member_root(path: &str, member_roots: &HashSet<String>) -> bool {
    member_roots.iter().any(|member| {
        usd_bevy::is_descendant_or_self(member, path)
            || usd_bevy::is_descendant_or_self(path, member)
    })
}
