use bevy::camera::primitives::Aabb;
use bevy::math::Affine3A;
use bevy::prelude::*;
use usd_bevy::UsdPrimRef;
use usd_bevy::route::xform::{UsdFullLocalAffine, UsdResetXformStack, UsdResidualAffine};
use viewport_protocol::{
    FocusMode, SceneAnchor, SelectionReadModel, ViewportCommand, ViewportEvent,
};

use super::support::command_test_app;
use crate::api::bridge::commands::apply_viewport_commands;
use crate::api::bridge::tree::apply_tree_commands;
use crate::api::{ViewportCommandInbox, ViewportEventOutbox, ViewportTreeCommandInbox};
use crate::viewport::navigation::camera::{ArcballCamera, FlyTo};
use crate::viewport::rendering::scene::{SceneAnchorIndex, SelectedTargets};

fn framing_tree_app() -> App {
    let mut app = command_test_app();
    app.add_systems(Update, apply_tree_commands.after(apply_viewport_commands));
    app.world_mut()
        .spawn((ArcballCamera::default(), Projection::default()));
    app
}

#[test]
fn tree_world_matrix_honors_full_local_affine_residual_and_reset_xform_stack_in_f64() {
    let mut app = framing_tree_app();

    // Stage root "/" applies Z-up -> Y-up rotation once.
    let stage_root = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/"),
            Transform::from_rotation(Quat::from_rotation_x(-core::f32::consts::FRAC_PI_2)),
            Visibility::Visible,
        ))
        .id();

    // Parent carries a degraded TRS (Identity) + true UsdFullLocalAffine = scale(0.001) * RotX(-90deg),
    // mirroring the millimeter NORIA_900 failure mode where world_matrix previously missed by ~571 m.
    let full_parent_mat = Mat4::from_scale_rotation_translation(
        Vec3::splat(0.001),
        Quat::from_rotation_x(-core::f32::consts::FRAC_PI_2),
        Vec3::ZERO,
    );
    let full_parent = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/Root"),
            Transform::IDENTITY,
            UsdFullLocalAffine(Affine3A::from_mat4(full_parent_mat)),
            Visibility::Visible,
        ))
        .id();
    let full_leaf = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/Root/Leaf"),
            Transform::from_xyz(495_300.0, 0.0, 10_000.0),
            Aabb::from_min_max(Vec3::splat(-1000.0), Vec3::splat(1000.0)),
            Mesh3d::default(),
            Visibility::Visible,
            ChildOf(full_parent),
        ))
        .id();

    // Residual shear child under a translated parent.
    let shear_parent = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/ShearParent"),
            Transform::from_xyz(10.0, 0.0, 0.0),
            Visibility::Visible,
        ))
        .id();
    let shear_residual = Affine3A::from_mat4(Mat4::from_cols(
        Vec4::new(1.0, 0.0, 0.0, 0.0),
        Vec4::new(0.5, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ));
    let shear_leaf = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/ShearParent/Sheared"),
            Transform::IDENTITY,
            UsdResidualAffine(shear_residual),
            Aabb::from_min_max(Vec3::new(0.0, 2.0, 0.0), Vec3::new(0.0, 2.0, 0.0)),
            Mesh3d::default(),
            Visibility::Visible,
            ChildOf(shear_parent),
        ))
        .id();

    // ResetXformStack child under stage root "/" -> translated parent -> reset child.
    let reset_parent = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/ResetParent"),
            Transform::from_xyz(999.0, 999.0, 999.0),
            Visibility::Visible,
            ChildOf(stage_root),
        ))
        .id();
    let reset_leaf = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/ResetParent/Reset"),
            Transform::from_xyz(0.0, 0.0, 5.0),
            UsdResetXformStack,
            Aabb::from_min_max(Vec3::splat(-0.5), Vec3::splat(0.5)),
            Mesh3d::default(),
            Visibility::Visible,
            ChildOf(reset_parent),
        ))
        .id();

    let full_anchor = SceneAnchor::active_session("/Root/Leaf");
    let shear_anchor = SceneAnchor::active_session("/ShearParent/Sheared");
    let reset_anchor = SceneAnchor::active_session("/ResetParent/Reset");
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![
            (full_anchor.clone(), full_leaf),
            (shear_anchor.clone(), shear_leaf),
            (reset_anchor.clone(), reset_leaf),
        ]);

    // 1. Focus UsdFullLocalAffine descendant: scale(0.001) * RotX(-90deg) maps (495300, 0, 10000) -> (495.3, 10.0, 0.0).
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::FocusTarget {
            target: full_anchor,
            mode: FocusMode::FrameTarget,
        });
    app.update();
    let full_focus = app.world().resource::<FlyTo>().target_focus;
    assert!(
        (full_focus.x - 495.3).abs() < 1.0e-3
            && (full_focus - Vec3::new(495.3, 10.0, 0.0)).length() < 0.5,
        "UsdFullLocalAffine leaf must frame near (495.3, 10.0, 0.0), got {full_focus:?}"
    );

    // 2. Focus UsdResidualAffine descendant: shear Y->X by 0.5 at y=2 plus parent +10X -> (11.0, 2.0, 0.0).
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::FocusTarget {
            target: shear_anchor,
            mode: FocusMode::FrameTarget,
        });
    app.update();
    let shear_focus = app.world().resource::<FlyTo>().target_focus;
    assert!(
        (shear_focus - Vec3::new(11.0, 2.0, 0.0)).length() < 0.05,
        "UsdResidualAffine leaf must frame near (11.0, 2.0, 0.0), got {shear_focus:?}"
    );

    // 3. Focus UsdResetXformStack descendant: ignores parent (999,999,999), applies stage root RotX(-90deg) once to (0,0,5) -> (0,5,0).
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::FocusTarget {
            target: reset_anchor,
            mode: FocusMode::FrameTarget,
        });
    app.update();
    let reset_focus = app.world().resource::<FlyTo>().target_focus;
    assert!(
        reset_focus.x.abs() < 1.0e-3 && (reset_focus - Vec3::new(0.0, 5.0, 0.0)).length() < 0.5,
        "UsdResetXformStack leaf must frame near (0.0, 5.0, 0.0), got {reset_focus:?}"
    );
}

#[test]
fn frame_selection_unions_all_selected_targets_and_rejects_empty_origin_containers() {
    let mut app = framing_tree_app();

    let first = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/PartA"),
            Transform::from_xyz(450.0, 10.0, 0.0),
            Aabb::from_min_max(Vec3::splat(-1.0), Vec3::splat(1.0)),
            Mesh3d::default(),
            Visibility::Visible,
        ))
        .id();
    let second = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/PartB"),
            Transform::from_xyz(550.0, 10.0, 0.0),
            Aabb::from_min_max(Vec3::splat(-1.0), Vec3::splat(1.0)),
            Mesh3d::default(),
            Visibility::Visible,
        ))
        .id();
    let unbound_material = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Materials/Steel"),
            Visibility::Visible,
        ))
        .id();
    let empty_origin_scope = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/EmptyScope"),
            Transform::IDENTITY,
            Visibility::Visible,
        ))
        .id();

    let anchor_a = SceneAnchor::active_session("/World/PartA");
    let anchor_b = SceneAnchor::active_session("/World/PartB");
    let anchor_mat = SceneAnchor::active_session("/World/Materials/Steel");
    let anchor_empty = SceneAnchor::active_session("/World/EmptyScope");

    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![
            (anchor_a.clone(), first),
            (anchor_b.clone(), second),
            (anchor_mat.clone(), unbound_material),
            (anchor_empty.clone(), empty_origin_scope),
        ]);

    // Select both PartA and PartB, then focus primary (the exact FrameSelection path).
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            targets: vec![anchor_a.clone(), anchor_b.clone()],
            primary: Some(anchor_b.clone()),
        })
        .expect("multi-selection");

    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::FocusTarget {
            target: anchor_b.clone(),
            mode: FocusMode::FrameTarget,
        });
    app.update();

    let fly = app.world().resource::<FlyTo>();
    assert!(
        (fly.target_focus.x - 500.0).abs() < 1.0e-3
            && (fly.target_focus - Vec3::new(500.0, 10.0, 0.0)).length() < 2.0,
        "multi-selection FrameSelection must union both targets around (500, 10, 0), got {:?}",
        fly.target_focus
    );
    assert!(
        fly.target_distance > 50.0,
        "multi-selection distance must enclose the 102 m span, got {}",
        fly.target_distance
    );
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.targets,
        vec![anchor_a, anchor_b],
        "multi-selection FrameSelection must preserve all selected targets"
    );

    // Unbound non-geometry prim (no Transform) must reject cleanly instead of deferring forever.
    let req_mat =
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::FocusTarget {
                target: anchor_mat,
                mode: FocusMode::FrameTarget,
            });
    app.update();
    let events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        events
            .iter()
            .any(|ev| ev.request_id.as_deref() == Some(req_mat.as_str())
                && matches!(ev.event, ViewportEvent::CommandRejected { .. })),
        "unbound non-geometry prim must emit CommandRejected, got {events:?}"
    );
    assert_eq!(
        app.world()
            .resource::<ViewportTreeCommandInbox>()
            .pending_focus_count(),
        0,
        "rejected non-geometry prim must not stay deferred"
    );

    // Empty identity-origin container at (0,0,0) with no geometry must reject cleanly instead of Point(0,0,0).
    let req_empty =
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::FocusTarget {
                target: anchor_empty,
                mode: FocusMode::FrameTarget,
            });
    app.update();
    let events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        events
            .iter()
            .any(|ev| ev.request_id.as_deref() == Some(req_empty.as_str())
                && matches!(ev.event, ViewportEvent::CommandRejected { .. })),
        "empty identity-origin container must emit CommandRejected instead of Point(0,0,0), got {events:?}"
    );
}
