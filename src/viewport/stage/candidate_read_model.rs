//! Generation-scoped presentation data during a cache-first Project open.
//! No LiveStage, ECS entity mapping, semantic writer or history authority is
//! transferred here. The old canonical resources remain intact for rollback.

use bevy::prelude::{Resource, World};
use usd_semantic::SemanticConfig;
use viewport_protocol::HierarchySource;

use super::StageInfo;
use crate::cache::SceneCacheStore;
use crate::cache::contract::{ProjectCacheTarget, SceneCacheDescriptorV3};
use crate::cache::scene::hierarchy::{
    build_logical_hierarchy_from_cache, cache_has_populated_hierarchy,
};
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::service::ProjectStageActivationTarget;
use crate::semantic::viewport::SemanticSyncState;
use crate::viewport::rendering::scene::{
    CurrentHierarchyProjection, SceneAnchorIndex, SelectedPrim, SelectedTargets,
};

#[derive(Resource)]
pub(crate) struct CandidateReadModel {
    descriptor: SceneCacheDescriptorV3,
    metadata_prepared: bool,
    source_proof: Option<usd_bevy::live::SourceFingerprint>,
    timeline: Option<crate::cache::scene::payload::SceneTimelineDomain>,
    cached_clock: Option<crate::animation::UsdStageTime>,
    pub(crate) info: StageInfo,
    pub(crate) index: SceneAnchorIndex,
    pub(crate) projection: CurrentHierarchyProjection,
    pub(crate) selection: SelectedTargets,
    pub(crate) selected_prim: SelectedPrim,
    pub(crate) semantic: SemanticSyncState,
}

impl CandidateReadModel {
    /// Capture the existing canonical semantic configuration on the owning world.
    /// An absent resource has the same default as SemanticSyncState::default().
    pub(crate) fn effective_semantic_config(world: &World) -> SemanticConfig {
        world
            .get_resource::<SemanticSyncState>()
            .map(SemanticSyncState::config)
            .unwrap_or_default()
    }

    pub(crate) fn pending(target: &ProjectStageActivationTarget, generation: u64) -> Option<Self> {
        let descriptor = match target.scene_cache.as_ref() {
            Some(cache) => cache.descriptor.clone(),
            None => SceneCacheStore::new(&target.project_root)
                .load_descriptor(metadata_scene(target)?)
                .ok()??,
        };
        if !metadata_descriptor_qualifies(target, &descriptor) {
            return None;
        }
        let mut index = SceneAnchorIndex::default();
        index.mark_logical_hierarchy_unavailable(generation);
        let info = StageInfo {
            activation_generation: generation,
            path: target.path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        Some(Self {
            descriptor,
            metadata_prepared: false,
            source_proof: None,
            timeline: None,
            cached_clock: None,
            info,
            index,
            projection: CurrentHierarchyProjection::empty(HierarchySource::Prim, 0),
            selection: SelectedTargets::default(),
            selected_prim: SelectedPrim::default(),
            semantic: SemanticSyncState::from_cached_read_model(
                Default::default(),
                None,
                generation,
            ),
        })
    }

    pub(crate) fn prepare(
        target: &ProjectStageActivationTarget,
        generation: u64,
        config: SemanticConfig,
    ) -> Option<Self> {
        Self::prepare_with_source(target, generation, config, None)
    }

    pub(crate) fn prepare_with_source(
        target: &ProjectStageActivationTarget,
        generation: u64,
        config: SemanticConfig,
        qualified_source: Option<&crate::cache::identity::QualifiedSceneSource>,
    ) -> Option<Self> {
        let mut candidate = Self::prepare_components(target, generation, config)?;
        let proof = match qualified_source {
            Some((identity, proof)) => {
                // The worker has already verified these exact inputs. Never
                // reuse evidence for a newer descriptor or different recipe.
                let descriptor = &candidate.descriptor;
                if metadata_scene(target) != Some(descriptor.scene_id)
                    || descriptor.revision_identity != Some(identity.digest())
                    || descriptor.source_content_hash != Some(identity.source_closure_digest)
                    || identity.projection_recipe_digest != crate::cache::identity::projection_recipe_digest(
                        viewport_protocol::RuntimeProfile::NativeMedium, descriptor.config_hash,
                    )
                    || identity.schema_digest != crate::cache::identity::current_cache_schema_digest()
                {
                    return None;
                }
                proof.clone()
            }
            None => prepare_source_proof(target, &candidate.descriptor).ok()?,
        };
        // is_qualified_for still revalidates the live source and descriptor at
        // publication, and canonical reconciliation still checks sealed USD.
        candidate.source_proof = Some(proof);
        candidate.metadata_prepared = true;
        Some(candidate)
    }

    // Missing or incompatible components are ordinary cache misses.
    fn prepare_components(
        target: &ProjectStageActivationTarget,
        generation: u64,
        config: SemanticConfig,
    ) -> Option<Self> {
        let store = SceneCacheStore::new(&target.project_root);
        let metadata;
        let cache = if let Some(cache) = target.scene_cache.as_ref() {
            cache
        } else {
            metadata = store
                .load_read_metadata_inputs(metadata_scene(target)?)
                .ok()??;
            &metadata
        };
        let presentation = crate::document::stage_project::stage_presentation_context_from_project(
            target.presentation.clone(),
        );
        if !metadata_descriptor_qualifies(target, &cache.descriptor) {
            return None;
        }
        let mut index = SceneAnchorIndex::default();
        let mut projection = CurrentHierarchyProjection::empty(HierarchySource::Prim, 0);
        if cache_has_populated_hierarchy(cache) {
            match build_logical_hierarchy_from_cache(
                cache,
                Some(&target.project_root),
                Some(&presentation),
            ) {
                Ok(rows) => {
                    projection = index.install_logical_hierarchy(rows, generation);
                }
                Err(error) => {
                    log::warn!("[project-cache] candidate hierarchy unavailable: {error:#}");
                    index.mark_logical_hierarchy_unavailable(generation);
                }
            }
        } else {
            index.mark_logical_hierarchy_unavailable(generation);
        }
        let snapshot = store
            .load_bim_snapshot(cache, config.hash())
            .unwrap_or_else(|error| {
                log::warn!("[project-cache] candidate BIM component unavailable: {error:#}");
                None
            });
        let semantic = SemanticSyncState::from_cached_read_model(config, snapshot, generation);
        let timeline = store
            .load_timeline_domain(&cache.descriptor)
            .unwrap_or_else(|error| {
                log::warn!("[project-cache] candidate timeline unavailable: {error:#}");
                None
            });
        if !index.logical_hierarchy_available()
            && semantic.snapshot().is_none()
            && timeline.is_none()
        {
            return None;
        }
        let info = StageInfo {
            activation_generation: generation,
            path: target.path.to_string_lossy().into_owned(),
            prim_count: usize::try_from(cache.descriptor.prim_count).unwrap_or(usize::MAX),
            prim_count_ready: cache.descriptor.prim_count_ready,
            ..Default::default()
        };
        Some(Self {
            descriptor: cache.descriptor.clone(),
            metadata_prepared: false,
            source_proof: None,
            timeline,
            cached_clock: None,
            info,
            index,
            projection,
            selection: Default::default(),
            selected_prim: Default::default(),
            semantic,
        })
    }

    pub(crate) fn is_qualified_for(&self, target: &ProjectStageActivationTarget) -> bool {
        self.has_metadata()
            && self.info.path == target.path.to_string_lossy()
            && metadata_descriptor_qualifies(target, &self.descriptor)
            && self.source_proof.as_ref().is_some_and(|proof| {
                validate_current_source(target, &self.descriptor, proof).is_ok()
            })
            && metadata_descriptor_qualifies(target, &self.descriptor)
    }

    pub(crate) fn has_metadata(&self) -> bool {
        self.index.logical_hierarchy_available()
            || self.semantic.snapshot().is_some()
            || self.timeline.is_some()
            || self.cached_clock.is_some()
    }

    pub(crate) fn timeline_domain(
        &self,
    ) -> Option<crate::cache::scene::payload::SceneTimelineDomain> {
        self.timeline
    }

    pub(crate) fn install_cached_clock(
        &mut self,
        domain: crate::cache::scene::payload::SceneTimelineDomain,
    ) {
        let mut clock = crate::animation::UsdStageTime::default();
        clock.prepare_domain_preview(Some(domain));
        clock.playback_readiness = viewport_protocol::TimelinePlaybackReadiness::CachedReady;
        clock.initialized = true;
        clock.playing = true;
        self.cached_clock = Some(clock);
    }

    pub(crate) fn cached_clock_mut(&mut self) -> Option<&mut crate::animation::UsdStageTime> {
        self.cached_clock.as_mut()
    }

    pub(crate) fn cached_clock(&self) -> Option<crate::animation::UsdStageTime> {
        self.cached_clock
    }

    pub(crate) fn cached_playback_ready(&self) -> bool {
        self.cached_clock.is_some_and(|clock| {
            clock.playback_readiness == viewport_protocol::TimelinePlaybackReadiness::CachedReady
        })
    }

    /// Never publish the retained previous document's mutable clock as the
    /// candidate's timeline, even when its own cache component is missing.
    pub(crate) fn timeline_clock(&self) -> crate::animation::UsdStageTime {
        if let Some(clock) = self.cached_clock {
            return clock;
        }
        let mut clock = crate::animation::UsdStageTime::default();
        clock.prepare_domain_preview(self.timeline);
        clock
    }

    pub(crate) fn descriptor(&self) -> &SceneCacheDescriptorV3 {
        &self.descriptor
    }

    /// Drop an incompatible semantic component without affecting logical rows.
    pub(crate) fn reconcile_semantic_config(&mut self, world: &World) {
        let current = Self::effective_semantic_config(world);
        if current.hash() != self.semantic.config().hash() {
            self.semantic = SemanticSyncState::from_cached_read_model(
                current,
                None,
                self.info.activation_generation,
            );
        }
    }

    pub(crate) fn install_pending(mut self, world: &mut World) {
        if self.metadata_prepared || self.has_metadata() {
            return;
        }
        self.reconcile_semantic_config(world);
        world.insert_resource(self);
    }

    pub(crate) fn matches_pending(&self, world: &World) -> bool {
        world.get_resource::<Self>().is_some_and(|pending| {
            !pending.metadata_prepared
                && pending.info.activation_generation == self.info.activation_generation
                && pending.info.path == self.info.path
                && pending.descriptor == self.descriptor
        })
    }

    pub(crate) fn install_if_pending(mut self, world: &mut World) {
        if !self.metadata_prepared || !self.matches_pending(world) {
            return;
        }
        // Defensive final check: a prepared result must contain a usable
        // component. An empty pending plane may remain until canonical open.
        self.reconcile_semantic_config(world);
        if !self.has_metadata() {
            return;
        }
        // The metadata worker must never restart an already playing preview.
        self.cached_clock = world.get_resource::<Self>().and_then(Self::cached_clock);
        self.source_proof = None;
        world.insert_resource(self);
    }

    pub(crate) fn contains_anchor(&self, anchor: &viewport_protocol::SceneAnchor) -> bool {
        self.index.contains_logical_anchor(anchor)
            || (anchor == &viewport_protocol::SceneAnchor::active_session(anchor.prim_path.clone())
                && self.semantic.contains_occurrence(&anchor.prim_path))
    }

    pub(crate) fn take(world: &mut World, generation: u64) -> Option<Self> {
        if world
            .get_resource::<Self>()
            .is_some_and(|candidate| candidate.info.activation_generation == generation)
        {
            world.remove_resource::<Self>()
        } else {
            None
        }
    }
}

fn prepare_source_proof(
    target: &ProjectStageActivationTarget,
    descriptor: &SceneCacheDescriptorV3,
) -> anyhow::Result<usd_bevy::live::SourceFingerprint> {
    let (identity, proof) = crate::cache::identity::load_scene_source_qualification(
        &target.project_root,
        descriptor.scene_id,
        viewport_protocol::RuntimeProfile::NativeMedium,
        descriptor.config_hash,
    )?.ok_or_else(|| anyhow::anyhow!("source qualification record unavailable"))?;
    anyhow::ensure!(
        descriptor.revision_identity == Some(identity.digest())
            && descriptor.source_content_hash == Some(identity.source_closure_digest),
        "metadata does not match the opened Scene revision"
    );
    Ok(proof)
}

fn validate_current_source(
    target: &ProjectStageActivationTarget,
    descriptor: &SceneCacheDescriptorV3,
    proof: &usd_bevy::live::SourceFingerprint,
) -> anyhow::Result<()> {
    let root = &target.project_root;
    let manifest = ManifestStore::read_current_canonical(root)?;
    anyhow::ensure!(
        manifest.raw().project_id == target.project_id,
        "Project identity changed"
    );
    if let project_protocol::ProjectStageTarget::ProjectRoot(expected) = &target.target {
        anyhow::ensure!(
            &manifest.raw().root == expected,
            "Project root target changed"
        );
    }
    let cache_target = ProjectCacheTarget::Scene {
        id: descriptor.scene_id.to_string(),
    };
    let hash = crate::project::assets::closure::target_content_hash_from_manifest(
        root,
        &manifest,
        &cache_target,
    )?;
    anyhow::ensure!(
        descriptor.source_content_hash == Some(hash),
        "managed Scene source changed"
    );
    proof.validate_current(&target.path)?;
    anyhow::ensure!(
        ManifestStore::read_current_canonical(root)?.raw() == manifest.raw(),
        "Project manifest changed during source validation"
    );
    Ok(())
}

fn metadata_scene(target: &ProjectStageActivationTarget) -> Option<usd_project::SceneId> {
    match target.target {
        project_protocol::ProjectStageTarget::Scene(scene)
        | project_protocol::ProjectStageTarget::ProjectRoot(usd_project::ProjectRoot::Scene(
            scene,
        )) => Some(scene),
        _ => None,
    }
}

// This is an admission-time descriptor/intent check, not a second USD stage
// traversal. Canonical reconciliation separately compares the actual opened
// source closure before reusing provisional metadata.
fn metadata_descriptor_qualifies(
    target: &ProjectStageActivationTarget,
    descriptor: &SceneCacheDescriptorV3,
) -> bool {
    metadata_scene(target) == Some(descriptor.scene_id)
        && matches!(
            descriptor.state,
            crate::cache::contract::SceneCacheState::Partial
                | crate::cache::contract::SceneCacheState::Ready
        )
        && descriptor.revision_identity.is_some()
        && descriptor.source_content_hash.is_some()
        && SceneCacheStore::new(&target.project_root)
            .read_metadata_descriptor_is_current(descriptor)
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/stage/candidate_read_model_tests.rs"]
mod tests;
