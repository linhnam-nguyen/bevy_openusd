//! GPU-backed visible-only rectangle selection.
//!
//! Restricted opaque replay into integer occurrence attachments against
//! actual scene depth. Compare opposite occurrence orders per pixel,
//! independently check occlusion presence and actual opaque depth coverage.
//! Ambiguous or incomplete depth ownership rejects the entire gesture.
use super::rectangle_frame::FrameStamp;
use bevy::asset::{AssetId, load_internal_asset, uuid_handle};
use bevy::camera::visibility::VisibilitySystems;
use bevy::core_pipeline::{
    Core3d, Core3dSystems,
    core_3d::{main_opaque_pass_3d, main_transparent_pass_3d},
};
use bevy::prelude::*;
use bevy::render::{ExtractSchedule, Render, RenderApp, RenderSystems};
use bevy::shader::Shader;
use bevy::transform::TransformSystems;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use viewport_protocol::SceneAnchor;

mod render;
mod source;
pub(super) use source::VisibilitySources;

const MAX_OCCURRENCES: usize = 256;
const MAX_VERTICES: usize = 1_500_000;
const VISIBILITY_SHADER: Handle<Shader> = uuid_handle!("fc978170-ce13-4cc7-98ed-0da2c3769ef1");
const VISIBILITY_REDUCTION_SHADER: Handle<Shader> =
    uuid_handle!("da1a1d9f-64a8-4239-8ed9-b83582cafaf1");

const DISABLE_VISIBILITY_ENV: &str = "NEMETON_DISABLE_RECTANGLE_VISIBILITY";

pub(super) const UNAVAILABLE_REASON: &str = "Visible-only rectangle selection is unavailable because the GPU render pipeline is disabled or absent";

fn resolve_visibility_enabled(has_render_app: bool, disabled_override: bool) -> bool {
    has_render_app && !disabled_override
}

fn disable_override_set() -> bool {
    std::env::var_os(DISABLE_VISIBILITY_ENV).is_some_and(|value| value == "1")
}

#[derive(Clone, Debug, PartialEq)]
struct Part {
    entity: Entity,
    mesh: AssetId<Mesh>,
    world_from_local: Mat4,
    vertices: Arc<Vec<[f32; 3]>>,
    double_sided: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    anchor: SceneAnchor,
    parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Request {
    sequence: u64,
    camera: Entity,
    clip_from_view: Mat4,
    world_from_view: Mat4,
    // Normalized viewport coordinates in top-left origin.
    rectangle: [f64; 4],
    candidates: Vec<Candidate>,
    // Non-candidate opaque occurrences participate in the ID/count witness,
    // but their IDs cannot become selection targets. Actual render membership
    // is checked before any replay draw.
    occluders: Vec<Candidate>,
    // Full depth-source membership and presentation metadata are revalidated
    // at preparation, extraction and acceptance.
    depth: source::DepthQualification,
    frame: Arc<FrameStamp>,
}

type Outcome = Result<Vec<SceneAnchor>, String>;

struct Pending {
    request: Arc<Request>,
    started: Instant,
    qualified: bool,
    submitted: bool,
    result: Option<Outcome>,
}

#[derive(Resource, Clone)]
pub(super) struct VisibilityTrial {
    enabled: bool,
    pending: Arc<Mutex<Option<Pending>>>,
}

pub(super) enum Poll {
    Pending,
    Complete(Outcome),
}

impl VisibilityTrial {
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn begin(&self, request: Request) -> Result<(), String> {
        if !self.enabled {
            return Err(UNAVAILABLE_REASON.into());
        }
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "Visibility receipt unavailable")?;
        if pending.is_some() {
            return Err("Visibility request already pending".into());
        }
        *pending = Some(Pending {
            request: Arc::new(request),
            started: Instant::now(),
            qualified: false,
            submitted: false,
            result: None,
        });
        Ok(())
    }

    pub(super) fn pending_request(&self, sequence: u64) -> Option<Arc<Request>> {
        self.pending
            .lock()
            .ok()?
            .as_ref()
            .filter(|pending| pending.request.sequence == sequence)
            .map(|pending| pending.request.clone())
    }

    pub(super) fn poll(&self, sequence: u64) -> Poll {
        let Ok(mut pending) = self.pending.lock() else {
            return Poll::Complete(Err("Visibility receipt unavailable".into()));
        };
        let Some(active) = pending
            .as_mut()
            .filter(|active| active.request.sequence == sequence)
        else {
            return Poll::Complete(Err("Visibility request retired".into()));
        };
        if let Some(result) = active.result.take() {
            *pending = None;
            return Poll::Complete(result);
        }
        if active.started.elapsed() > Duration::from_secs(3) {
            *pending = None;
            return Poll::Complete(Err(
                "Visibility pipeline or readback did not complete".into()
            ));
        }
        Poll::Pending
    }

    fn next(&self) -> Option<Arc<Request>> {
        let mut pending = self.pending.lock().ok()?;
        let active = pending
            .as_mut()
            .filter(|pending| !pending.submitted && pending.result.is_none())?;
        active.qualified = false;
        Some(active.request.clone())
    }

    fn mark_qualified(&self, sequence: u64) {
        if let Ok(mut pending) = self.pending.lock()
            && let Some(active) = pending.as_mut().filter(|active| {
                active.request.sequence == sequence && !active.submitted && active.result.is_none()
            })
        {
            active.qualified = true;
        }
    }

    fn qualified_request(&self) -> Option<Arc<Request>> {
        self.pending
            .lock()
            .ok()?
            .as_ref()
            .filter(|pending| pending.qualified && !pending.submitted && pending.result.is_none())
            .map(|pending| pending.request.clone())
    }

    fn mark_submitted(&self, sequence: u64) -> bool {
        let Ok(mut pending) = self.pending.lock() else {
            return false;
        };
        let Some(active) = pending.as_mut().filter(|active| {
            active.request.sequence == sequence
                && active.qualified
                && !active.submitted
                && active.result.is_none()
        }) else {
            return false;
        };
        active.submitted = true;
        true
    }

    fn finish(&self, sequence: u64, result: Outcome) {
        if let Ok(mut pending) = self.pending.lock()
            && let Some(active) = pending
                .as_mut()
                .filter(|active| active.request.sequence == sequence && active.result.is_none())
        {
            let result = result.and_then(|targets| {
                if !active.qualified || (!active.submitted && !active.request.candidates.is_empty())
                {
                    return Err("Visibility receipt lacks qualified submission".into());
                }
                if targets.len() > active.request.candidates.len() {
                    return Err("Visibility receipt exceeds candidate count".into());
                }
                let mut unique = std::collections::HashSet::with_capacity(targets.len());
                if targets.iter().any(|target| {
                    !unique.insert(target)
                        || !active
                            .request
                            .candidates
                            .iter()
                            .any(|candidate| &candidate.anchor == target)
                }) {
                    return Err("Visibility receipt contains invalid occurrence identities".into());
                }
                Ok(targets)
            });
            active.result = Some(result);
        }
    }

    pub(super) fn retain(&self, sequence: Option<u64>) {
        if let Ok(mut pending) = self.pending.lock()
            && pending
                .as_ref()
                .is_some_and(|active| Some(active.request.sequence) != sequence)
        {
            *pending = None;
        }
    }
}

/// Single-sample views need a sampleable real depth image for visibility
/// replay. Preserve all existing camera usages, never change MSAA or depth clear.
fn ensure_trial_depth_usage(mut cameras: Query<(&Camera, &mut Camera3d, Option<&Msaa>)>) {
    use bevy::render::render_resource::TextureUsages;
    for (camera, mut camera_3d, msaa) in &mut cameras {
        if !camera.is_active || msaa.is_none_or(|value| value.samples() != 1) {
            continue;
        }
        let usages = TextureUsages::from(camera_3d.depth_texture_usages);
        if !usages.contains(TextureUsages::TEXTURE_BINDING) {
            camera_3d.depth_texture_usages = (usages | TextureUsages::TEXTURE_BINDING).into();
        }
    }
}

pub(crate) struct RectangleVisibilityPlugin;
impl Plugin for RectangleVisibilityPlugin {
    fn build(&self, app: &mut App) {
        let has_render_app = app.get_sub_app(RenderApp).is_some();
        let disabled_override = disable_override_set();
        let enabled = resolve_visibility_enabled(has_render_app, disabled_override);
        let trial = VisibilityTrial {
            enabled,
            pending: Arc::new(Mutex::new(None)),
        };
        app.insert_resource(trial.clone());
        // Both through and visible-only transactions require a propagated
        // frame proof. This remains active when GPU replay is unavailable.
        app.add_systems(
            PostUpdate,
            super::rectangle_transaction::qualify_rectangle_frame
                .after(TransformSystems::Propagate)
                .after(VisibilitySystems::CheckVisibility),
        );
        if !enabled {
            let reason = if disabled_override {
                format!("disabled by {DISABLE_VISIBILITY_ENV}=1 diagnostic override")
            } else {
                "RenderApp is unavailable in this build".to_owned()
            };
            info!("Visible-only rectangle GPU replay unavailable: {reason}");
            return;
        }
        app.add_systems(
            PostUpdate,
            ensure_trial_depth_usage.before(super::rectangle_transaction::qualify_rectangle_frame),
        );
        info!(
            "Visible-only rectangle GPU replay enabled for restricted static opaque single-sample views"
        );
        load_internal_asset!(
            app,
            VISIBILITY_SHADER,
            "../../../../../assets/shaders/rectangle_visibility.wgsl",
            Shader::from_wgsl
        );
        load_internal_asset!(
            app,
            VISIBILITY_REDUCTION_SHADER,
            "../../../../../assets/shaders/rectangle_visibility_reduce.wgsl",
            Shader::from_wgsl
        );
        app.sub_app_mut(RenderApp)
            .insert_resource(trial)
            .init_resource::<bevy::pbr::OpaqueDirectDrawWitness>()
            .init_resource::<render::PreparedVisibility>()
            .init_resource::<render::SubmittedVisibility>()
            .add_systems(ExtractSchedule, source::extract_request)
            .add_systems(
                Render,
                render::prepare.in_set(RenderSystems::PrepareBindGroups),
            )
            .add_systems(
                Core3d,
                render::draw
                    .after(main_opaque_pass_3d)
                    .before(main_transparent_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            )
            .add_systems(Render, render::map_results.in_set(RenderSystems::Cleanup));
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/selection/rectangle_visibility_tests.rs"]
mod tests;
