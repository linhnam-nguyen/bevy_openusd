use super::*;

#[test]
fn unreviewed_device_never_enables_auto() {
    let proof = DeviceProof {
        fingerprint: Some("unreviewed".into()),
        culling: true,
        epoch: 1,
    };
    assert!(!auto_eligible(
        &proof,
        UVec2::new(1920, 1080),
        false,
        true,
        false
    ));
    assert!(!auto_eligible(
        &proof,
        UVec2::new(1920, 1080),
        true,
        true,
        false
    ));
    assert!(!auto_eligible(
        &DeviceProof::default(),
        UVec2::ONE,
        false,
        false,
        false
    ));
}

#[test]
fn arcball_marker_does_not_authorize_mounted_camera() {
    let mounted = CameraMount::Mounted {
        prim_path: "/AuthoredCamera".into(),
    };
    assert!(!free_camera(&mounted, true));
    assert!(!free_camera(&CameraMount::Arcball, false));
    assert!(free_camera(&CameraMount::Arcball, true));
}

#[test]
fn unowned_depth_prepass_survives_trial_and_fallback() {
    assert_eq!(owned_markers(None, true, false, None), (true, false, None));
    let owned = OwnedPrepass {
        depth: false,
        occlusion: true,
    };
    assert_eq!(
        owned_markers(Some(Mode::Candidate), true, false, None),
        (true, true, Some(owned))
    );
    assert_eq!(
        owned_markers(None, true, true, Some(owned)),
        (true, false, None)
    );
    // An external occlusion owner must also survive.
    assert_eq!(owned_markers(None, true, true, None), (true, true, None));
    let owned = OwnedPrepass {
        depth: true,
        occlusion: true,
    };
    assert_eq!(
        owned_markers(None, true, true, Some(owned)),
        (false, false, None)
    );
}

#[test]
fn requested_section_rejects_even_before_projection() {
    let mut settings = ViewerSettingsState::default();
    let clip = SectionClipProjectionState::default();
    assert!(clipping_clear(&settings, &clip));
    settings.set_section_box_enabled(true);
    assert!(!clipping_clear(&settings, &clip));
}

#[test]
fn lighting_admission_is_consumed_in_the_current_post_update() {
    #[derive(Resource, Default)]
    struct Observed(bool);
    fn set_lighting(mut settings: ResMut<ViewerSettingsState>) {
        settings.0.camera_relative_lighting_admitted =
            settings.environment().camera_relative_lighting;
    }
    fn observe(settings: Res<ViewerSettingsState>, mut observed: ResMut<Observed>) {
        observed.0 = settings.0.camera_relative_lighting_admitted;
    }
    let mut app = App::new();
    app.init_resource::<ViewerSettingsState>()
        .init_resource::<Observed>()
        .add_systems(PostUpdate, observe.after(LightingAdmissionSet))
        .add_systems(PostUpdate, set_lighting.in_set(LightingAdmissionSet));
    for value in [true, false, true] {
        app.world_mut()
            .resource_mut::<ViewerSettingsState>()
            .0
            .environment
            .camera_relative_lighting = value;
        app.update();
        assert_eq!(app.world().resource::<Observed>().0, value);
    }
}

#[test]
fn default_deferred_route_and_transmissive_materials_are_rejected() {
    use bevy::pbr::{DefaultOpaqueRendererMethod, StandardMaterial};
    let material = StandardMaterial::default();
    assert!(compatibility::standard_opaque_forward(
        &material,
        &DefaultOpaqueRendererMethod::forward()
    ));
    assert!(!compatibility::standard_opaque_forward(
        &material,
        &DefaultOpaqueRendererMethod::deferred()
    ));
    let material = StandardMaterial {
        specular_transmission: 0.5,
        ..default()
    };
    assert!(!compatibility::standard_opaque_forward(
        &material,
        &DefaultOpaqueRendererMethod::forward()
    ));
}

#[test]
fn competing_registered_material_route_is_not_standard_only() {
    use crate::viewport::navigation::section_box::SectionClipMaterial;
    use bevy::asset::AssetPlugin;
    use bevy::pbr::{MaterialPlugin, MaterialRouteRegistry, MeshMaterial3d, StandardMaterial};
    let mut app = App::new();
    app.add_plugins(AssetPlugin::default())
        .add_plugins(MaterialPlugin::<StandardMaterial>::default())
        .add_plugins(MaterialPlugin::<SectionClipMaterial>::default());
    let entity = app
        .world_mut()
        .spawn(MeshMaterial3d::<StandardMaterial>(Handle::default()))
        .id();
    let standard_only = |world: &World| {
        world
            .resource::<MaterialRouteRegistry>()
            .is_standard_only(&world.entity(entity))
    };
    assert!(standard_only(app.world()));
    app.world_mut()
        .entity_mut(entity)
        .insert(MeshMaterial3d::<SectionClipMaterial>(Handle::default()));
    assert!(!standard_only(app.world()));
    app.world_mut()
        .entity_mut(entity)
        .remove::<MeshMaterial3d<StandardMaterial>>();
    assert!(!standard_only(app.world()));
}

#[test]
fn benchmark_scene_revision_rejects_pending_edits_and_changes_after_drain() {
    let stage = openusd::usd::Stage::builder()
        .in_memory("occlusion-scene-revision.usda")
        .expect("in-memory stage");
    let live = LiveStage::new(stage);
    let index = SceneAnchorIndex::default();
    let mut time = StageTime::default();
    let before = SceneRevision::capture(&live, &index, &time).expect("initial scene token");
    usd_bevy::authoring::define_prim(&live.stage, "/World", "Xform")
        .expect("author new prim without replacing the stage");
    assert_eq!(live.stage_identity(), before.stage_identity);
    assert!(live.authoring_generation().0 > before.authoring);
    assert!(SceneRevision::capture(&live, &index, &time).is_none());
    live.drain_change_batch().expect("drain authored edit");
    let after = SceneRevision::capture(&live, &index, &time).expect("updated scene token");
    assert_ne!(before, after);
    assert_eq!(after.stage_identity, before.stage_identity);
    assert!(after.authoring > before.authoring);
    time.current = 1.0;
    assert_ne!(SceneRevision::capture(&live, &index, &time), Some(after));
    time.current = f64::NAN;
    assert!(SceneRevision::capture(&live, &index, &time).is_none());
}

#[test]
fn unavailable_witness_invalidates_receipt_mode_resolution_for_all_modes() {
    use bevy::pbr::LateOcclusionDispatchWitness;
    use bevy::render::sync_world::MainEntity;
    use bevy::render::view::RetainedViewEntity;

    let view = RetainedViewEntity::new(MainEntity::from(Entity::from_bits(7)), None, 0);
    let healthy_default = LateOcclusionDispatchWitness::default();
    assert_eq!(healthy_default.was_encoded(&view), Some(false));

    let missing_witness: Option<&LateOcclusionDispatchWitness> = None;
    let observation = missing_witness.and_then(|witness| witness.was_encoded(&view));
    assert_eq!(observation, None);

    for (mode, depth, occlusion) in [
        (Mode::Baseline, false, false),
        (Mode::Depth, true, false),
        (Mode::Candidate, true, true),
    ] {
        let (actual, reason) = receipt::resolve_prepared_mode(
            observation,
            mode,
            mode,
            depth,
            occlusion,
            depth,
            None,
            None,
            None,
        );
        assert_eq!(actual, None);
        assert_eq!(reason, receipt::WITNESS_UNAVAILABLE_REASON);
    }
}
