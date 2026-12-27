use super::*;

#[test]
fn adaptive_visual_streaming_rate_scales_with_floors_and_preserves_pinned_candidates() {
    let base_cfg = VisualPolicyConfig::default();
    let scaled_cfg = effective_visual_policy_config(base_cfg, 0.25);
    assert_eq!(scaled_cfg.max_changes_per_frame, 2);
    assert_eq!(scaled_cfg.max_new_bytes_per_frame, 16 * 1024 * 1024);

    let floored_cfg = effective_visual_policy_config(base_cfg, 0.01);
    assert_eq!(floored_cfg.max_changes_per_frame, 1);
    assert_eq!(floored_cfg.max_new_bytes_per_frame, 4 * 1024 * 1024);
    assert_eq!(effective_visual_policy_config(base_cfg, 1.0), base_cfg);

    let mut policy = VisualPolicy::default();
    let paths = vec!["/Pinned".to_owned()];
    let loaded = BTreeSet::from(["/Pinned".to_owned()]);
    let pinned_cold = VisualCandidate {
        path: "/Pinned".to_owned(),
        bound_known: true,
        visible: false,
        selected: true,
        camera_mount: false,
        editing: false,
        projected_pixels: Some(0.5),
        distance: 500.0,
        estimated_bytes: 1024,
    };
    for _ in 0..5 {
        let plan = policy.plan(floored_cfg, &paths, &loaded, &[pinned_cold.clone()]);
        assert!(plan.unload.is_empty());
    }
}
