//! Rigid imported-model repositioning, vertical-up `Z°` rotation, zero-jump
//! pivot selection, and exact `f64` point-to-point vertex snapping.

mod gizmo;
mod math;
mod picking;

pub(crate) use gizmo::{
    ImportRepositionGizmoTarget, ImportRepositionState, SavedPreviewTransform,
    apply_preview_to_entity, capture_import_reposition_gizmo_result,
    draw_import_reposition_markers, restore_preview_entity, sync_import_reposition_gizmo,
};
pub(crate) use math::ImportRepositionSession;
pub(crate) use picking::{
    SceneTransformQuery, SnapMeshQuery, VertexSnapScope, raycast_snap_vertex,
};

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/navigation/import_reposition_tests.rs"]
mod tests;
