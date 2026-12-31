//! Transient Move gizmo management, `GizmoOptions` save/restore, live preview
//! transform application on the moving `Member_*` entity, and 3D snap markers.

use bevy::math::{Affine3A, DMat3, DMat4, DQuat, DVec3, Mat3A, Vec3A};
use bevy::prelude::*;
use bevy_glacial::gizmo::{
    Color32, EnumSet, GizmoHotkeys, GizmoMode, GizmoOptions, GizmoOrientation, GizmoResult,
    GizmoTarget, GizmoVisuals,
};
use usd_bevy::route::xform::{UsdFullLocalAffine, UsdResidualAffine};
use viewport_protocol::{
    ImportRepositionPivotMode, ImportRepositionReadModel, ImportRepositionSubMode,
};

use super::math::ImportRepositionSession;
use crate::viewport::navigation::input::ViewerInteractionGate;
use crate::viewport::navigation::interaction::InteractionState;

/// Marker component attached to the single transient Move gizmo entity.
#[derive(Component, Debug, Copy, Clone)]
pub(crate) struct ImportRepositionGizmoTarget;

/// Exact Bevy transform components captured before Move preview starts so
/// Cancel restores the pre-Move render state immediately without waiting for
/// USD reconciliation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SavedPreviewTransform {
    pub(crate) transform: Transform,
    pub(crate) residual_affine: Option<UsdResidualAffine>,
    pub(crate) full_local_affine: Option<UsdFullLocalAffine>,
}

/// Snapshot of `GizmoOptions` fields modified while `ImportReposition` is
/// active so Section Box and Crop Box gizmos remain completely untouched once
/// Move ends.
#[derive(Clone, Copy, Debug)]
struct SavedGizmoOptions {
    gizmo_modes: EnumSet<GizmoMode>,
    gizmo_orientation: GizmoOrientation,
    visuals: GizmoVisuals,
    snapping: bool,
    snap_distance: f32,
    snap_angle: f32,
    mode_override: Option<GizmoMode>,
    hotkeys: Option<GizmoHotkeys>,
}

/// Active transient state for imported-model repositioning.
#[derive(Resource, Default)]
pub(crate) struct ImportRepositionState {
    session: Option<ImportRepositionSession>,
    preview_entity: Option<Entity>,
    saved_preview: Option<SavedPreviewTransform>,
    saved_gizmo_options: Option<SavedGizmoOptions>,
}

impl ImportRepositionState {
    pub(crate) fn is_active(&self) -> bool {
        self.session.is_some()
    }

    pub(crate) fn session(&self) -> Option<&ImportRepositionSession> {
        self.session.as_ref()
    }

    pub(crate) fn session_mut(&mut self) -> Option<&mut ImportRepositionSession> {
        self.session.as_mut()
    }

    pub(crate) fn preview_entity(&self) -> Option<Entity> {
        self.preview_entity
    }

    pub(crate) fn read_model(&self) -> Option<ImportRepositionReadModel> {
        self.session
            .as_ref()
            .map(ImportRepositionSession::read_model)
    }

    pub(crate) fn begin(
        &mut self,
        session: ImportRepositionSession,
        preview_entity: Option<Entity>,
        saved_preview: Option<SavedPreviewTransform>,
    ) {
        self.session = Some(session);
        self.preview_entity = preview_entity;
        self.saved_preview = saved_preview;
    }

    pub(crate) fn take_session(
        &mut self,
    ) -> Option<(
        ImportRepositionSession,
        Option<Entity>,
        Option<SavedPreviewTransform>,
    )> {
        let session = self.session.take()?;
        let preview_entity = self.preview_entity.take();
        let saved_preview = self.saved_preview.take();
        Some((session, preview_entity, saved_preview))
    }

    pub(crate) fn set_hover_snap_world(&mut self, hover: Option<DVec3>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let changed = match (session.hover_snap_world, hover) {
            (None, None) => false,
            (Some(a), Some(b)) => (a - b).length_squared() > 1e-12,
            _ => true,
        };
        if changed {
            session.hover_snap_world = hover;
        }
    }
}

/// Allowed gizmo handles during imported-model repositioning:
/// global translation (axes + planes) and vertical-up yaw (`RotateY`) ONLY.
/// Strictly excludes X/Y tilt rings (`RotateX`/`RotateZ`/`RotateView`) and
/// all scale handles.
#[must_use]
pub(super) fn import_reposition_gizmo_modes() -> EnumSet<GizmoMode> {
    [
        GizmoMode::TranslateX,
        GizmoMode::TranslateY,
        GizmoMode::TranslateZ,
        GizmoMode::TranslateXY,
        GizmoMode::TranslateXZ,
        GizmoMode::TranslateYZ,
        GizmoMode::RotateY,
    ]
    .into_iter()
    .collect()
}

/// Build gizmo visuals matching the right-handed Z-up project display frame
/// (`+X_w` = X red, `+Y_w` = vertical Z + yaw ring blue, `-Z_w` = Y green).
#[must_use]
fn import_reposition_visuals(base: GizmoVisuals) -> GizmoVisuals {
    GizmoVisuals {
        x_color: Color32::from_rgb(255, 107, 114),
        y_color: Color32::from_rgb(90, 182, 255),
        z_color: Color32::from_rgb(84, 221, 126),
        ..base
    }
}

/// Decompose an exact `f64` local transform into Bevy `Transform` plus optional
/// `UsdResidualAffine` / `UsdFullLocalAffine` components for lossless live
/// preview rendering.
#[must_use]
fn decompose_preview_transform(
    local_dmat: DMat4,
) -> (
    Transform,
    Option<UsdResidualAffine>,
    Option<UsdFullLocalAffine>,
) {
    let full = local_dmat.as_mat4();
    let cols = full.to_cols_array();
    let full_affine = Affine3A {
        matrix3: Mat3A::from_cols(
            Vec3A::new(cols[0], cols[1], cols[2]),
            Vec3A::new(cols[4], cols[5], cols[6]),
            Vec3A::new(cols[8], cols[9], cols[10]),
        ),
        translation: Vec3A::new(cols[12], cols[13], cols[14]),
    };

    let x = local_dmat.x_axis.truncate();
    let y = local_dmat.y_axis.truncate();
    let z = local_dmat.z_axis.truncate();
    let sx = x.length();
    let sy = y.length();
    let sz = z.length();
    if sx.is_finite() && sy.is_finite() && sz.is_finite() && sx > 1e-12 && sy > 1e-12 && sz > 1e-12
    {
        let ux = x / sx;
        let uy = y / sy;
        let uz = z / sz;
        let norm_det = ux.dot(uy.cross(uz));
        if norm_det.is_finite() && norm_det.abs() > 1e-5 {
            let (sz_signed, uz_signed) = if norm_det < 0.0 { (-sz, -uz) } else { (sz, uz) };
            let rot_mat = DMat3::from_cols(ux, uy, uz_signed);
            let rot = DQuat::from_mat3(&rot_mat).normalize().as_quat();
            let scale = DVec3::new(sx, sy, sz_signed).as_vec3();
            let translation = local_dmat.w_axis.truncate().as_vec3();
            if scale.is_finite() && rot.is_finite() && translation.is_finite() {
                let transform = Transform {
                    translation,
                    rotation: rot,
                    scale,
                };
                let trs_affine = Affine3A::from_scale_rotation_translation(scale, rot, translation);
                if preview_affine_matches(full_affine, trs_affine) {
                    return (transform, None, None);
                }
                let trs_linear = DMat3::from_cols(
                    trs_affine.matrix3.x_axis.as_dvec3(),
                    trs_affine.matrix3.y_axis.as_dvec3(),
                    trs_affine.matrix3.z_axis.as_dvec3(),
                );
                let full_linear = DMat3::from_cols(
                    full_affine.matrix3.x_axis.as_dvec3(),
                    full_affine.matrix3.y_axis.as_dvec3(),
                    full_affine.matrix3.z_axis.as_dvec3(),
                );
                let residual_linear = trs_linear.inverse() * full_linear;
                let residual = Affine3A {
                    matrix3: Mat3A::from_cols(
                        residual_linear.x_axis.as_vec3().into(),
                        residual_linear.y_axis.as_vec3().into(),
                        residual_linear.z_axis.as_vec3().into(),
                    ),
                    translation: Vec3A::ZERO,
                };
                if residual.matrix3.is_finite()
                    && preview_affine_matches(full_affine, trs_affine * residual)
                {
                    return (transform, Some(UsdResidualAffine(residual)), None);
                }
                return (transform, None, Some(UsdFullLocalAffine(full_affine)));
            }
        }
    }

    let fallback = Transform::from_translation(local_dmat.w_axis.truncate().as_vec3());
    (fallback, None, Some(UsdFullLocalAffine(full_affine)))
}

fn preview_affine_matches(expected: Affine3A, actual: Affine3A) -> bool {
    const ROUND_OFF: f32 = 8.0 * f32::EPSILON;
    expected.translation == actual.translation
        && [
            (expected.matrix3.x_axis, actual.matrix3.x_axis),
            (expected.matrix3.y_axis, actual.matrix3.y_axis),
            (expected.matrix3.z_axis, actual.matrix3.z_axis),
        ]
        .into_iter()
        .all(|(exp, act)| {
            act.is_finite()
                && (exp - act).abs().max_element() <= ROUND_OFF * exp.abs().max_element().max(1e-6)
        })
}

/// Apply an exact `f64` local preview transform to the moving import's Bevy
/// entity without authoring USD.
pub(crate) fn apply_preview_to_entity(commands: &mut Commands, entity: Entity, local_dmat: DMat4) {
    let (transform, residual, full_local) = decompose_preview_transform(local_dmat);
    let mut ec = commands.entity(entity);
    ec.insert(transform);
    match residual {
        Some(component) => {
            ec.insert(component);
        }
        None => {
            ec.remove::<UsdResidualAffine>();
        }
    }
    match full_local {
        Some(component) => {
            ec.insert(component);
        }
        None => {
            ec.remove::<UsdFullLocalAffine>();
        }
    }
}

/// Restore the moving import entity's exact pre-Move Bevy transform components
/// on cancellation.
pub(crate) fn restore_preview_entity(
    commands: &mut Commands,
    entity: Entity,
    saved: SavedPreviewTransform,
) {
    let mut ec = commands.entity(entity);
    ec.insert(saved.transform);
    match saved.residual_affine {
        Some(component) => {
            ec.insert(component);
        }
        None => {
            ec.remove::<UsdResidualAffine>();
        }
    }
    match saved.full_local_affine {
        Some(component) => {
            ec.insert(component);
        }
        None => {
            ec.remove::<UsdFullLocalAffine>();
        }
    }
}

/// Capture an exact `f64` [`GizmoResult`] directly into [`ImportRepositionSession`]
/// without ever reading back from the `f32` Bevy [`Transform`].
pub(crate) fn capture_import_reposition_gizmo_result(
    state: &mut ImportRepositionState,
    target: &GizmoTarget,
) -> Option<DMat4> {
    let result = target.latest_result()?;
    let session = state.session_mut()?;
    let updated = match result {
        GizmoResult::Translation { total, .. } => {
            session.apply_gizmo_translation(DVec3::new(total.x, total.y, total.z))
        }
        GizmoResult::Rotation { axis, total, .. } => {
            session.apply_gizmo_rotation(DVec3::new(axis.x, axis.y, axis.z), total)
        }
        _ => false,
    };
    if updated {
        let local = session.current_local();
        Some(local)
    } else {
        None
    }
}

/// Keeps the single transient Move gizmo entity and [`GizmoOptions`] synchronized
/// with [`ImportRepositionState`], restoring previous [`GizmoOptions`] cleanly
/// when the Move session ends.
pub(crate) fn sync_import_reposition_gizmo(
    mut commands: Commands,
    mut state: ResMut<ImportRepositionState>,
    mut gizmo_options: ResMut<GizmoOptions>,
    mut targets: Query<(Entity, &mut Transform), With<ImportRepositionGizmoTarget>>,
    gate: ViewerInteractionGate,
    mut interaction: Option<ResMut<InteractionState>>,
) {
    let reset = interaction.as_deref_mut().is_some_and(|interaction| {
        if interaction.import_reposition_active() {
            interaction.take_gizmo_reset() || interaction.blocked()
        } else {
            false
        }
    });
    let active_snapshot = state.session().map(|session| {
        (
            session.pivot_world().as_vec3(),
            session.sub_mode,
            session.snap_increments,
            session.snap_linear_step,
            session.meters_per_unit,
            session.snap_angle_step_deg,
        )
    });

    let Some((
        pivot_world,
        sub_mode,
        snap_increments,
        snap_linear_step,
        meters_per_unit,
        snap_angle_step_deg,
    )) = active_snapshot
    else {
        for (entity, _) in &mut targets {
            commands.entity(entity).despawn();
        }
        if let Some(saved) = state.saved_gizmo_options.take() {
            gizmo_options.gizmo_modes = saved.gizmo_modes;
            gizmo_options.gizmo_orientation = saved.gizmo_orientation;
            gizmo_options.visuals = saved.visuals;
            gizmo_options.snapping = saved.snapping;
            gizmo_options.snap_distance = saved.snap_distance;
            gizmo_options.snap_angle = saved.snap_angle;
            gizmo_options.mode_override = saved.mode_override;
            gizmo_options.hotkeys = saved.hotkeys;
        }
        return;
    };

    if state.saved_gizmo_options.is_none() {
        state.saved_gizmo_options = Some(SavedGizmoOptions {
            gizmo_modes: gizmo_options.gizmo_modes,
            gizmo_orientation: gizmo_options.gizmo_orientation,
            visuals: gizmo_options.visuals,
            snapping: gizmo_options.snapping,
            snap_distance: gizmo_options.snap_distance,
            snap_angle: gizmo_options.snap_angle,
            mode_override: gizmo_options.mode_override,
            hotkeys: gizmo_options.hotkeys,
        });
    }

    gizmo_options.gizmo_modes = import_reposition_gizmo_modes();
    gizmo_options.gizmo_orientation = GizmoOrientation::Global;
    gizmo_options.visuals = import_reposition_visuals(gizmo_options.visuals);
    gizmo_options.snapping = snap_increments;
    gizmo_options.snap_distance = (snap_linear_step * meters_per_unit) as f32;
    gizmo_options.snap_angle = (snap_angle_step_deg as f32).to_radians();
    gizmo_options.mode_override = None;
    gizmo_options.hotkeys = None;

    if reset || gate.locked() || sub_mode != ImportRepositionSubMode::Manipulate {
        for (entity, _) in &mut targets {
            commands.entity(entity).despawn();
        }
        return;
    }

    let desired = Transform::from_translation(pivot_world);
    let mut retained = false;
    for (entity, mut transform) in &mut targets {
        if !retained {
            retained = true;
            if *transform != desired {
                *transform = desired;
            }
        } else {
            commands.entity(entity).despawn();
        }
    }

    if !retained {
        commands.spawn((
            Name::new("ImportRepositionGizmo"),
            desired,
            GizmoTarget::default(),
            ImportRepositionGizmoTarget,
        ));
    }
}

/// Draw crisp camera-distance-scaled 3D markers for locked custom pivots and
/// live vertex-snap hover candidates during imported-model repositioning.
pub(crate) fn draw_import_reposition_markers(
    state: Res<ImportRepositionState>,
    cameras: Query<(&Camera, &GlobalTransform), With<Camera3d>>,
    mut gizmos: Gizmos,
) {
    let Some(session) = state.session() else {
        return;
    };
    let camera_pos = cameras
        .iter()
        .find(|(camera, _)| camera.is_active)
        .map(|(_, global)| global.translation());
    let marker_radius = |point: Vec3| -> f32 {
        camera_pos
            .map(|cam| (cam.distance(point) * 0.014).clamp(0.015, 2.5))
            .unwrap_or(0.15)
    };

    let amber = Color::srgb(0.992, 0.741, 0.416);
    let cyan = Color::srgb(0.545, 0.851, 1.0);
    let pivot_pos = session.pivot_world().as_vec3();

    if session.pivot_mode == ImportRepositionPivotMode::Custom {
        draw_vertex_marker(&mut gizmos, pivot_pos, marker_radius(pivot_pos), amber);
    }

    if let Some(hover) = session.hover_snap_world {
        let hover_pos = hover.as_vec3();
        let radius = marker_radius(hover_pos);
        match session.sub_mode {
            ImportRepositionSubMode::PickPivot => {
                draw_vertex_marker(&mut gizmos, hover_pos, radius * 1.15, amber);
            }
            ImportRepositionSubMode::SnapToVertex => {
                draw_vertex_marker(&mut gizmos, hover_pos, radius * 1.15, cyan);
                gizmos.line(pivot_pos, hover_pos, cyan);
            }
            ImportRepositionSubMode::Manipulate => {}
        }
    }
}

fn draw_vertex_marker(gizmos: &mut Gizmos, center: Vec3, radius: f32, color: Color) {
    let arm = radius * 1.5;
    gizmos.line(center - Vec3::X * arm, center + Vec3::X * arm, color);
    gizmos.line(center - Vec3::Y * arm, center + Vec3::Y * arm, color);
    gizmos.line(center - Vec3::Z * arm, center + Vec3::Z * arm, color);
    gizmos.circle(Isometry3d::new(center, Quat::IDENTITY), radius, color);
    gizmos.circle(
        Isometry3d::new(center, Quat::from_rotation_x(core::f32::consts::FRAC_PI_2)),
        radius,
        color,
    );
    gizmos.circle(
        Isometry3d::new(center, Quat::from_rotation_y(core::f32::consts::FRAC_PI_2)),
        radius,
        color,
    );
}
