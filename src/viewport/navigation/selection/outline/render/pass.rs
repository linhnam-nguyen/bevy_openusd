//! Render each explicit group's complete mask and publish per-view coverage.

use bevy::camera::{MainPassResolutionOverride, Viewport};
use bevy::core_pipeline::core_3d::{AlphaMask3d, Opaque3d};
use bevy::prelude::*;
use bevy::render::camera::ExtractedCamera;
use bevy::render::render_phase::{
    PhaseItem, SortedRenderPhase, ViewBinnedRenderPhases, ViewSortedRenderPhases,
};
use bevy::render::render_resource::{
    LoadOp, Operations, PipelineCache, RenderPassColorAttachment, RenderPassDepthStencilAttachment,
    RenderPassDescriptor, StoreOp,
};
use bevy::render::renderer::{RenderContext, ViewQuery};
use bevy::render::sync_world::MainEntity;
use bevy::render::view::{ExtractedView, RetainedViewEntity, ViewDepthStencilTexture, ViewTarget};

use super::super::coverage::group_ranges;
use super::{
    ExtractedSelectionOutline, GroupMask, QueuedView, SelectionMaskItem, composite, group_bit,
};

// Custom opaque draws have no qualified geometry bounds. Never use the
// rounding exception when such draws can contribute depth.
fn ordinary_depth(world: &World, view: &RetainedViewEntity) -> bool {
    world
        .get_resource::<ViewBinnedRenderPhases<Opaque3d>>()
        .and_then(|phases| phases.get(view))
        .is_some_and(|phase| phase.non_mesh_items.is_empty())
        && world
            .get_resource::<ViewBinnedRenderPhases<AlphaMask3d>>()
            .and_then(|phases| phases.get(view))
            .is_none_or(|phase| phase.non_mesh_items.is_empty())
}

fn prepared_groups(
    queued: &QueuedView,
    phase: Option<&SortedRenderPhase<SelectionMaskItem>>,
    resources: Option<&composite::OutlineView>,
    depth_available: bool,
    allow_bias: bool,
    cache: &PipelineCache,
    frame: u64,
    all: GroupMask,
) -> GroupMask {
    let mut ready = all & !queued.failed;
    if !allow_bias {
        ready &= !queued.biased;
    }
    for (slot, &expected) in queued.expected.iter().enumerate() {
        let bit = group_bit(slot);
        if ready & bit == 0 || expected == 0 {
            continue;
        }
        let complete = depth_available
            && resources.is_some_and(|resources| resources.is_ready(cache, frame))
            && phase.is_some_and(|phase| {
                let mut count = 0;
                for item in phase.items.values().filter(|item| item.groups & bit != 0) {
                    if item.batch_range().len() != 1
                        || cache.get_render_pipeline(item.pipeline).is_none()
                    {
                        return false;
                    }
                    count += 1;
                }
                count == expected
            });
        if !complete {
            ready &= !bit;
        }
    }
    ready
}

pub(super) fn render_outline(
    world: &World,
    view: ViewQuery<(
        &ExtractedView,
        &ExtractedCamera,
        &ViewTarget,
        Option<&ViewDepthStencilTexture>,
        Option<&composite::OutlineView>,
        Option<&MainPassResolutionOverride>,
    )>,
    phases: Res<ViewSortedRenderPhases<SelectionMaskItem>>,
    outline: Res<ExtractedSelectionOutline>,
    mut context: RenderContext,
) {
    let view_entity = view.entity();
    let (extracted, camera, target, depth, resources, resolution) = view.into_inner();
    let retained = extracted.retained_view_entity;
    let Some(request) = outline.request.as_ref() else {
        return;
    };
    let Some(queued) = outline.queued.get(&retained) else {
        return;
    };
    let viewport = Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution);
    let cache = world.resource::<PipelineCache>();
    let mut ready = prepared_groups(
        queued,
        phases.get(&retained),
        resources,
        depth.is_some(),
        ordinary_depth(world, &retained),
        cache,
        outline.frame,
        request.all(),
    );
    // The main-world color override is shared by the active views. Do not
    // composite a group known to be incomplete in another active view.
    let mut all_views_prepared = request.all();
    for view in &request.key.views {
        let mut matched = false;
        for (retained, coverage) in &outline.queued {
            if retained.main_entity != MainEntity::from(view.entity) {
                continue;
            }
            matched = true;
            let Some(entity) = coverage.render_entity else {
                all_views_prepared = 0;
                continue;
            };
            if world.get::<ViewTarget>(entity).is_none() {
                all_views_prepared = 0;
                continue;
            }
            all_views_prepared &= prepared_groups(
                coverage,
                phases.get(retained),
                world.get::<composite::OutlineView>(entity),
                world.get::<ViewDepthStencilTexture>(entity).is_some(),
                ordinary_depth(world, retained),
                cache,
                outline.frame,
                request.all(),
            );
        }
        if !matched {
            all_views_prepared = 0;
        }
    }
    for (slot, &expected) in queued.expected.iter().enumerate() {
        let bit = group_bit(slot);
        if ready & bit == 0 || expected == 0 {
            continue;
        }
        let (Some(phase), Some(depth), Some(resources)) = (phases.get(&retained), depth, resources)
        else {
            ready &= !bit;
            continue;
        };
        let ranges = group_ranges(phase.items.values().map(|item| item.groups), bit);
        let mut mask = context.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("selection_outline_group_mask"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &resources.mask.default_view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(default()),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &depth.attachment.texture.default_view,
                depth_ops: None,
                stencil_ops: None,
            }),
            ..default()
        });
        if let Some(viewport) = &viewport {
            mask.set_camera_viewport(viewport);
        }
        let mut complete = true;
        for range in ranges {
            if let Err(error) = phase.render_range(&mut mask, world, view_entity, range) {
                trace!(?error, "required group mask draw unavailable");
                complete = false;
                break;
            }
        }
        drop(mask);
        if !complete {
            // The reusable texture may contain a partial mask, but no partial
            // result is ever composited. The next group's pass clears it.
            ready &= !bit;
            continue;
        }
        // Pending groups are probed while tinted; only a previous complete
        // frame for this request authorizes composition. Recheck every draw.
        if outline.accepted & all_views_prepared & bit != 0
            && !resources.composite(world, target, &mut context, viewport.as_ref())
        {
            ready &= !bit;
        }
    }
    if let Ok(mut completed) = outline.completed.lock() {
        completed
            .entry(retained.main_entity)
            .and_modify(|previous| *previous &= ready)
            .or_insert(ready);
    }
}

pub(super) fn publish_coverage(outline: Res<ExtractedSelectionOutline>) {
    let (Some(request), Some(mailbox)) = (&outline.request, &outline.mailbox) else {
        return;
    };
    let ready = outline.completed.lock().ok().map_or(0, |completed| {
        request.key.views.iter().fold(request.all(), |ready, view| {
            ready
                & completed
                    .get(&MainEntity::from(view.entity))
                    .copied()
                    .unwrap_or(0)
        })
    });
    mailbox.publish(request, ready);
}
