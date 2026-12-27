use super::*;

#[test]
fn adaptive_authored_lod_thresholds_scale_while_preserving_exact_override() {
    let variants = vec![
        LodChoice {
            set_name: "lod".to_owned(),
            variant_name: "high".to_owned(),
            detail: 100,
        },
        LodChoice {
            set_name: "lod".to_owned(),
            variant_name: "medium".to_owned(),
            detail: 50,
        },
        LodChoice {
            set_name: "lod".to_owned(),
            variant_name: "low".to_owned(),
            detail: 1,
        },
    ];
    let baseline_thresholds = scaled_lod_thresholds(LodThresholds::default(), 1.0);
    let biased_thresholds = scaled_lod_thresholds(LodThresholds::default(), 1.60);
    assert!(biased_thresholds.high_pixels > baseline_thresholds.high_pixels);
    assert!(biased_thresholds.medium_pixels > baseline_thresholds.medium_pixels);
    assert_eq!(biased_thresholds.hysteresis, baseline_thresholds.hysteresis);

    // At 300px: baseline chooses High (100), while 1.60x biased chooses Medium (50).
    let baseline_choice = choose_authored_lod(&variants, 300.0, None, false, baseline_thresholds)
        .expect("baseline choice");
    let biased_choice = choose_authored_lod(&variants, 300.0, None, false, biased_thresholds)
        .expect("biased choice");
    let exact_choice = choose_authored_lod(&variants, 300.0, None, true, biased_thresholds)
        .expect("exact selected choice");
    assert_eq!(baseline_choice.detail, 100);
    assert_eq!(biased_choice.detail, 50);
    assert_eq!(exact_choice.detail, 100);
}
