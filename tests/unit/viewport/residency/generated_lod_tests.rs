use super::*;

#[test]
fn adaptive_generated_lod_bounds_scale_while_preserving_exit_above_enter_hysteresis() {
    let (base_enter, base_exit) = scaled_generated_lod_bounds(1.0);
    let (scaled_enter, scaled_exit) = scaled_generated_lod_bounds(1.60);
    assert!(scaled_enter > base_enter);
    assert!(scaled_exit > base_exit);
    assert!(scaled_exit > scaled_enter);
    assert_eq!(
        scaled_generated_lod_bounds(f32::NAN),
        (base_enter, base_exit)
    );
    assert_eq!(scaled_generated_lod_bounds(0.5), (base_enter, base_exit));
}
