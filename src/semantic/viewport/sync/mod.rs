mod action;
mod changed_info;
mod classification_catalogue;
mod delivery;
mod delivery_worker;
mod derived;
mod identity;
mod initial_worker;
mod remote;
mod subtree;

pub(crate) use remote::{
    SemanticSyncRuntimeResource, convert_semantic_sync_request, process_semantic_sync_requests,
};

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

pub(crate) use action::SubtreeUpdateError;
pub(in crate::semantic::viewport) use action::{SemanticExtractionOutcome, SemanticSyncAction};
pub(in crate::semantic::viewport) use changed_info::changed_info_update;
pub(in crate::semantic::viewport) use delivery::{
    RuntimePayloadPolicy, attach_render_blobs_to_action, queue_runtime_delivery,
};
pub(crate) use delivery::{drain_runtime_delivery_results, flush_pending_runtime_delivery};
pub(crate) use delivery_worker::RuntimeDeliveryRuntime;
pub(in crate::semantic::viewport) use derived::try_flush_deferred_derived_transforms;
pub(in crate::semantic::viewport) use initial_worker::ActiveInitialSemanticJob;
pub(crate) use initial_worker::InitialSemanticWorker;
pub(in crate::semantic::viewport) use subtree::resync_subtree_update;

use bevy::prelude::World;
use usd_bevy::{LiveRevision, LiveStage, PendingStageChanges};
use usd_model::{HashDigest, SnapshotSource};
use usd_semantic::{SemanticConfig, SemanticExtractor};

use super::diff::SemanticDiffState;
use super::state::SemanticSyncState;
use super::worker::SemanticWorkingStore;
use crate::bim::{BimReadIndex, BimReadService};
use crate::semantic::store::DerivedIndexLoadSource;
use initial_worker::{
    InitialDerivedSource, InitialSemanticEvent, InitialSemanticJobKey, InitialSemanticWork,
};

/// Synchronize the semantic working store from the retained live-stage batch.
///
/// This is an exclusive system because `LiveStage` is a non-send resource and
/// extraction must borrow its OpenUSD stage while the resulting ECS resource
/// state is updated. It runs after `LiveStagePlugin` has drained the batch.
pub(crate) fn synchronize_live_stage(world: &mut World) {
    let started = Instant::now();
    synchronize_live_stage_inner(world);
    if let Some(mut counters) =
        world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
    {
        counters.total_semantic_postupdate_ms += started.elapsed().as_secs_f64() * 1000.0;
    }
}

fn synchronize_live_stage_inner(world: &mut World) {
    if world.get_non_send::<LiveStage>().is_none() {
        cancel_and_discard_initial_worker(world);
        return;
    }

    if let Some(mut c) =
        world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
    {
        c.semantic_sync_calls += 1;
    }

    let info = (|| {
        let live = world.get_non_send::<LiveStage>()?;
        let pending_batch = world.resource::<PendingStageChanges>().batch().cloned();
        let state = world.resource::<SemanticSyncState>();
        let activation_generation = identity::activation_generation(world);
        let is_dirty_working = !live.snapshot_persisted_changes().is_empty() || live.has_changes();
        Some((
            live.session_id(),
            live.current_revision(),
            is_dirty_working,
            live.opened_source_path(),
            pending_batch,
            activation_generation,
            state.config().hash(),
        ))
    })();

    let Some((
        session_id,
        live_revision,
        is_dirty_working,
        opened_source_path,
        pending_batch,
        activation_generation,
        config_hash,
    )) = info
    else {
        return;
    };

    reconcile_active_initial_job(
        world,
        activation_generation,
        session_id,
        live_revision,
        config_hash,
        is_dirty_working,
        pending_batch.is_some(),
    );
    drain_initial_semantic_events(
        world,
        activation_generation,
        session_id,
        live_revision,
        config_hash,
        is_dirty_working,
        pending_batch.is_some(),
    );

    if pending_batch.is_none() {
        derived::try_flush_deferred_derived_transforms(world, false);
    }

    if world
        .resource::<SemanticSyncState>()
        .active_initial_job
        .is_some()
        && !is_dirty_working
        && pending_batch.is_none()
    {
        return;
    }

    let (has_snapshot, previous_session, previous_revision, previous_activation_generation) = {
        let state = world.resource::<SemanticSyncState>();
        (
            state.snapshot.is_some(),
            state.session_id,
            state.revision,
            state.activation_generation,
        )
    };

    let same_session = previous_session == Some(session_id)
        && previous_activation_generation == activation_generation;
    if same_session && has_snapshot && pending_batch.is_none() {
        if let Some(mut c) =
            world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
        {
            c.semantic_idle_skips += 1;
        }
        return;
    }

    if same_session
        && pending_batch
            .as_ref()
            .is_some_and(|batch| batch.revision <= previous_revision.unwrap_or_default())
    {
        return;
    }

    let previous_snapshot = if same_session {
        world.resource::<SemanticSyncState>().shared_snapshot()
    } else {
        None
    };
    let previous_bim_index = if same_session {
        world.resource::<SemanticSyncState>().shared_bim_index()
    } else {
        None
    };
    let previous_snapshot_for_reuse = previous_snapshot.clone();
    let batch_for_derived = pending_batch.clone();

    let root_count = identity::resync_root_count(pending_batch.as_ref());

    let prepared = world
        .resource_mut::<SemanticSyncState>()
        .prepared_initial
        .take();
    let (cached_snapshot, cached_index) = prepared
        .filter(|_| previous_snapshot.is_none() && live_revision == LiveRevision::default())
        .map_or((None, None), |(snapshot, index)| {
            (Some(snapshot), Some(index))
        });

    if previous_snapshot.is_none()
        && cached_snapshot.is_none()
        && live_revision == LiveRevision::default()
        && !is_dirty_working
        && pending_batch.is_none()
        && let Some(source_path) = opened_source_path
        && world.contains_resource::<InitialSemanticWorker>()
        && world
            .resource::<SemanticSyncState>()
            .failed_background_initial_key
            != Some((activation_generation, session_id, config_hash))
    {
        spawn_background_initial_semantic_job(
            world,
            activation_generation,
            session_id,
            live_revision,
            config_hash,
            source_path,
        );
        return;
    }

    if previous_snapshot.is_none() && cached_snapshot.is_none() {
        if let Some(mut c) =
            world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
        {
            c.semantic_initial_extractions += 1;
        }
    } else if previous_snapshot.is_some() && pending_batch.is_none() {
        if let Some(mut c) =
            world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
        {
            c.semantic_idle_skips += 1;
        }
        return;
    }

    let extractor = SemanticExtractor::new(world.resource::<SemanticSyncState>().config());
    let source = SnapshotSource::Working {
        session: "viewport-working".to_owned(),
        live_revision: live_revision.0,
    };

    let extraction_started = Instant::now();
    let (update, outcome) = {
        let live = world
            .get_non_send::<LiveStage>()
            .expect("live stage exists");
        match (previous_snapshot, cached_snapshot) {
            (None, Some(mut snapshot)) => {
                Arc::make_mut(&mut snapshot).source = source;
                (
                    Some(SemanticSyncAction::Replace(snapshot)),
                    SemanticExtractionOutcome::Initial,
                )
            }
            (None, None) => match extractor.extract(&live.stage, source) {
                Ok(snapshot) => (
                    Some(SemanticSyncAction::Replace(Arc::new(snapshot))),
                    SemanticExtractionOutcome::Initial,
                ),
                Err(error) => {
                    bevy::log::error!("[semantic-sync] initial snapshot failed: {error:#}");
                    (None, SemanticExtractionOutcome::InitialFailure)
                }
            },
            (Some(previous_snapshot), _) => {
                let Some(batch) = pending_batch else {
                    return;
                };
                let previous_revision = previous_revision.unwrap_or(LiveRevision::default());
                if batch.revision <= previous_revision {
                    return;
                }
                if batch.has_resync() {
                    let all_resynced: Vec<&str> = batch
                        .changes
                        .iter()
                        .flat_map(|c| c.resynced.iter().map(String::as_str))
                        .collect();
                    let mut unnormalizable = false;
                    for r in &all_resynced {
                        if let Err(err) = usd_bevy::validate_prim_path(r) {
                            bevy::log::warn!(
                                target: "semantic_sync",
                                resync_fallback_reason = "unnormalizable_root",
                                root_count = all_resynced.len(),
                                live_revision = live_revision.0,
                                "[semantic-sync] root '{r}' cannot represent a safe OpenUSD prim path: {err:#}; falling back to full snapshot rebuild"
                            );
                            unnormalizable = true;
                            break;
                        }
                    }

                    if unnormalizable {
                        match extractor.extract(&live.stage, source) {
                            Ok(snapshot) => (
                                Some(SemanticSyncAction::Replace(Arc::new(snapshot))),
                                SemanticExtractionOutcome::Fallback,
                            ),
                            Err(err) => {
                                bevy::log::error!(
                                    "[semantic-sync] full snapshot fallback failed: {err:#}"
                                );
                                (None, SemanticExtractionOutcome::Fallback)
                            }
                        }
                    } else {
                        let roots = batch.resync_roots();
                        if roots.contains(&"/".to_string()) || roots.is_empty() {
                            bevy::log::warn!(
                                target: "semantic_sync",
                                resync_fallback_reason = "root_is_stage_root_or_empty",
                                root_count = roots.len(),
                                live_revision = live_revision.0,
                                "[semantic-sync] stage root '/' or empty roots in batch; falling back to full snapshot rebuild"
                            );
                            match extractor.extract(&live.stage, source) {
                                Ok(snapshot) => (
                                    Some(SemanticSyncAction::Replace(Arc::new(snapshot))),
                                    SemanticExtractionOutcome::Fallback,
                                ),
                                Err(error) => {
                                    bevy::log::error!(
                                        "[semantic-sync] resync full rebuild failed: {error:#}"
                                    );
                                    (None, SemanticExtractionOutcome::Fallback)
                                }
                            }
                        } else {
                            match resync_subtree_update(
                                &live.stage,
                                &extractor,
                                Arc::clone(&previous_snapshot),
                                &batch,
                                source.clone(),
                            ) {
                                Ok(update) => (
                                    Some(SemanticSyncAction::Delta(update)),
                                    SemanticExtractionOutcome::Subtree,
                                ),
                                Err(err) => {
                                    let reason = err.fallback_reason();
                                    bevy::log::warn!(
                                        target: "semantic_sync",
                                        resync_fallback_reason = reason,
                                        root_count = roots.len(),
                                        live_revision = live_revision.0,
                                        "[semantic-sync] subtree delta extraction failed: {err:#}; falling back to full snapshot rebuild"
                                    );
                                    match extractor.extract(&live.stage, source) {
                                        Ok(snapshot) => (
                                            Some(SemanticSyncAction::Replace(Arc::new(snapshot))),
                                            SemanticExtractionOutcome::Fallback,
                                        ),
                                        Err(fallback_err) => {
                                            bevy::log::error!(
                                                "[semantic-sync] full snapshot fallback failed: {fallback_err:#}"
                                            );
                                            (None, SemanticExtractionOutcome::Fallback)
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    match changed_info_update(
                        &live.stage,
                        &extractor,
                        Arc::clone(&previous_snapshot),
                        &batch,
                        source.clone(),
                    ) {
                        Ok(update) => (
                            Some(SemanticSyncAction::Delta(update)),
                            SemanticExtractionOutcome::ChangedInfo,
                        ),
                        Err(err) => {
                            let reason = err.fallback_reason();
                            bevy::log::warn!(
                                target: "semantic_sync",
                                resync_fallback_reason = reason,
                                root_count = 0usize,
                                live_revision = live_revision.0,
                                "[semantic-sync] changed-info update failed: {err:#}; falling back to full snapshot rebuild"
                            );
                            match extractor.extract(&live.stage, source) {
                                Ok(snapshot) => (
                                    Some(SemanticSyncAction::Replace(Arc::new(snapshot))),
                                    SemanticExtractionOutcome::Fallback,
                                ),
                                Err(fallback_err) => {
                                    bevy::log::error!(
                                        "[semantic-sync] full snapshot fallback failed: {fallback_err:#}"
                                    );
                                    (None, SemanticExtractionOutcome::Fallback)
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    if let Some(mut c) =
        world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
    {
        c.semantic_extract_ms += extraction_started.elapsed().as_secs_f64() * 1000.0;
        match outcome {
            SemanticExtractionOutcome::InitialFailure => {
                c.semantic_initial_extraction_failures += 1;
            }
            SemanticExtractionOutcome::Fallback => c.semantic_fallback_extractions += 1,
            SemanticExtractionOutcome::Subtree => c.semantic_subtree_extractions += 1,
            SemanticExtractionOutcome::ChangedInfo => c.semantic_changed_info_updates += 1,
            SemanticExtractionOutcome::Initial => {}
        }
    }

    let Some(mut update) = update else {
        return;
    };
    let runtime_policy = if outcome == SemanticExtractionOutcome::ChangedInfo
        && is_transform_only_batch(batch_for_derived.as_ref())
        && let SemanticSyncAction::Delta(delta) = &update
        && let Some(prev) = previous_snapshot_for_reuse.as_deref()
        && delta_preserves_geometry(prev, &delta.request)
    {
        RuntimePayloadPolicy::ReuseIfCached
    } else {
        RuntimePayloadPolicy::Rebuild
    };
    let render_blob_started = Instant::now();
    let prepared_payloads = attach_render_blobs_to_action(
        world,
        &mut update,
        live_revision,
        root_count,
        runtime_policy,
    );
    if let Some(mut counters) =
        world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
    {
        counters.render_blob_prepare_ms += render_blob_started.elapsed().as_secs_f64() * 1000.0;
    }
    let request_id = format!("semantic-sync-{}", live_revision.0);
    let mut published_catalogue = None;
    let submitted = match update {
        SemanticSyncAction::Replace(snapshot) => {
            let bim_index =
                cached_index.unwrap_or_else(|| Arc::new(BimReadIndex::build(snapshot.as_ref())));
            let catalogue = BimReadService::with_index(snapshot.as_ref(), Arc::clone(&bim_index))
                .classification_field_catalogue(live_revision.0);
            let submitted = world
                .get_resource::<SemanticWorkingStore>()
                .is_some_and(|store| store.submit_snapshot(request_id, Arc::clone(&snapshot)));
            if submitted {
                queue_runtime_delivery(
                    world,
                    session_id,
                    live_revision,
                    &snapshot,
                    prepared_payloads.meshes,
                    prepared_payloads.runtime,
                );
                world.resource_mut::<SemanticSyncState>().snapshot = Some(snapshot.clone());
                world.resource_mut::<SemanticSyncState>().bim_index = Some(bim_index);
                if let Some(mut diff_state) = world.get_resource_mut::<SemanticDiffState>() {
                    diff_state.update_working(session_id, Arc::clone(&snapshot));
                }
                published_catalogue = Some(catalogue);
            }
            submitted
        }
        SemanticSyncAction::Delta(update) => {
            let snapshot = Arc::clone(&update.snapshot);
            let can_reuse_bim = previous_snapshot_for_reuse
                .as_deref()
                .is_some_and(|prev| delta_preserves_bim_index(prev, &update.request));
            let (bim_index, catalogue) =
                if can_reuse_bim && let Some(prev_bim) = previous_bim_index.as_deref() {
                    (
                        Arc::new(prev_bim.with_snapshot_id(snapshot.snapshot_id.clone())),
                        None,
                    )
                } else {
                    let bim_index = Arc::new(BimReadIndex::build(snapshot.as_ref()));
                    let catalogue =
                        BimReadService::with_index(snapshot.as_ref(), Arc::clone(&bim_index))
                            .classification_field_catalogue(live_revision.0);
                    (bim_index, Some(catalogue))
                };
            let submitted = world
                .get_resource::<SemanticWorkingStore>()
                .is_some_and(|store| {
                    store.submit_delta_with_snapshot(
                        request_id,
                        update.request,
                        Arc::clone(&snapshot),
                    )
                });
            if submitted {
                queue_runtime_delivery(
                    world,
                    session_id,
                    live_revision,
                    &snapshot,
                    prepared_payloads.meshes,
                    prepared_payloads.runtime,
                );
                world.resource_mut::<SemanticSyncState>().snapshot = Some(snapshot.clone());
                world.resource_mut::<SemanticSyncState>().bim_index = Some(bim_index);
                if let Some(mut diff_state) = world.get_resource_mut::<SemanticDiffState>() {
                    diff_state.update_working(session_id, Arc::clone(&snapshot));
                }
                published_catalogue = catalogue;
            }
            submitted
        }
    };
    if submitted {
        let derived_started = Instant::now();
        let preserve_cached_profile = matches!(outcome, SemanticExtractionOutcome::ChangedInfo);
        let derived_outcome = derived::extract_or_load_live_derived_index(
            world,
            session_id,
            live_revision,
            preserve_cached_profile,
            batch_for_derived.as_ref(),
        );
        if let Some(mut c) =
            world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
        {
            c.semantic_extract_ms += derived_started.elapsed().as_secs_f64() * 1000.0;
        }
        if let Some(catalogue) = published_catalogue
            && !world.contains_resource::<crate::viewport::stage::CandidateReadModel>()
        {
            classification_catalogue::publish(world, catalogue);
        }
        if let Some(mut c) =
            world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
        {
            c.semantic_worker_submissions += 1;
        }
        let current_generation = identity::activation_generation(world);
        let derived_for_diff = {
            let mut state = world.resource_mut::<SemanticSyncState>();
            state.session_id = Some(session_id);
            state.revision = Some(live_revision);
            state.activation_generation = current_generation;
            match derived_outcome {
                derived::DerivedSyncOutcome::Updated {
                    index: derived_index,
                    cache_database_path,
                } => {
                    if state.set_derived_index(Arc::clone(&derived_index), activation_generation) {
                        Some(Ok((derived_index, cache_database_path)))
                    } else {
                        bevy::log::debug!(
                            target: "semantic_sync",
                            expected_generation = activation_generation,
                            current_generation = state.activation_generation(),
                            "[semantic-sync] rejected derived semantic index due to generation or config mismatch"
                        );
                        None
                    }
                }
                derived::DerivedSyncOutcome::Failed => {
                    state.clear_derived_index();
                    Some(Err(()))
                }
                derived::DerivedSyncOutcome::Unchanged | derived::DerivedSyncOutcome::Deferred => {
                    None
                }
            }
        };
        if let Some(mut diff_state) = world.get_resource_mut::<SemanticDiffState>() {
            match derived_for_diff {
                Some(Ok((derived_index, cache_database_path))) => {
                    diff_state.update_working_derived(
                        session_id,
                        derived_index,
                        cache_database_path,
                    );
                }
                Some(Err(())) => {
                    diff_state.clear_working_derived();
                }
                None => {}
            }
        }
    } else {
        if let Some(mut c) =
            world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
        {
            c.semantic_worker_submission_failures += 1;
        }
        bevy::log::warn!("[semantic-sync] worker channel is unavailable");
    }
}

fn cancel_and_discard_initial_worker(world: &mut World) {
    if let Some(mut state) = world.get_resource_mut::<SemanticSyncState>() {
        state.cancel_initial_semantic_job();
    }
    if let Some(worker) = world.get_resource::<InitialSemanticWorker>() {
        worker.cancel_active();
        let _ = worker.drain_events();
    }
}

fn reconcile_active_initial_job(
    world: &mut World,
    activation_generation: u64,
    session_id: u64,
    live_revision: LiveRevision,
    config_hash: HashDigest,
    is_dirty_working: bool,
    has_pending_batch: bool,
) {
    let invalid = {
        let state = world.resource::<SemanticSyncState>();
        state.active_initial_job.as_ref().is_some_and(|job| {
            job.is_cancelled()
                || job.key.activation_generation != activation_generation
                || job.key.session_id != session_id
                || job.key.config_hash != config_hash
                || (!job.derived_installed
                    && (job.key.live_revision != live_revision
                        || is_dirty_working
                        || has_pending_batch))
        })
    };
    if invalid {
        world
            .resource_mut::<SemanticSyncState>()
            .cancel_initial_semantic_job();
        if let Some(worker) = world.get_resource::<InitialSemanticWorker>() {
            worker.cancel_active();
        }
    }
}

fn spawn_background_initial_semantic_job(
    world: &mut World,
    activation_generation: u64,
    session_id: u64,
    live_revision: LiveRevision,
    config_hash: HashDigest,
    opened_source_path: PathBuf,
) {
    let (project_root, scene_id) = derived::resolve_project_context(world);
    let fallback_member_ids = derived::collect_fallback_scene_member_ids(world);
    let (source_scope, sealed_files_for_digest_warm) = {
        let live = world
            .get_non_send::<LiveStage>()
            .expect("live stage exists");
        let scope = derived::build_live_source_scope(live, scene_id, session_id);
        let sealed_files = (!live.has_sealed_file_digests())
            .then(|| live.opened_source_files())
            .flatten();
        (scope, sealed_files)
    };
    let config = world.resource::<SemanticSyncState>().config();

    let work = InitialSemanticWork {
        key: InitialSemanticJobKey {
            job_id: 0,
            activation_generation,
            session_id,
            live_revision,
            config_hash,
        },
        cancelled: Arc::new(AtomicBool::new(false)),
        opened_source_path,
        sealed_files_for_digest_warm,
        config,
        project_root,
        scene_id,
        source_scope,
        fallback_member_ids,
    };

    let active_job = world.resource::<InitialSemanticWorker>().submit(work);
    {
        let mut state = world.resource_mut::<SemanticSyncState>();
        if state
            .session_id
            .is_some_and(|previous| previous != session_id)
            || state.activation_generation != activation_generation
        {
            state.snapshot = None;
            state.bim_index = None;
            state.derived_index = None;
            state.profile_registry = None;
            state.matched_profile = None;
            state.session_id = None;
            state.revision = None;
        }
        state.activation_generation = activation_generation;
        state.active_initial_job = Some(active_job);
    }
    if let Some(mut c) =
        world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
    {
        c.semantic_initial_extractions += 1;
    }
}

fn drain_initial_semantic_events(
    world: &mut World,
    activation_generation: u64,
    session_id: u64,
    live_revision: LiveRevision,
    config_hash: HashDigest,
    is_dirty_working: bool,
    has_pending_batch: bool,
) {
    let events = match world.get_resource::<InitialSemanticWorker>() {
        Some(worker) => worker.drain_events(),
        None => return,
    };
    if events.is_empty() {
        return;
    }

    for event in events {
        let key = event.key();
        if let InitialSemanticEvent::DerivedPersisted {
            index_id,
            load_source,
            persist_ms,
            ..
        } = event
        {
            let matches_persisting_job = {
                let mut state = world.resource_mut::<SemanticSyncState>();
                let matches = state.active_initial_job.as_ref().is_some_and(|job| {
                    job.key == key
                        && job.derived_installed
                        && key.activation_generation == activation_generation
                        && key.session_id == session_id
                        && key.config_hash == config_hash
                });
                if matches {
                    state.active_initial_job = None;
                }
                matches
            };
            if matches_persisting_job {
                match &load_source {
                    DerivedIndexLoadSource::RebuiltIntoTurso
                    | DerivedIndexLoadSource::CachedTurso => {
                        bevy::log::debug!(
                            target: "semantic_sync",
                            session_id,
                            persist_ms,
                            "[semantic-sync] persisted clean baseline derived semantic index {} into Turso",
                            index_id.to_hex()
                        );
                    }
                    DerivedIndexLoadSource::CanonicalFallback { reason } => {
                        bevy::log::warn!(
                            target: "semantic_sync",
                            session_id,
                            persist_ms,
                            "[semantic-sync] background derived semantic index persistence fell back to in-memory index {}: {reason}",
                            index_id.to_hex()
                        );
                    }
                }
            }
            continue;
        }

        let active_matches = {
            let state = world.resource::<SemanticSyncState>();
            state.active_initial_job.as_ref().is_some_and(|job| {
                !job.is_cancelled()
                    && !job.derived_installed
                    && job.key == key
                    && key.activation_generation == activation_generation
                    && key.session_id == session_id
                    && key.live_revision == live_revision
                    && live_revision == LiveRevision::default()
                    && key.config_hash == config_hash
                    && !is_dirty_working
                    && !has_pending_batch
            })
        };
        if !active_matches {
            bevy::log::debug!(
                target: "semantic_sync",
                job_id = key.job_id,
                job_generation = key.activation_generation,
                current_generation = activation_generation,
                "[semantic-sync] discarded stale background initial semantic event"
            );
            continue;
        }

        match event {
            InitialSemanticEvent::SnapshotReady {
                snapshot,
                bim_index,
                catalogue,
                sealed_file_digests,
                extract_ms,
                ..
            } => {
                if let Some(digests) = sealed_file_digests
                    && let Some(live) = world.get_non_send::<LiveStage>()
                {
                    live.seed_sealed_file_digests(digests);
                }
                if let Some(mut c) =
                    world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
                {
                    c.semantic_extract_ms += extract_ms;
                }
                let mut action = SemanticSyncAction::Replace(snapshot);
                let render_blob_started = Instant::now();
                let prepared_payloads = attach_render_blobs_to_action(
                    world,
                    &mut action,
                    live_revision,
                    0,
                    RuntimePayloadPolicy::Rebuild,
                );
                if let Some(mut counters) =
                    world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
                {
                    counters.render_blob_prepare_ms +=
                        render_blob_started.elapsed().as_secs_f64() * 1000.0;
                }
                let SemanticSyncAction::Replace(snapshot) = action else {
                    unreachable!("replace action stays replace");
                };
                let request_id = format!("semantic-sync-{}", live_revision.0);
                let submitted = world
                    .get_resource::<SemanticWorkingStore>()
                    .is_some_and(|store| store.submit_snapshot(request_id, Arc::clone(&snapshot)));
                if submitted {
                    queue_runtime_delivery(
                        world,
                        session_id,
                        live_revision,
                        &snapshot,
                        prepared_payloads.meshes,
                        prepared_payloads.runtime,
                    );
                    {
                        let mut state = world.resource_mut::<SemanticSyncState>();
                        state.snapshot = Some(Arc::clone(&snapshot));
                        state.bim_index = Some(bim_index);
                        state.session_id = Some(session_id);
                        state.revision = Some(live_revision);
                        state.activation_generation = activation_generation;
                        if let Some(job) = state.active_initial_job.as_mut() {
                            job.snapshot_installed = true;
                        }
                    }
                    if let Some(mut diff_state) = world.get_resource_mut::<SemanticDiffState>() {
                        diff_state.update_working(session_id, Arc::clone(&snapshot));
                    }
                    if !world.contains_resource::<crate::viewport::stage::CandidateReadModel>() {
                        classification_catalogue::publish(world, catalogue);
                    }
                    if let Some(mut c) = world
                        .get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
                    {
                        c.semantic_worker_submissions += 1;
                    }
                } else {
                    if let Some(mut c) = world
                        .get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
                    {
                        c.semantic_worker_submission_failures += 1;
                    }
                    let mut state = world.resource_mut::<SemanticSyncState>();
                    state.failed_background_initial_key =
                        Some((activation_generation, session_id, config_hash));
                    state.cancel_initial_semantic_job();
                    bevy::log::warn!("[semantic-sync] worker channel is unavailable");
                }
            }
            InitialSemanticEvent::SnapshotFailed { error, .. } => {
                bevy::log::warn!(
                    target: "semantic_sync",
                    session_id,
                    activation_generation,
                    "[semantic-sync] background initial snapshot failed ({error}); falling back to synchronous extraction"
                );
                let mut state = world.resource_mut::<SemanticSyncState>();
                state.failed_background_initial_key =
                    Some((activation_generation, session_id, config_hash));
                state.cancel_initial_semantic_job();
            }
            InitialSemanticEvent::DerivedReady {
                index,
                cache_database_path,
                profile_registry,
                matched_profile,
                load_source,
                extract_ms,
                ..
            } => {
                if let Some(mut c) =
                    world.get_resource_mut::<crate::diagnostics::performance::RendererCounters>()
                {
                    c.semantic_extract_ms += extract_ms;
                }
                match &load_source {
                    InitialDerivedSource::CachedTurso => {
                        bevy::log::debug!(
                            target: "semantic_sync",
                            session_id,
                            live_revision = live_revision.0,
                            "[semantic-sync] reused cached derived semantic index {}",
                            index.index_id.to_hex()
                        );
                    }
                    InitialDerivedSource::RebuiltPendingPersist => {
                        bevy::log::debug!(
                            target: "semantic_sync",
                            session_id,
                            live_revision = live_revision.0,
                            "[semantic-sync] installed in-memory derived semantic index {} ahead of background Turso persistence",
                            index.index_id.to_hex()
                        );
                    }
                    InitialDerivedSource::CanonicalFallback { reason } => {
                        bevy::log::warn!(
                            target: "semantic_sync",
                            session_id,
                            live_revision = live_revision.0,
                            "[semantic-sync] derived semantic index fell back to canonical extraction: {reason}"
                        );
                    }
                }
                if index.has_identity_collisions() {
                    bevy::log::warn!(
                        target: "semantic_sync",
                        session_id,
                        live_revision = live_revision.0,
                        diagnostic_count = index.diagnostics.len(),
                        "[semantic-sync] derived semantic index {} contains identity collisions",
                        index.index_id.to_hex()
                    );
                }

                let persisting_in_background =
                    matches!(load_source, InitialDerivedSource::RebuiltPendingPersist);
                let accepted = {
                    let mut state = world.resource_mut::<SemanticSyncState>();
                    let snapshot_installed = state
                        .active_initial_job
                        .as_ref()
                        .is_some_and(|job| job.snapshot_installed);
                    if !snapshot_installed {
                        state.active_initial_job = None;
                        false
                    } else {
                        if let Some(registry) = profile_registry {
                            state.profile_registry = Some(registry);
                        }
                        state.matched_profile = Some(matched_profile);
                        let installed =
                            state.set_derived_index(Arc::clone(&index), activation_generation);
                        if installed && persisting_in_background {
                            if let Some(job) = state.active_initial_job.as_mut() {
                                job.derived_installed = true;
                            }
                        } else {
                            state.active_initial_job = None;
                        }
                        installed
                    }
                };
                if accepted {
                    if let Some(mut diff_state) = world.get_resource_mut::<SemanticDiffState>() {
                        diff_state.update_working_derived(session_id, index, cache_database_path);
                    }
                } else {
                    bevy::log::debug!(
                        target: "semantic_sync",
                        expected_generation = activation_generation,
                        "[semantic-sync] rejected background derived semantic index due to generation, snapshot, or config mismatch"
                    );
                }
            }
            InitialSemanticEvent::DerivedPersisted { .. } => {
                unreachable!("DerivedPersisted handled before clean-revision fence")
            }
            InitialSemanticEvent::DerivedFailed { error, .. } => {
                bevy::log::warn!(
                    target: "semantic_sync",
                    session_id,
                    live_revision = live_revision.0,
                    "[semantic-sync] background derived semantic index extraction failed: {error}"
                );
                {
                    let mut state = world.resource_mut::<SemanticSyncState>();
                    state.clear_derived_index();
                    state.active_initial_job = None;
                }
                if let Some(mut diff_state) = world.get_resource_mut::<SemanticDiffState>() {
                    diff_state.clear_working_derived();
                }
            }
        }
    }
}

fn delta_preserves_bim_index(
    previous_snapshot: &usd_model::SemanticSnapshot,
    update: &super::types::SemanticIncrementalUpdate,
) -> bool {
    if !update.removed_paths.is_empty() {
        return false;
    }
    update.upserts.iter().all(|entity| {
        previous_snapshot
            .entities
            .get(&entity.key)
            .is_some_and(|prev| {
                prev.prim_path == entity.prim_path
                    && prev.identity_source == entity.identity_source
                    && prev.metadata_hash == entity.metadata_hash
            })
    })
}

fn delta_preserves_geometry(
    previous_snapshot: &usd_model::SemanticSnapshot,
    update: &super::types::SemanticIncrementalUpdate,
) -> bool {
    if !update.removed_paths.is_empty() {
        return false;
    }
    update.upserts.iter().all(|entity| {
        previous_snapshot
            .entities
            .get(&entity.key)
            .is_some_and(|prev| {
                prev.prim_path == entity.prim_path && prev.geometry == entity.geometry
            })
    })
}

fn is_transform_only_batch(batch: Option<&usd_bevy::StageChangeBatch>) -> bool {
    let Some(batch) = batch else {
        return false;
    };
    if batch.has_resync() || batch.changes.is_empty() {
        return false;
    }
    batch.changes.iter().all(|change| {
        change.resynced.is_empty()
            && !change.changed_info.is_empty()
            && change.changed_info.iter().all(|path| {
                usd_bevy::property_of(path)
                    .is_some_and(|name| name == "xformOpOrder" || name.starts_with("xformOp:"))
            })
    })
}
