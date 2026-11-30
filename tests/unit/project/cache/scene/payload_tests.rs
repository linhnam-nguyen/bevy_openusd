use super::*;

#[test]
fn scene_timeline_rejects_nonfinite_reversed_and_invalid_rate() {
    let valid = SceneTimelineDomain {
        start_time_code: 10.0,
        end_time_code: 58.0,
        time_codes_per_second: 24.0,
    };
    assert!(valid.validate().is_ok());
    assert!(
        SceneTimelineDomain {
            end_time_code: 9.0,
            ..valid
        }
        .validate()
        .is_err()
    );
    assert!(
        SceneTimelineDomain {
            start_time_code: f64::NAN,
            ..valid
        }
        .validate()
        .is_err()
    );
    assert!(
        SceneTimelineDomain {
            time_codes_per_second: 0.0,
            ..valid
        }
        .validate()
        .is_err()
    );
}

#[test]
fn scene_animation_rejects_duplicate_samples_and_binding_names() -> Result<()> {
    let stage = usd_support::open_fixture_stage("skel.usda");
    let bytes = prepare_animation_payload(&stage, "/World/Rig/Arm")?.expect("bound mesh animation");
    let original: SceneAnimationBlob = serde_json::from_slice(&bytes)?;
    let mut duplicate_time = original.clone();
    duplicate_time.samples.push(original.samples[0].clone());
    assert!(duplicate_time.validate().is_err());
    let mut duplicate_binding = original;
    duplicate_binding.joint_order[1] = duplicate_binding.joint_order[0].clone();
    assert!(duplicate_binding.validate().is_err());
    Ok(())
}

#[test]
fn scene_animation_payload_covers_bound_skeleton_data() -> Result<()> {
    let stage = usd_support::open_fixture_stage("skel.usda");
    let bytes = prepare_animation_payload(&stage, "/World/Rig/Arm")?
        .expect("bound mesh has a Scene animation payload");
    let payload: SceneAnimationBlob = serde_json::from_slice(&bytes)?;
    payload.validate()?;
    assert_eq!(payload.version, SCENE_ANIMATION_VERSION);
    assert_eq!(payload.source_path, "/World/Rig/Anim");
    assert_eq!(payload.joint_order, vec!["root", "root/tip"]);
    assert_eq!(payload.samples.len(), 1);
    assert_eq!(payload.samples[0].translations.len(), 2);
    assert_eq!(payload.samples[0].rotations.len(), 2);
    assert_eq!(payload.samples[0].scales.len(), 2);
    Ok(())
}
