//! Exact `f64` coordinate-frame, rigid-transform, zero-jump pivot, and
//! point-to-point vertex snap math for imported-model repositioning.

use anyhow::{Result, bail, ensure};
use bevy::math::{DMat4, DQuat, DVec3};
use openusd::{gf::Mat4d, sdf, usd::Stage, vt::Value};
use usd_bevy::live::{stage_meters_per_unit_f64, stage_root_transform_f64, stage_up_axis_label};
use usd_bevy::read::xform::read_local_matrix_f64_at;
use viewport_protocol::{
    ImportRepositionPivotMode, ImportRepositionReadModel, ImportRepositionSubMode, SceneAnchor,
};

/// Default linear snap increment in metres when incremental snapping is active.
const DEFAULT_SNAP_LINEAR_STEP_M: f64 = 0.50;
/// Default angular snap increment in degrees when incremental snapping is active.
const DEFAULT_SNAP_ANGLE_STEP_DEG: f64 = 15.0;
/// Translation tolerance in metres below which Apply is treated as a no-op.
const NOOP_TRANSLATION_TOLERANCE_M: f64 = 1e-9;
/// Linear 3×3 entry tolerance below which Apply is treated as a no-op.
const NOOP_LINEAR_TOLERANCE: f64 = 1e-11;
/// Reported display coordinate convention identifier.
pub(super) const COORDINATE_CONVENTION_Z_UP: &str = "right_handed_z_up";

/// Convert a canonical Bevy Y-up world vector (`+Y_w` vertical up) into the
/// right-handed Z-up project display frame (`+X_p = +X_w`, `+Y_p = -Z_w`,
/// `+Z_p = +Y_w`, determinant `+1`).
#[must_use]
pub(super) fn world_to_project_meters(world: DVec3) -> DVec3 {
    DVec3::new(world.x, -world.z, world.y)
}

/// Inverse of [`world_to_project_meters`], mapping right-handed Z-up project
/// metres back into canonical Bevy Y-up world metres.
#[must_use]
pub(super) fn project_meters_to_world(project: DVec3) -> DVec3 {
    DVec3::new(project.x, project.z, -project.y)
}

/// Human-readable unit suffix matching `stage`'s `metersPerUnit` scale.
#[must_use]
fn linear_unit_label(meters_per_unit: f64) -> &'static str {
    if (meters_per_unit - 1.0).abs() <= 1e-6 {
        "m"
    } else if (meters_per_unit - 0.001).abs() <= 1e-9 {
        "mm"
    } else if (meters_per_unit - 0.01).abs() <= 1e-8 {
        "cm"
    } else if (meters_per_unit - 0.1).abs() <= 1e-7 {
        "dm"
    } else if (meters_per_unit - 0.3048).abs() <= 1e-6 {
        "ft"
    } else if (meters_per_unit - 0.0254).abs() <= 1e-7 {
        "in"
    } else if (meters_per_unit - 1000.0).abs() <= 1e-3 {
        "km"
    } else {
        "m"
    }
}

/// Compute the exact `f64` world transform (`P_world`) of `prim_path`'s parent
/// chain from the stage root down to (and excluding) `prim_path`.
fn compute_parent_world_f64(stage: &Stage, prim_path: &str) -> Result<DMat4> {
    let stage_root = stage_root_transform_f64(stage);
    let mut acc = stage_root;
    let segments: Vec<&str> = prim_path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() > 1 {
        let mut ancestor = String::new();
        for segment in &segments[..segments.len() - 1] {
            ancestor.push('/');
            ancestor.push_str(segment);
            let sdf_path = sdf::path(ancestor.as_str())?;
            if ancestor_resets_xform_stack(stage, &sdf_path)? {
                acc = stage_root;
            }
            if let Some(local) = read_local_matrix_f64_at(stage, &sdf_path, None)? {
                acc *= DMat4::from_cols_array(&local.0);
            }
        }
    }
    ensure!(
        acc.to_cols_array().iter().all(|v| v.is_finite()) && acc.determinant().abs() > 1e-18,
        "parent world transform of {prim_path} is non-invertible"
    );
    Ok(acc)
}

fn ancestor_resets_xform_stack(stage: &Stage, prim: &sdf::Path) -> Result<bool> {
    let raw = stage
        .prim(prim.clone())?
        .attribute("xformOpOrder")
        .get::<Value>()?;
    let resets = match raw {
        Some(Value::TokenVec(tokens)) => tokens
            .iter()
            .any(|token| token.as_str() == "!resetXformStack!"),
        Some(Value::StringVec(tokens)) => tokens.iter().any(|token| token == "!resetXformStack!"),
        Some(Value::TokenListOp(op)) => op
            .flatten()
            .iter()
            .any(|token| token.as_str() == "!resetXformStack!"),
        _ => false,
    };
    Ok(resets)
}

/// Extract vertical-up yaw (in radians about canonical `+Y_w`) between two
/// rigid world transforms `from_world` and `to_world`.
#[must_use]
fn extract_vertical_yaw_rad(from_world: DMat4, to_world: DMat4) -> f64 {
    if from_world.determinant().abs() <= 1e-18 {
        return 0.0;
    }
    let rel = to_world * from_world.inverse();
    let hx = rel.x_axis.x;
    let hz = rel.x_axis.z;
    if (hx * hx + hz * hz).sqrt() <= 1e-12 {
        return 0.0;
    }
    (-hz).atan2(hx)
}

/// Compare two parent-local `f64` placement matrices within physical tolerance
/// (translation checked in Bevy world metres via `parent_world`).
#[must_use]
fn placements_match_within_tolerance(a_local: DMat4, b_local: DMat4, parent_world: DMat4) -> bool {
    let a_world = parent_world * a_local;
    let b_world = parent_world * b_local;
    let trans_diff = (a_world.w_axis.truncate() - b_world.w_axis.truncate())
        .abs()
        .max_element();
    if !trans_diff.is_finite() || trans_diff > NOOP_TRANSLATION_TOLERANCE_M {
        return false;
    }
    let linear_diff = [
        (a_local.x_axis.truncate() - b_local.x_axis.truncate())
            .abs()
            .max_element(),
        (a_local.y_axis.truncate() - b_local.y_axis.truncate())
            .abs()
            .max_element(),
        (a_local.z_axis.truncate() - b_local.z_axis.truncate())
            .abs()
            .max_element(),
    ]
    .into_iter()
    .fold(0.0_f64, f64::max);
    linear_diff.is_finite() && linear_diff <= NOOP_LINEAR_TOLERANCE
}

#[derive(Clone, Copy, Debug)]
struct DragSnapshot {
    p_curr_world: DVec3,
    theta_from_base: f64,
}

/// Exact `f64` transient state for one active imported-model repositioning
/// session. Zero USD authoring occurs until explicit Apply.
#[derive(Clone, Debug)]
pub(crate) struct ImportRepositionSession {
    pub(crate) target: SceneAnchor,
    pub(crate) tool_token: u64,
    pub(crate) parent_world: DMat4,
    pub(crate) parent_world_inv: DMat4,
    pub(crate) start_local: DMat4,
    pub(crate) start_world: DMat4,
    pub(crate) original_local: Option<DMat4>,
    pub(crate) original_world: Option<DMat4>,
    base_world: DMat4,
    base_yaw_offset_rad: f64,
    p_local: DVec3,
    p_base_world: DVec3,
    p_curr_world: DVec3,
    theta_from_base: f64,
    pub(crate) linear_unit: String,
    pub(crate) meters_per_unit: f64,
    pub(crate) stage_up_axis: String,
    pub(crate) pivot_mode: ImportRepositionPivotMode,
    pub(crate) sub_mode: ImportRepositionSubMode,
    pub(crate) snap_increments: bool,
    pub(crate) snap_linear_step: f64,
    pub(crate) snap_angle_step_deg: f64,
    pub(crate) hover_snap_world: Option<DVec3>,
    drag_snapshot: Option<DragSnapshot>,
}

impl ImportRepositionSession {
    /// Construct a new session from an authoritative USD stage and eligible
    /// `Member_*` target anchor.
    pub(crate) fn from_stage(stage: &Stage, target: SceneAnchor, tool_token: u64) -> Result<Self> {
        let parent_world = compute_parent_world_f64(stage, &target.prim_path)?;
        let sdf_path = sdf::path(target.prim_path.as_str())?;
        let start_local = read_local_matrix_f64_at(stage, &sdf_path, None)?
            .map(|matrix| DMat4::from_cols_array(&matrix.0))
            .unwrap_or(DMat4::IDENTITY);
        let original_local =
            crate::project::scene::members::placement::read_root_layer_original_placement(
                stage,
                &target.prim_path,
            )?
            .map(|placement| DMat4::from_cols_array(&placement.0));
        let meters_per_unit = stage_meters_per_unit_f64(stage);
        let stage_up_axis = stage_up_axis_label(stage).to_owned();
        Self::new(
            target,
            tool_token,
            parent_world,
            start_local,
            original_local,
            meters_per_unit,
            stage_up_axis,
        )
    }

    /// Construct a session directly from exact `f64` matrices and stage units.
    pub(super) fn new(
        target: SceneAnchor,
        tool_token: u64,
        parent_world: DMat4,
        start_local: DMat4,
        original_local: Option<DMat4>,
        meters_per_unit: f64,
        stage_up_axis: String,
    ) -> Result<Self> {
        ensure!(
            tool_token != 0,
            "import reposition tool_token must be non-zero"
        );
        ensure!(
            meters_per_unit.is_finite() && meters_per_unit > 0.0,
            "stage metersPerUnit must be finite and positive"
        );
        if !parent_world.to_cols_array().iter().all(|v| v.is_finite())
            || parent_world.determinant().abs() <= 1e-18
        {
            bail!("parent_world transform must be finite and invertible");
        }
        let parent_world_inv = parent_world.inverse();
        let start_world = parent_world * start_local;
        let original_world = original_local.map(|local| parent_world * local);
        let p_local = DVec3::ZERO;
        let p_base_world = start_world.transform_point3(p_local);
        let linear_unit = linear_unit_label(meters_per_unit).to_owned();
        Ok(Self {
            target,
            tool_token,
            parent_world,
            parent_world_inv,
            start_local,
            start_world,
            original_local,
            original_world,
            base_world: start_world,
            base_yaw_offset_rad: 0.0,
            p_local,
            p_base_world,
            p_curr_world: p_base_world,
            theta_from_base: 0.0,
            linear_unit,
            meters_per_unit,
            stage_up_axis,
            pivot_mode: ImportRepositionPivotMode::Origin,
            sub_mode: ImportRepositionSubMode::Manipulate,
            snap_increments: false,
            snap_linear_step: DEFAULT_SNAP_LINEAR_STEP_M / meters_per_unit,
            snap_angle_step_deg: DEFAULT_SNAP_ANGLE_STEP_DEG,
            hover_snap_world: None,
            drag_snapshot: None,
        })
    }

    /// Current exact `f64` world transform of the moving import root.
    #[must_use]
    pub(crate) fn current_world(&self) -> DMat4 {
        DMat4::from_translation(self.p_curr_world)
            * DMat4::from_quat(DQuat::from_rotation_y(self.theta_from_base))
            * DMat4::from_translation(-self.p_base_world)
            * self.base_world
    }

    /// Current exact `f64` parent-local USD placement matrix of the moving root.
    #[must_use]
    pub(crate) fn current_local(&self) -> DMat4 {
        self.parent_world_inv * self.current_world()
    }

    /// Current exact `f64` USD [`Mat4d`] ready for atomic `TransformHistory` commit.
    #[must_use]
    pub(crate) fn current_local_mat4d(&self) -> Mat4d {
        Mat4d(self.current_local().to_cols_array())
    }

    /// Active pivot position in Bevy world metres (`f64`).
    #[must_use]
    pub(crate) fn pivot_world(&self) -> DVec3 {
        self.p_curr_world
    }

    /// Displayed `(ΔX, ΔY, ΔZ)` relative to session start in right-handed Z-up
    /// project display units.
    #[must_use]
    fn delta_project(&self) -> [f64; 3] {
        let start_pivot_world = self.start_world.transform_point3(self.p_local);
        let delta_world = self.p_curr_world - start_pivot_world;
        let project = world_to_project_meters(delta_world) / self.meters_per_unit;
        [
            normalize_zero(project.x),
            normalize_zero(project.y),
            normalize_zero(project.z),
        ]
    }

    /// Displayed vertical-up `Z°` yaw relative to session start in degrees.
    #[must_use]
    pub(super) fn rotation_z_deg(&self) -> f64 {
        normalize_zero((self.base_yaw_offset_rad + self.theta_from_base).to_degrees())
    }

    /// Returns `true` when the preview differs from session start beyond
    /// physical tolerance.
    #[must_use]
    pub(crate) fn has_pending_changes(&self) -> bool {
        !placements_match_within_tolerance(
            self.current_local(),
            self.start_local,
            self.parent_world,
        )
    }

    /// Returns `true` when a verified `usdhub:originalPlacement` exists and the
    /// preview differs from it beyond physical tolerance.
    #[must_use]
    pub(super) fn differs_from_original(&self) -> bool {
        self.original_local.is_some_and(|original| {
            !placements_match_within_tolerance(self.current_local(), original, self.parent_world)
        })
    }

    /// Apply exact signed project-unit offsets and vertical-up yaw degrees from
    /// the Move toolbar numeric inputs.
    pub(crate) fn set_transform_project(
        &mut self,
        delta_project: [f64; 3],
        rotation_z_deg: f64,
    ) -> bool {
        if !delta_project.iter().all(|v| v.is_finite()) || !rotation_z_deg.is_finite() {
            return false;
        }
        let start_pivot_world = self.start_world.transform_point3(self.p_local);
        let delta_world =
            project_meters_to_world(DVec3::from_array(delta_project) * self.meters_per_unit);
        self.p_curr_world = start_pivot_world + delta_world;
        self.theta_from_base = rotation_z_deg.to_radians() - self.base_yaw_offset_rad;
        true
    }

    /// Relocate the active pivot back to the model origin (`p_local = 0`) with
    /// zero geometry jump.
    pub(crate) fn set_pivot_mode_origin(&mut self) {
        let current_world = self.current_world();
        self.p_local = DVec3::ZERO;
        self.p_base_world = self.base_world.transform_point3(DVec3::ZERO);
        self.p_curr_world = current_world.transform_point3(DVec3::ZERO);
        self.pivot_mode = ImportRepositionPivotMode::Origin;
        self.sub_mode = ImportRepositionSubMode::Manipulate;
        self.hover_snap_world = None;
    }

    /// Lock a custom pivot at `world_point` on the moving import with zero
    /// geometry jump (`current_world()` remains invariant to `< 1e-12 m`).
    pub(crate) fn set_custom_pivot_world(&mut self, world_point: DVec3) -> bool {
        if !world_point.is_finite() {
            return false;
        }
        let current_world = self.current_world();
        if current_world.determinant().abs() <= 1e-18 {
            return false;
        }
        let new_p_local = current_world.inverse().transform_point3(world_point);
        if !new_p_local.is_finite() {
            return false;
        }
        self.p_local = new_p_local;
        self.p_base_world = self.base_world.transform_point3(new_p_local);
        self.p_curr_world = world_point;
        self.pivot_mode = ImportRepositionPivotMode::Custom;
        self.sub_mode = ImportRepositionSubMode::Manipulate;
        self.hover_snap_world = None;
        true
    }

    /// Rigidly translate the moving import in exact `f64` so its active pivot
    /// lands exactly on `target_world` while preserving current `Z°` rotation.
    pub(crate) fn snap_pivot_to_world(&mut self, target_world: DVec3) -> bool {
        if !target_world.is_finite() {
            return false;
        }
        self.p_curr_world = target_world;
        self.sub_mode = ImportRepositionSubMode::Manipulate;
        self.hover_snap_world = None;
        true
    }

    /// Preview restoring the verified original placement (when present) or
    /// session start (for legacy imports lacking a verified baseline). Strictly
    /// preview-only until explicit Apply.
    pub(crate) fn reset_preview(&mut self) {
        if let Some(original_world) = self.original_world {
            self.base_world = original_world;
            self.base_yaw_offset_rad = extract_vertical_yaw_rad(self.start_world, original_world);
            self.theta_from_base = 0.0;
            self.p_base_world = original_world.transform_point3(self.p_local);
            self.p_curr_world = self.p_base_world;
        } else {
            self.base_world = self.start_world;
            self.base_yaw_offset_rad = 0.0;
            self.theta_from_base = 0.0;
            self.p_base_world = self.start_world.transform_point3(self.p_local);
            self.p_curr_world = self.p_base_world;
        }
        self.hover_snap_world = None;
    }

    pub(crate) fn begin_drag_snapshot(&mut self) {
        self.drag_snapshot = Some(DragSnapshot {
            p_curr_world: self.p_curr_world,
            theta_from_base: self.theta_from_base,
        });
    }

    pub(super) fn apply_gizmo_translation(&mut self, total_world: DVec3) -> bool {
        let Some(snapshot) = self.drag_snapshot else {
            return false;
        };
        if !total_world.is_finite() {
            return false;
        }
        self.p_curr_world = snapshot.p_curr_world + total_world;
        true
    }

    /// Apply a `GizmoResult::Rotation` cumulative drag angle in exact `f64`.
    /// Glacial's rotation subgizmo reports `total` with opposite sign to the
    /// applied visual sweep (`delta = -angle_delta`), so cumulative yaw about
    /// canonical `+Y_w` is `-total_rad * axis.y.signum()`.
    pub(super) fn apply_gizmo_rotation(&mut self, axis: DVec3, total_rad: f64) -> bool {
        let Some(snapshot) = self.drag_snapshot else {
            return false;
        };
        if !axis.is_finite() || !total_rad.is_finite() || axis.y.abs() < 0.5 {
            return false;
        }
        let yaw_delta = -total_rad * axis.y.signum();
        self.theta_from_base = snapshot.theta_from_base + yaw_delta;
        true
    }

    pub(crate) fn rollback_active_drag(&mut self) {
        if let Some(snapshot) = self.drag_snapshot.take() {
            self.p_curr_world = snapshot.p_curr_world;
            self.theta_from_base = snapshot.theta_from_base;
        }
    }

    pub(crate) fn end_drag_snapshot(&mut self) {
        self.drag_snapshot = None;
    }

    #[must_use]
    pub(crate) fn read_model(&self) -> ImportRepositionReadModel {
        ImportRepositionReadModel {
            target: self.target.clone(),
            tool_token: self.tool_token,
            delta_project: self.delta_project(),
            rotation_z_deg: self.rotation_z_deg(),
            linear_unit: self.linear_unit.clone(),
            meters_per_unit: self.meters_per_unit,
            stage_up_axis: self.stage_up_axis.clone(),
            coordinate_convention: COORDINATE_CONVENTION_Z_UP.to_owned(),
            pivot_mode: self.pivot_mode,
            pivot_world: self.p_curr_world.to_array(),
            sub_mode: self.sub_mode,
            snap_increments: self.snap_increments,
            snap_linear_step: self.snap_linear_step,
            snap_angle_step_deg: self.snap_angle_step_deg,
            hover_snap_world: self.hover_snap_world.map(|point| point.to_array()),
            has_verified_original_placement: self.original_local.is_some(),
            has_pending_changes: self.has_pending_changes(),
            differs_from_original: self.differs_from_original(),
        }
    }
}

fn normalize_zero(value: f64) -> f64 {
    if value.abs() < 1e-12 { 0.0 } else { value }
}
