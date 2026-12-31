use bevy::math::{DMat4, DQuat, DVec3};
use bevy::prelude::*;
use openusd::gf::Mat4d;
use openusd::usd::Stage;

use crate::live::{TransformHistory, current_transform, current_transform_matrix};

#[test]
fn transform_history_preserves_exact_f64_large_coordinates_orientation_and_scale() {
    let stage = Stage::builder()
        .in_memory("f64-transform-history.usda")
        .expect("in-memory stage");
    stage
        .define_prim("/SceneRoot/Member_test")
        .expect("define member");

    let initial_dmat = DMat4::from_scale_rotation_translation(
        DVec3::new(1.25, 0.75, 2.5),
        DQuat::from_rotation_y(0.6123456789012345),
        DVec3::new(100_000.123456, -250_000.654321, 42.987654),
    );
    let moved_dmat = DMat4::from_scale_rotation_translation(
        DVec3::new(1.25, 0.75, 2.5),
        DQuat::from_rotation_y(1.2345678901234567),
        DVec3::new(100_015.987654, -249_991.111222, 43.333444),
    );
    let initial = Mat4d(initial_dmat.to_cols_array());
    let moved = Mat4d(moved_dmat.to_cols_array());

    let mut history = TransformHistory::default();
    history
        .author_matrix(&stage, "/SceneRoot/Member_test", initial)
        .expect("author initial matrix");
    let read_initial =
        current_transform_matrix(&stage, "/SceneRoot/Member_test").expect("initial matrix present");
    for (got, want) in read_initial.0.iter().zip(initial.0.iter()) {
        assert!(
            (got - want).abs() < 1e-12,
            "initial f64 matrix precision mismatch: got {got}, want {want}"
        );
    }

    history
        .author_matrix(&stage, "/SceneRoot/Member_test", moved)
        .expect("author moved matrix");
    let read_moved =
        current_transform_matrix(&stage, "/SceneRoot/Member_test").expect("moved matrix present");
    for (got, want) in read_moved.0.iter().zip(moved.0.iter()) {
        assert!(
            (got - want).abs() < 1e-12,
            "moved f64 matrix precision mismatch: got {got}, want {want}"
        );
    }

    assert!(history.undo(&stage).expect("undo move"));
    let after_undo =
        current_transform_matrix(&stage, "/SceneRoot/Member_test").expect("undone matrix present");
    for (got, want) in after_undo.0.iter().zip(initial.0.iter()) {
        assert!(
            (got - want).abs() < 1e-12,
            "undo f64 matrix precision mismatch: got {got}, want {want}"
        );
    }

    assert!(history.redo(&stage).expect("redo move"));
    let after_redo =
        current_transform_matrix(&stage, "/SceneRoot/Member_test").expect("redone matrix present");
    for (got, want) in after_redo.0.iter().zip(moved.0.iter()) {
        assert!(
            (got - want).abs() < 1e-12,
            "redo f64 matrix precision mismatch: got {got}, want {want}"
        );
    }
}

#[test]
fn transform_history_preserves_bevy_transform_api_compatibility() {
    let stage = Stage::builder()
        .in_memory("f32-transform-compat.usda")
        .expect("in-memory stage");
    stage.define_prim("/World/Box").expect("define box");

    let mut history = TransformHistory::default();
    let target = Transform::from_xyz(3.0, -4.5, 9.25);
    history
        .author(&stage, "/World/Box", target)
        .expect("author transform");
    let read_back = current_transform(&stage, "/World/Box").expect("transform present");
    assert!((read_back.translation - target.translation).length() < 1e-5);

    assert!(
        history
            .undo(&stage)
            .expect("undo clears unauthored transform")
    );
    assert!(current_transform(&stage, "/World/Box").is_none());

    assert!(history.redo(&stage).expect("redo restores transform"));
    let redone = current_transform(&stage, "/World/Box").expect("transform redone");
    assert!((redone.translation - target.translation).length() < 1e-5);
}

#[test]
fn transform_history_undo_prim_and_redo_prim_return_mutated_path_for_authored_and_cleared() {
    let stage = Stage::builder()
        .in_memory("undo-redo-prim-paths.usda")
        .expect("in-memory stage");
    stage
        .define_prim("/World/Unauthored")
        .expect("define unauthored");
    stage
        .define_prim("/World/Authored")
        .expect("define authored");

    let mut history = TransformHistory::default();
    assert_eq!(history.undo_prim(&stage).expect("empty undo"), None);
    assert_eq!(history.redo_prim(&stage).expect("empty redo"), None);

    // Edit 1: unauthored prim (`before: None` -> clear_transform on undo).
    let target_a = Transform::from_xyz(1.0, 2.0, 3.0);
    history
        .author(&stage, "/World/Unauthored", target_a)
        .expect("author unauthored prim");

    // Edit 2 & 3: authored prim (`before: Some(matrix)` on second edit).
    let target_b1 = Transform::from_xyz(4.0, 5.0, 6.0);
    let target_b2 = Transform::from_xyz(7.0, 8.0, 9.0);
    history
        .author(&stage, "/World/Authored", target_b1)
        .expect("author first transform on authored prim");
    history
        .author(&stage, "/World/Authored", target_b2)
        .expect("author second transform on authored prim");

    // Undo Edit 3 -> restores `target_b1` and reports `/World/Authored`.
    assert_eq!(
        history.undo_prim(&stage).expect("undo authored"),
        Some("/World/Authored".to_owned())
    );
    let restored_b1 = current_transform(&stage, "/World/Authored").expect("restored transform");
    assert!((restored_b1.translation - target_b1.translation).length() < 1e-5);

    // Redo Edit 3 -> restores `target_b2` and reports `/World/Authored`.
    assert_eq!(
        history.redo_prim(&stage).expect("redo authored"),
        Some("/World/Authored".to_owned())
    );
    let restored_b2 = current_transform(&stage, "/World/Authored").expect("redone transform");
    assert!((restored_b2.translation - target_b2.translation).length() < 1e-5);

    // Undo back through all three edits down to cleared `/World/Unauthored`.
    assert_eq!(
        history.undo_prim(&stage).expect("undo 3"),
        Some("/World/Authored".to_owned())
    );
    assert_eq!(
        history.undo_prim(&stage).expect("undo 2"),
        Some("/World/Authored".to_owned())
    );
    assert!(current_transform(&stage, "/World/Authored").is_none());
    assert_eq!(
        history.undo_prim(&stage).expect("undo 1"),
        Some("/World/Unauthored".to_owned())
    );
    assert!(current_transform(&stage, "/World/Unauthored").is_none());
    assert_eq!(history.undo_prim(&stage).expect("undo empty"), None);

    // Redo Edit 1 -> restores `target_a` and reports `/World/Unauthored`.
    assert_eq!(
        history.redo_prim(&stage).expect("redo 1"),
        Some("/World/Unauthored".to_owned())
    );
    let redone_a = current_transform(&stage, "/World/Unauthored").expect("redone unauthored");
    assert!((redone_a.translation - target_a.translation).length() < 1e-5);
}
