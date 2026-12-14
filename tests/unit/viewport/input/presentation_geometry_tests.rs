use super::*;

fn sample(revision: u64, ordinal: u32, size: Vec2) -> PointerMotion {
    PointerMotion {
        sequence: u64::from(ordinal),
        geometry_revision: revision,
        stream_generation: 7,
        x_css_pixels: 15.0,
        y_css_pixels: 20.0,
        dx_css_pixels: 3.0,
        dy_css_pixels: 4.0,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: size.x,
        viewport_css_height: size.y,
    }
}

#[test]
fn resize_retires_gesture_and_old_or_future_motion_cannot_replace_geometry() {
    let mut input = ViewportNavigationInput::default();
    let old = Vec2::new(800.0, 600.0);
    let new = Vec2::new(1200.0, 700.0);
    input.apply_presentation_extent(1, 7, 1, old);
    let before = input.gesture_revision();
    input.apply_presentation_extent(2, 7, 2, new);
    assert_ne!(input.gesture_revision(), before);
    let after = input.gesture_revision();
    assert!(!input.accept_motion_geometry(&sample(1, 7, old)));
    assert!(!input.accept_motion_geometry(&sample(3, 1, new)));
    assert!(!input.accept_motion_geometry(&sample(2, 1, old)));
    assert!(input.accept_motion_geometry(&sample(2, 1, new)));
    assert_eq!(input.viewport_size, new);
    input.apply_presentation_extent(3, 7, 2, new);
    assert_eq!(input.gesture_revision(), after);
    assert_eq!(input.viewport_size, new);
    // Same-size origin changes still create a new coordinate revision.
    input.apply_presentation_extent(4, 7, 3, new);
    assert_ne!(input.gesture_revision(), after);
    assert!(!input.accept_motion_geometry(&sample(2, 2, new)));
}

#[test]
fn retired_surface_rejects_motion_and_stale_extent_cannot_reopen_it() {
    let mut input = ViewportNavigationInput::default();
    let size = Vec2::new(800.0, 600.0);
    input.apply_presentation_extent(1, 7, 1, size);
    input.apply_presentation_extent(2, 7, 2, Vec2::ZERO);
    input.apply_presentation_extent(3, 7, 1, size);
    assert_eq!(input.viewport_size, Vec2::ZERO);
    assert!(!input.accept_motion_geometry(&sample(1, 2, size)));
    input.apply_presentation_extent(4, 7, 3, size);
    assert!(input.accept_motion_geometry(&sample(3, 1, size)));
}

#[test]
fn same_generation_release_retains_geometry_and_sequence_fences() {
    let mut input = ViewportNavigationInput::default();
    let size = Vec2::new(800.0, 600.0);
    input.begin_stream_generation(7);
    input.apply_presentation_extent(25, 7, 25, size);
    input.apply_pointer_motion(sample(25, 100, size));
    input.release_input();
    assert_eq!(input.presentation_revision, Some((7, 25)));
    assert_eq!(input.last_motion_sequence, 100);
    assert!(!input.accept_motion_geometry(&sample(24, 101, size)));
    input.apply_presentation_extent(24, 7, 26, size * 2.0);
    assert_eq!(input.viewport_size, size);
    input.apply_presentation_extent(26, 7, 26, size * 2.0);
    assert_eq!(input.presentation_revision, Some((7, 26)));
    assert!(!input.accept_motion_geometry(&sample(25, 102, size)));
}

#[test]
fn trusted_new_stream_accepts_recreated_surface_without_old_generation() {
    let mut input = ViewportNavigationInput::default();
    let size = Vec2::new(800.0, 600.0);
    input.begin_stream_generation(7);
    input.apply_presentation_extent(25, 7, 25, size);
    input.begin_stream_generation(8);
    input.apply_presentation_extent(1, 8, 1, size);
    assert_eq!(input.presentation_revision, Some((8, 1)));
    assert!(!input.accept_motion_geometry(&sample(25, 100, size)));
    let mut current = sample(1, 1, size);
    current.stream_generation = 8;
    assert!(input.accept_motion_geometry(&current));
}

#[test]
fn invalid_initial_extent_does_not_bind_generation() {
    let mut input = ViewportNavigationInput::default();
    let size = Vec2::new(800.0, 600.0);
    input.apply_presentation_extent(0, 9, 1, size);
    assert_eq!(input.generation, 0);
    assert!(input.presentation_revision.is_none());
    input.apply_presentation_extent(1, 7, 1, size);
    assert_eq!(input.presentation_revision, Some((7, 1)));
}

#[test]
fn replacement_restarts_revision_even_at_same_stream_generation() {
    let mut input = ViewportNavigationInput::default();
    let size = Vec2::new(800.0, 600.0);
    input.apply_presentation_extent(25, 7, 25, size);
    input.clear_remote_state();
    assert!(input.presentation_revision.is_none());
    input.apply_presentation_extent(1, 7, 1, size);
    assert_eq!(input.presentation_revision, Some((7, 1)));
}

#[test]
fn coordinate_change_invalidates_reliable_snapshot_and_pick_epoch() {
    let mut input = ViewportNavigationInput::default();
    let size = Vec2::new(800.0, 600.0);
    input.apply_presentation_extent(1, 7, 1, size);
    input.apply_remote_command(InputCommand::PointerMotion(sample(1, 1, size)));
    assert!(input.reliable_pointer.is_some());
    let epoch = input.primary_epoch;
    input.apply_presentation_extent(2, 7, 2, size);
    assert!(input.reliable_pointer.is_none());
    assert_ne!(input.primary_epoch, epoch);
    assert!(input.primary_edges.is_empty());
    let epoch = input.primary_epoch;
    input.apply_presentation_extent(3, 7, 2, size);
    assert_eq!(input.primary_epoch, epoch);
}
