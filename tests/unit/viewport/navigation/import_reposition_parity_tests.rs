//! Real-seam Bevy ECS parity tests for imported-model repositioning across
//! `LiveStage` + `VisualStage`, Bevy `Transform`/`GlobalTransform`, world
//! bounds (`SceneExtent`), picking (`MeshRayCast`), solid section caps
//! (`CapCandidates` + `pick_section_caps_matching`), BIM read models,
//! `DerivedSemanticIndex`, rapid back-to-back history cycles, interleaved BIM
//! & section edits, explicit fallback paths, and Save -> Reopen persistence.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use bevy::asset::AssetPlugin;
use bevy::camera::visibility::VisibilityPlugin;
use bevy::mesh::skinning::SkinnedMeshInverseBindposes;
use bevy::pbr::StandardMaterial;
use bevy::picking::mesh_picking::ray_cast::{MeshRayCast, MeshRayCastSettings, RayCastVisibility};
use bevy::prelude::*;
use bevy::transform::{TransformPlugin, TransformSystems};
use openusd::usd::Stage;
use openusd::vt::Value;
use tempfile::tempdir;
use usd_bevy::live::current_transform_matrix;
use usd_bevy::{
    LiveStage, LiveStagePlugin, LiveStageSet, PathStore, PrimEntities, ProgressiveProjectionState,
    ProjectionBudget, ProjectionReadiness,
};
use usd_project::{
    ModelId, SceneId, SceneMember, SceneMemberId, SceneMemberTarget, ScenePlacementTransform,
};
use viewport_protocol::viewport::interaction::CropBoxPose;
use viewport_protocol::{
    BimFieldKey, ClassificationLevel, ClassificationRecipe, SceneAnchor, ViewportCommand,
    ViewportCommandEnvelope, ViewportEvent,
};

use super::super::ImportRepositionState;
use crate::api::{
    ViewerSettingsState, ViewportBridgePlugin, ViewportCommandInbox, ViewportEventOutbox,
};
use crate::bim::{BimClassificationFieldCatalogueState, BimReadService};
use crate::project::scene::authoring::{author_scene_atomic_with_members, scene_member_path};
use crate::project::scene::members::placement::read_root_layer_original_placement;
use crate::semantic::viewport::{SemanticDiffState, SemanticSyncState, SemanticWorkingStore};
use crate::viewport::navigation::input::ViewportNavigationInput;
use crate::viewport::navigation::interaction::InteractionState;
use crate::viewport::navigation::section_box::SectionBoxState;
use crate::viewport::navigation::section_box::clipping::caps::{
    CapCandidates, SectionCapsPlugin, pick_section_caps_matching,
};
use crate::viewport::navigation::section_box::clipping::{
    SectionClipDiagnostics, SectionClipMaterial, SectionClipProjectionState,
    register_surface_observers, sync_section_box_clipping,
};
use crate::viewport::navigation::section_box::crop::ViewportCrop;
use crate::viewport::navigation::selection::HoveredTarget;
use crate::viewport::rendering::scene::extent::{
    SceneExtent, SceneFramingGeometry, compute_extent,
};
use crate::viewport::rendering::scene::visualization::DisplayToggles;
use crate::viewport::rendering::scene::{
    CurrentHierarchyProjection, SceneAnchorIndex, SelectedPrim,
};
use crate::viewport::stage::{Spawned, StageHandle, StageInfo};

fn build_solid_bim_composed_scene() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    SceneMember,
    SceneMember,
) {
    let dir = tempdir().expect("tempdir");
    let scene_id = SceneId::new_v4();
    let model_id = ModelId::new_v4();
    let wrapper = crate::project::models::wrapper::model_wrapper_path(dir.path(), model_id);
    fs::create_dir_all(wrapper.parent().expect("wrapper parent")).expect("create wrapper dir");
    fs::write(
        &wrapper,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
    metersPerUnit = 1.0
    upAxis = "Y"
)
def Xform "ModelRoot" (
    customData = {{
        string "usdhub:modelId" = "{model_id}"
    }}
)
{{
    def Xform "Pump" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "MEC-100"
                string name = "Booster Pump"
            }}
        }}
    )
    {{
        custom string BIM:Instance:Category = "Mechanical Equipment"
        custom string BIM:Instance:ElementId = "MEC-100"
        custom string BIM:Instance:Comment = "initial"
        custom string BIM:Type:Id = "TYPE-MEC-1"
        custom string BIM:Type:Name = "Booster Type"
        def Mesh "Body"
        {{
            point3f[] points = [(-1, -1, -1), (1, -1, -1), (1, 1, -1), (-1, 1, -1), (-1, -1, 1), (1, -1, 1), (1, 1, 1), (-1, 1, 1)]
            int[] faceVertexCounts = [3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3]
            int[] faceVertexIndices = [0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 1, 2, 6, 1, 6, 5, 2, 3, 7, 2, 7, 6, 3, 0, 4, 3, 4, 7]
            uniform token subdivisionScheme = "none"
            color3f[] primvars:displayColor = [(0.5, 0.65, 0.85)]
        }}
    }}
}}
"#
        ),
    )
    .expect("write watertight BIM model wrapper");

    let member_a = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Model(model_id),
        name: Some("MEC_Authored".to_owned()),
        transform: ScenePlacementTransform::from_translation([10.0, 0.0, 0.0]),
    };
    let member_b = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Model(model_id),
        name: Some("MEC_Unauthored".to_owned()),
        transform: ScenePlacementTransform::identity(),
    };

    let scene_path = author_scene_atomic_with_members(
        dir.path(),
        scene_id,
        &[member_a.clone(), member_b.clone()],
    )
    .expect("author composed scene");

    // Strip authored xformOp:transform / xformOpOrder from Member_B on disk so
    // it exercises the unauthored -> Apply -> Undo (clear_transform) path.
    {
        let stage =
            Stage::open(scene_path.to_string_lossy().as_ref()).expect("open authored scene");
        let path_b = openusd::sdf::path(&scene_member_path(member_b.id)).expect("member_b path");
        let _ = stage.remove_property(path_b.append_property("xformOp:transform").unwrap());
        let _ = stage.remove_property(path_b.append_property("xformOpOrder").unwrap());
        let exported = stage
            .root_layer()
            .export_to_string()
            .expect("export stripped root");
        fs::write(&scene_path, exported).expect("write stripped scene");
    }

    (dir, scene_path, wrapper, member_a, member_b)
}

fn default_crop_pose(cut_z: f32) -> CropBoxPose {
    // Keeps z in [cut_z - 10, cut_z], slicing right through cubes at z in [-1, 1].
    CropBoxPose {
        center: [10.0, 0.0, cut_z - 5.0],
        half_extents: [50.0, 50.0, 5.0],
        rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
    }
}

fn build_full_parity_app(scene_path: &Path, crop_pose: CropBoxPose) -> App {
    let mut app = App::new();
    let mut crop = ViewportCrop::default();
    crop.restore(1, crop_pose).expect("valid crop pose");

    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        TransformPlugin,
        VisibilityPlugin,
        LiveStagePlugin,
        ViewportBridgePlugin,
        SectionCapsPlugin,
    ))
    .init_asset::<StandardMaterial>()
    .init_asset::<SectionClipMaterial>()
    .init_asset::<Mesh>()
    .init_asset::<Image>()
    .init_asset::<SkinnedMeshInverseBindposes>()
    .insert_resource(ProjectionBudget {
        max_work_items: None,
        max_duration: None,
    })
    .init_resource::<InteractionState>()
    .init_resource::<ImportRepositionState>()
    .init_resource::<SectionBoxState>()
    .init_resource::<SectionClipProjectionState>()
    .init_resource::<SectionClipDiagnostics>()
    .insert_resource(crop)
    .init_resource::<HoveredTarget>()
    .init_resource::<ViewerSettingsState>()
    .init_resource::<DisplayToggles>()
    .init_resource::<ViewportNavigationInput>()
    .init_resource::<SceneExtent>()
    .init_resource::<SceneFramingGeometry>()
    .init_resource::<SemanticWorkingStore>()
    .insert_resource(SemanticSyncState::with_config(
        usd_semantic::SemanticConfig::for_nvidia_revit_connector(),
    ))
    .init_resource::<SemanticDiffState>()
    .init_resource::<BimClassificationFieldCatalogueState>()
    .init_resource::<crate::viewport::stage::ReloadRequest>()
    .init_resource::<crate::viewport::stage::LoaderTuning>()
    .init_resource::<StageInfo>()
    .init_resource::<Spawned>()
    .init_resource::<SelectedPrim>()
    .init_resource::<crate::viewport::navigation::camera::CameraMount>()
    .init_resource::<crate::viewport::navigation::camera::CameraOrientationState>()
    .init_resource::<crate::viewport::navigation::camera::FlyTo>()
    .init_resource::<crate::animation::UsdStageTime>()
    .init_resource::<crate::physics::PhysicsActive>()
    .init_resource::<crate::viewport::rendering::sampling::SamplingCoordinatorState>()
    .init_resource::<crate::viewport::rendering::sampling::DlssCapability>()
    .init_resource::<crate::viewport::rendering::sampling::DlssCameraActivation>()
    .add_systems(
        Update,
        sync_section_box_clipping.after(LiveStageSet::Reconcile),
    )
    .add_systems(
        PostUpdate,
        compute_extent.after(TransformSystems::Propagate),
    );
    register_surface_observers(&mut app);

    // Active camera looking toward -Z so the front z = cut_z cap face is front-facing.
    let cam_transform =
        Transform::from_xyz(10.0, 0.0, 25.0).looking_at(Vec3::new(10.0, 0.0, 0.0), Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        Camera::default(),
        Msaa::Off,
        Projection::Perspective(PerspectiveProjection::default()),
        cam_transform,
        GlobalTransform::from(cam_transform),
    ));

    let live = LiveStage::open_document(scene_path).expect("open file-backed LiveStage");
    let logical =
        crate::cache::scene::hierarchy::build_logical_hierarchy_from_stage(&live.stage, None)
            .expect("build logical hierarchy");
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;
    app.world_mut().resource_mut::<StageInfo>().path = scene_path.to_string_lossy().into_owned();
    app.world_mut().insert_resource(StageHandle {
        path: scene_path.to_path_buf(),
        error: None,
    });
    app.world_mut().resource_mut::<Spawned>().0 = true;

    let projection = {
        let mut index = app.world_mut().resource_mut::<SceneAnchorIndex>();
        index.install_canonical_logical_hierarchy(logical, 1, &live, None)
    };
    *app.world_mut().resource_mut::<CurrentHierarchyProjection>() = projection;
    app.world_mut().insert_non_send(live);

    // Step until initial projection, async semantic sync, extent, clipping, and caps settle.
    let settle_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < settle_deadline {
        app.update();
        if app
            .world()
            .resource::<ProgressiveProjectionState>()
            .readiness()
            == ProjectionReadiness::Ready
            && app
                .world()
                .resource::<SemanticSyncState>()
                .snapshot()
                .is_some()
            && app
                .world()
                .resource::<SemanticSyncState>()
                .test_derived_index()
                .is_some()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // One extra frame ensures PostUpdate Transform propagation + clipping + caps have converged.
    app.update();
    app.update();
    let _ = drain_events(&mut app);
    app
}

fn push_cmd(app: &mut App, id: &str, command: ViewportCommand) {
    let env = ViewportCommandEnvelope::new(id, command);
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .push_trusted_local(env)
        .expect("push command");
}

fn drain_events(app: &mut App) -> Vec<ViewportEvent> {
    let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
    std::iter::from_fn(|| outbox.pop())
        .map(|env| env.event)
        .collect()
}

fn step_settle(app: &mut App) -> Vec<ViewportEvent> {
    // Frame 1: bridge executes command & mutates stage -> LiveStagePlugin drains & patches
    //          Transform -> PostUpdate propagates GlobalTransform, extent, caps, semantic sync.
    // Frame 2: sync_section_box_clipping updates clipped_entities on Changed<GlobalTransform> ->
    //          PostUpdate collect_caps refreshes CapCandidates with new world_from_local.
    app.update();
    let mut events = drain_events(app);
    app.update();
    events.extend(drain_events(app));
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    events
}

fn prim_entity(app: &App, prim_path: &str) -> Entity {
    let map = app.world().resource::<PrimEntities>();
    let paths = app.world().resource::<PathStore>();
    map.entity(paths, prim_path)
        .unwrap_or_else(|| panic!("expected projected entity for {prim_path}"))
}

fn raycast_mesh_hit(app: &mut App, origin: Vec3, direction: Dir3) -> Option<Entity> {
    #[derive(Resource, Default)]
    struct RayProbeResult(Option<Entity>);

    app.insert_resource(RayProbeResult::default());
    let ray = Ray3d::new(origin, direction);
    let mut system = IntoSystem::into_system(
        move |mut ray_cast: MeshRayCast, mut out: ResMut<RayProbeResult>| {
            let settings = MeshRayCastSettings::default()
                .with_visibility(RayCastVisibility::Any)
                .always_early_exit();
            out.0 = ray_cast
                .cast_ray(ray, &settings)
                .first()
                .map(|(entity, _)| *entity);
        },
    );
    system.initialize(app.world_mut());
    system
        .run((), app.world_mut())
        .expect("mesh raycast probe runs");
    system.apply_deferred(app.world_mut());
    app.world().resource::<RayProbeResult>().0
}

fn assert_derived_matches_full_extraction(app: &App, label: &str) {
    let state = app.world().resource::<SemanticSyncState>();
    let live_derived = state
        .test_derived_index()
        .unwrap_or_else(|| panic!("{label}: derived_index must be populated"));
    let live = app.world().non_send::<LiveStage>();
    let config = state.config();
    let matched_profile = state.test_matched_profile();
    let source_scope = live
        .opened_source_path()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        .and_then(|name| usd_model::SourceDocumentScope::try_new(format!("document:{name}")).ok())
        .unwrap_or_else(|| {
            usd_model::SourceDocumentScope::try_new(format!("session:{}", live.session_id()))
                .expect("valid scope")
        });
    let input = usd_semantic::DerivedExtractionInput {
        source_scope,
        source_proof_hash: live_derived.provenance.source_proof_hash,
        revision_id: live_derived.provenance.revision_id.clone(),
        is_dirty_working: live_derived.provenance.is_dirty_working,
        profile: matched_profile,
        prior_profile_hash: live_derived.prior_profile_hash,
        logical_root_dir: None,
        layer_source_scopes: crate::semantic::store::resolve_project_layer_source_scopes(
            &live.stage,
            None,
        ),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let fresh_full = usd_semantic::extract_derived_index(&live.stage, &input, &config)
        .expect("fresh full extract_derived_index");
    assert_eq!(
        live_derived, &fresh_full,
        "{label}: live derived semantic index must match fresh full extraction bit-for-bit"
    );
}

fn assert_bim_coherent(app: &App, pump_path: &str, expected_comment: &str, label: &str) {
    let state = app.world().resource::<SemanticSyncState>();
    let snapshot = state
        .snapshot()
        .unwrap_or_else(|| panic!("{label}: snapshot missing"));
    let bim_index = state
        .shared_bim_index()
        .unwrap_or_else(|| panic!("{label}: bim_index missing"));
    assert_eq!(
        bim_index.snapshot_id, snapshot.snapshot_id,
        "{label}: BimReadIndex snapshot_id must track current SemanticSnapshot"
    );
    let mut service = BimReadService::with_index(snapshot, bim_index);
    let entity = snapshot
        .entities
        .values()
        .find(|e| e.prim_path == pump_path)
        .unwrap_or_else(|| panic!("{label}: pump entity {pump_path} missing in snapshot"));
    let comment = entity
        .properties
        .iter()
        .find(|p| p.name == "BIM:Instance:Comment")
        .map(|p| &p.value);
    assert_eq!(
        comment,
        Some(&usd_model::CanonicalValue::Text(
            expected_comment.to_owned()
        )),
        "{label}: BIM:Instance:Comment must stay coherent"
    );

    let recipe = ClassificationRecipe {
        levels: vec![ClassificationLevel::new("category", BimFieldKey::Category)],
    };
    let classification = service
        .classification_snapshot(&recipe)
        .expect("BIM classification snapshot");
    assert!(
        classification
            .nodes
            .iter()
            .any(|node| node.name.contains("Mechanical Equipment")),
        "{label}: BIM classification must remain immediately queryable"
    );
}

fn assert_pose_bounds_picking_and_caps(
    app: &mut App,
    member_path: &str,
    mesh_path: &str,
    expected_x: f32,
    vacated_x: f32,
    cut_z: f32,
    label: &str,
) {
    let member_entity = prim_entity(app, member_path);
    let mesh_entity = prim_entity(app, mesh_path);
    let member_tr = app
        .world()
        .get::<Transform>(member_entity)
        .expect("Member Transform");
    assert!(
        (member_tr.translation.x - expected_x).abs() < 1e-3,
        "{label}: Member Bevy Transform.x={}, want {expected_x}",
        member_tr.translation.x
    );
    let mesh_global = app
        .world()
        .get::<GlobalTransform>(mesh_entity)
        .expect("Mesh GlobalTransform");
    assert!(
        (mesh_global.translation().x - expected_x).abs() < 1e-3,
        "{label}: descendant Mesh GlobalTransform.x={}, want {expected_x}",
        mesh_global.translation().x
    );

    // Bounds parity: SceneExtent must enclose [expected_x - 1, expected_x + 1].
    let extent = app.world().resource::<SceneExtent>();
    assert!(
        extent.count > 0,
        "{label}: SceneExtent must be valid after transform update"
    );
    assert!(
        extent.min.x <= expected_x - 0.99 && extent.max.x >= expected_x + 0.99,
        "{label}: SceneExtent x=[{}, {}] must enclose moved cube around x={expected_x}",
        extent.min.x,
        extent.max.x
    );

    // Picking parity: MeshRayCast hits at expected_x and misses vacated_x.
    let hit_moved = raycast_mesh_hit(app, Vec3::new(expected_x, 0.0, 5.0), Dir3::NEG_Z);
    assert_eq!(
        hit_moved,
        Some(mesh_entity),
        "{label}: MeshRayCast must hit moved mesh at x={expected_x}"
    );
    let hit_vacated = raycast_mesh_hit(app, Vec3::new(vacated_x, 0.0, 5.0), Dir3::NEG_Z);
    assert_ne!(
        hit_vacated,
        Some(mesh_entity),
        "{label}: MeshRayCast must NOT hit moved mesh at vacated x={vacated_x}"
    );

    // Section-cap parity: analytical solid cap ray hits at (expected_x, 0, cut_z)
    // and misses vacated_x.
    let caps = app.world().resource::<CapCandidates>();
    let cap_hit = pick_section_caps_matching(
        caps,
        Ray3d::new(Vec3::new(expected_x, 0.0, 5.0), Dir3::NEG_Z),
        |entity| entity == mesh_entity,
    )
    .unwrap_or_else(|| {
        panic!("{label}: solid section cap must be hittable at moved x={expected_x}, z={cut_z}")
    });
    assert!(
        (cap_hit.world_point.x - expected_x).abs() < 1e-2
            && (cap_hit.world_point.z - cut_z).abs() < 1e-2,
        "{label}: cap world_point={:?}, expected ({expected_x}, 0, {cut_z})",
        cap_hit.world_point
    );
    let cap_vacated = pick_section_caps_matching(
        caps,
        Ray3d::new(Vec3::new(vacated_x, 0.0, 5.0), Dir3::NEG_Z),
        |entity| entity == mesh_entity,
    );
    assert!(
        cap_vacated.is_none(),
        "{label}: stale section cap must NOT remain at vacated x={vacated_x}"
    );
}

#[test]
fn real_seam_apply_undo_redo_visual_stage_bounds_picking_caps_bim_and_derived_parity() {
    let (_dir, scene_path, _wrapper, member_a, member_b) = build_solid_bim_composed_scene();
    let path_a = scene_member_path(member_a.id);
    let path_b = scene_member_path(member_b.id);
    let mesh_a = format!("{path_a}/Pump/Body");
    let mesh_b = format!("{path_b}/Pump/Body");
    let pump_a = format!("{path_a}/Pump");
    let pump_b = format!("{path_b}/Pump");
    let anchor_a = SceneAnchor::active_session(&path_a);
    let anchor_b = SceneAnchor::active_session(&path_b);

    let mut app = build_full_parity_app(&scene_path, default_crop_pose(0.0));

    // Confirm initial state before any move: Member_A at x=10, Member_B unauthored at x=0.
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 10.0, 22.0, 0.0, "init-A");
    assert_pose_bounds_picking_and_caps(&mut app, &path_b, &mesh_b, 0.0, -8.0, 0.0, "init-B");
    assert_bim_coherent(&app, &pump_a, "initial", "init-A");
    assert_derived_matches_full_extraction(&app, "init");

    // --- Part 1: Member_A (previously authored xformOp:transform) ---
    push_cmd(
        &mut app,
        "a-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    push_cmd(
        &mut app,
        "a-move",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [12.0, 0.0, 0.0],
            rotation_z_deg: 0.0,
        },
    );
    push_cmd(&mut app, "a-apply", ViewportCommand::ApplyImportReposition);
    let apply_a_events = step_settle(&mut app);
    assert!(
        !apply_a_events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::BimClassificationFieldCatalogueChanged { .. }
        )),
        "pure transform Apply must reuse BimReadIndex without spurious catalogue broadcast"
    );
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 22.0, 10.0, 0.0, "apply-A");
    assert_bim_coherent(&app, &pump_a, "initial", "apply-A");
    assert_derived_matches_full_extraction(&app, "apply-A");

    // Undo Member_A -> restores exact x=10 across VisualStage, Bevy, bounds, picking, caps, BIM, derived.
    push_cmd(&mut app, "a-undo", ViewportCommand::UndoEditor);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 10.0, 22.0, 0.0, "undo-A");
    {
        let extent = app.world().resource::<SceneExtent>();
        assert!(
            (extent.max.x - 11.0).abs() < 0.05,
            "Undo must shrink SceneExtent.max.x back to ~11.0, got {}",
            extent.max.x
        );
    }
    assert_bim_coherent(&app, &pump_a, "initial", "undo-A");
    assert_derived_matches_full_extraction(&app, "undo-A");

    // Redo Member_A -> reapplies x=22 across every seam.
    push_cmd(&mut app, "a-redo", ViewportCommand::RedoEditor);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 22.0, 10.0, 0.0, "redo-A");
    assert_bim_coherent(&app, &pump_a, "initial", "redo-A");
    assert_derived_matches_full_extraction(&app, "redo-A");

    // --- Part 2: Member_B (previously UNAUTHORED xformOp:transform -> Undo calls clear_transform) ---
    {
        let live = app.world().non_send::<LiveStage>();
        assert!(
            current_transform_matrix(&live.stage, &path_b).is_none(),
            "Member_B must start with no authored xformOp:transform"
        );
    }
    push_cmd(
        &mut app,
        "b-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_b.clone(),
        },
    );
    push_cmd(
        &mut app,
        "b-move",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [-8.0, 0.0, 0.0],
            rotation_z_deg: 0.0,
        },
    );
    push_cmd(&mut app, "b-apply", ViewportCommand::ApplyImportReposition);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_b, &mesh_b, -8.0, 0.0, 0.0, "apply-B");
    assert_bim_coherent(&app, &pump_b, "initial", "apply-B");
    assert_derived_matches_full_extraction(&app, "apply-B");

    // Undo Member_B -> calls clear_transform (removes xformOp:transform & xformOpOrder) on both stages.
    push_cmd(&mut app, "b-undo", ViewportCommand::UndoEditor);
    let _ = step_settle(&mut app);
    {
        let live = app.world().non_send::<LiveStage>();
        assert!(
            current_transform_matrix(&live.stage, &path_b).is_none(),
            "Undo on unauthored Member_B must clear xformOp:transform cleanly"
        );
    }
    assert_pose_bounds_picking_and_caps(&mut app, &path_b, &mesh_b, 0.0, -8.0, 0.0, "undo-B");
    {
        let extent = app.world().resource::<SceneExtent>();
        assert!(
            (extent.min.x - (-1.0)).abs() < 0.05,
            "Undo on Member_B must restore SceneExtent.min.x back to ~-1.0, got {}",
            extent.min.x
        );
    }
    assert_bim_coherent(&app, &pump_b, "initial", "undo-B");
    assert_derived_matches_full_extraction(&app, "undo-B");

    // Redo Member_B -> reapplies x=-8 across every seam.
    push_cmd(&mut app, "b-redo", ViewportCommand::RedoEditor);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_b, &mesh_b, -8.0, 0.0, 0.0, "redo-B");
    assert_bim_coherent(&app, &pump_b, "initial", "redo-B");
    assert_derived_matches_full_extraction(&app, "redo-B");
}

#[test]
fn rapid_reposition_undo_redo_save_reopen_with_interleaved_bim_section_and_structural_fallback() {
    let (_dir, scene_path, _wrapper, member_a, member_b) = build_solid_bim_composed_scene();
    let path_a = scene_member_path(member_a.id);
    let mesh_a = format!("{path_a}/Pump/Body");
    let pump_a = format!("{path_a}/Pump");
    let anchor_a = SceneAnchor::active_session(&path_a);

    let mut app = build_full_parity_app(&scene_path, default_crop_pose(0.0));

    // Rapid Cycle 1: Apply (+6m -> x=16) -> Undo (x=10) -> Redo (x=16)
    push_cmd(
        &mut app,
        "c1-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    push_cmd(
        &mut app,
        "c1-move",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [6.0, 0.0, 0.0],
            rotation_z_deg: 0.0,
        },
    );
    push_cmd(&mut app, "c1-apply", ViewportCommand::ApplyImportReposition);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 16.0, 10.0, 0.0, "c1-apply");

    push_cmd(&mut app, "c1-undo", ViewportCommand::UndoEditor);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 10.0, 16.0, 0.0, "c1-undo");

    push_cmd(&mut app, "c1-redo", ViewportCommand::RedoEditor);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 16.0, 10.0, 0.0, "c1-redo");
    assert_derived_matches_full_extraction(&app, "c1-redo");

    // Interleaved BIM property edit on root layer between rapid transform cycles:
    // proves non-transform BIM edit bypasses reuse, rebuilds BimReadIndex, and updates DerivedSemanticIndex.
    {
        let live = app.world().non_send::<LiveStage>();
        usd_bevy::authoring::set_attribute(
            &live.stage,
            &pump_a,
            "BIM:Instance:Comment",
            "string",
            Value::String("interleaved-bim-edit".to_owned()),
        )
        .expect("author interleaved BIM comment");
    }
    let _ = step_settle(&mut app);
    assert_bim_coherent(&app, &pump_a, "interleaved-bim-edit", "interleaved-bim");
    assert_derived_matches_full_extraction(&app, "interleaved-bim");

    // Rapid Cycle 2: Apply (+4m more -> x=20) -> interleaved section cut shift -> Undo (x=16) -> Redo (x=20)
    push_cmd(
        &mut app,
        "c2-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    push_cmd(
        &mut app,
        "c2-move",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [4.0, 0.0, 0.0],
            rotation_z_deg: 0.0,
        },
    );
    push_cmd(&mut app, "c2-apply", ViewportCommand::ApplyImportReposition);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 20.0, 16.0, 0.0, "c2-apply");

    // Interleaved section-crop update: shift front cut plane z from 0.0 to -0.35.
    app.world_mut()
        .resource_mut::<ViewportCrop>()
        .restore(1, default_crop_pose(-0.35))
        .expect("update crop cut plane");
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(
        &mut app,
        &path_a,
        &mesh_a,
        20.0,
        16.0,
        -0.35,
        "c2-section-shift",
    );

    // Undo Cycle 2 -> x=16 while preserving BOTH interleaved BIM edit AND shifted section plane z=-0.35!
    push_cmd(&mut app, "c2-undo", ViewportCommand::UndoEditor);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 16.0, 20.0, -0.35, "c2-undo");
    assert_bim_coherent(&app, &pump_a, "interleaved-bim-edit", "c2-undo");
    assert_derived_matches_full_extraction(&app, "c2-undo");

    // Redo Cycle 2 -> x=20 while preserving BIM edit AND section plane z=-0.35!
    push_cmd(&mut app, "c2-redo", ViewportCommand::RedoEditor);
    let _ = step_settle(&mut app);
    assert_pose_bounds_picking_and_caps(&mut app, &path_a, &mesh_a, 20.0, 16.0, -0.35, "c2-redo");
    assert_bim_coherent(&app, &pump_a, "interleaved-bim-edit", "c2-redo");
    assert_derived_matches_full_extraction(&app, "c2-redo");

    // Explicit structural fallback proof: DefinePrim & RemovePrim bypass transform fast paths cleanly.
    {
        let live = app.world().non_send::<LiveStage>();
        live.stage
            .define_prim("/SceneRoot/StructuralProbe")
            .expect("define structural prim");
    }
    let _ = step_settle(&mut app);
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .expect("snapshot")
            .entities
            .values()
            .any(|e| e.prim_path == "/SceneRoot/StructuralProbe"),
        "DefinePrim must rebuild SemanticSnapshot with new prim"
    );
    assert_derived_matches_full_extraction(&app, "structural-define");
    {
        let live = app.world().non_send::<LiveStage>();
        live.stage
            .remove_prim("/SceneRoot/StructuralProbe")
            .expect("remove structural prim");
    }
    let _ = step_settle(&mut app);
    assert!(
        !app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .expect("snapshot")
            .entities
            .values()
            .any(|e| e.prim_path == "/SceneRoot/StructuralProbe"),
        "RemovePrim must drop deleted prim from SemanticSnapshot"
    );
    assert_derived_matches_full_extraction(&app, "structural-remove");

    // SaveStage -> Reopen fresh app from disk: zero lost transform, originalPlacement, BIM, or derived state!
    let final_xform_before_save = {
        let live = app.world().non_send::<LiveStage>();
        current_transform_matrix(&live.stage, &path_a)
            .expect("final Member_A transform before save")
    };
    push_cmd(&mut app, "save-final", ViewportCommand::SaveStage);
    let save_events = step_settle(&mut app);
    assert!(
        save_events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::EditorCommandCompleted { state, .. } if !state.is_dirty
        )),
        "SaveStage must succeed cleanly after rapid Apply/Undo/Redo cycles"
    );

    let mut reopened = build_full_parity_app(&scene_path, default_crop_pose(-0.35));
    {
        let live = reopened.world().non_send::<LiveStage>();
        let reopened_xform =
            current_transform_matrix(&live.stage, &path_a).expect("reopened Member_A transform");
        for (got, want) in reopened_xform
            .0
            .iter()
            .zip(final_xform_before_save.0.iter())
        {
            assert!(
                (got - want).abs() < 1e-12,
                "reopened exact f64 transform drifted: got {got}, want {want}"
            );
        }
        assert_eq!(
            read_root_layer_original_placement(&live.stage, &path_a)
                .expect("reopened originalPlacement"),
            Some(member_a.transform),
            "usdhub:originalPlacement must survive Save -> Reopen intact"
        );
    }
    assert_pose_bounds_picking_and_caps(
        &mut reopened,
        &path_a,
        &mesh_a,
        20.0,
        10.0,
        -0.35,
        "reopened",
    );
    assert_bim_coherent(&reopened, &pump_a, "interleaved-bim-edit", "reopened");
    assert_derived_matches_full_extraction(&reopened, "reopened");

    // Explicit dirty-sublayer fallback proof: editing the referenced model layer
    // bypasses both sealed-digest hashing and transform fast paths, updating
    // SemanticSnapshot and DerivedSemanticIndex bit-for-bit.
    let clean_proof_hash = reopened
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("reopened derived index")
        .provenance
        .source_proof_hash;
    {
        let live = reopened.world().non_send::<LiveStage>();
        let sub_id = live
            .stage
            .layer_identifiers()
            .into_iter()
            .find(|id| id.ends_with(".usda") && id != live.stage.root_layer().identifier())
            .expect("referenced wrapper sublayer loaded");
        live.stage
            .edit_layer(&sub_id, |edit| {
                let attr_path =
                    openusd::sdf::path("/ModelRoot/Pump.BIM:Instance:Comment").expect("attr path");
                edit.data_mut().set_field(
                    &attr_path,
                    openusd::sdf::FieldKey::Default.as_str(),
                    Value::String("sublayer-verified".to_owned()),
                );
                Ok(())
            })
            .expect("edit referenced sublayer attribute");
    }
    let _ = step_settle(&mut reopened);
    let dirty_proof_hash = reopened
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("dirty sublayer derived index")
        .provenance
        .source_proof_hash;
    assert_ne!(
        clean_proof_hash, dirty_proof_hash,
        "dirty sublayer edit must bypass clean sealed-digest cache and change source_proof_hash"
    );
    let pump_b = format!("{}/Pump", scene_member_path(member_b.id));
    assert_bim_coherent(&reopened, &pump_b, "sublayer-verified", "dirty-sublayer");
    assert_derived_matches_full_extraction(&reopened, "dirty-sublayer");
}

#[test]
fn undo_and_redo_sync_transform_and_global_transform_on_same_frame_without_double_transform() {
    use viewport_protocol::EditorOperation;

    let (_dir, scene_path, _wrapper, member_a, member_b) = build_solid_bim_composed_scene();
    let path_a = scene_member_path(member_a.id);
    let mesh_a = format!("{path_a}/Pump/Body");
    let path_b = scene_member_path(member_b.id);
    let mesh_b = format!("{path_b}/Pump/Body");

    let mut app = build_full_parity_app(&scene_path, default_crop_pose(0.0));

    let entity_a = prim_entity(&app, &path_a);
    let mesh_entity_a = prim_entity(&app, &mesh_a);
    let baseline_a_local = *app
        .world()
        .get::<Transform>(entity_a)
        .expect("baseline local transform on Member A");
    let baseline_a_global = *app
        .world()
        .get::<GlobalTransform>(entity_a)
        .expect("baseline global transform on Member A");
    let baseline_mesh_a_global = *app
        .world()
        .get::<GlobalTransform>(mesh_entity_a)
        .expect("baseline global transform on Member A mesh");

    // Case A (Some(matrix) restore): Move Member A, Apply, settle, then verify Frame N Undo/Redo.
    push_cmd(
        &mut app,
        "begin-a",
        ViewportCommand::BeginImportReposition {
            target: SceneAnchor::active_session(&path_a),
        },
    );
    push_cmd(
        &mut app,
        "xform-a",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [12.0, -5.0, 3.0],
            rotation_z_deg: 45.0,
        },
    );
    push_cmd(&mut app, "apply-a", ViewportCommand::ApplyImportReposition);
    let _ = step_settle(&mut app);

    let applied_a_local = *app
        .world()
        .get::<Transform>(entity_a)
        .expect("applied local transform on Member A");
    let applied_a_global = *app
        .world()
        .get::<GlobalTransform>(entity_a)
        .expect("applied global transform on Member A");
    let applied_mesh_a_global = *app
        .world()
        .get::<GlobalTransform>(mesh_entity_a)
        .expect("applied global transform on Member A mesh");
    assert!(
        (applied_a_local.translation - baseline_a_local.translation).length() > 1.0,
        "Apply must visibly displace Member A before Undo"
    );

    // Frame N: UndoEditor emits EditorCommandCompleted AND must update Transform + GlobalTransform synchronously.
    push_cmd(&mut app, "undo-a", ViewportCommand::UndoEditor);
    app.update();
    let undo_a_events = drain_events(&mut app);
    assert!(
        undo_a_events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::Undo,
                state,
                ..
            } if !state.can_undo && state.can_redo
        )),
        "Frame N must emit EditorCommandCompleted(Undo), got {undo_a_events:?}"
    );
    let undo_a_frame_n_local = *app
        .world()
        .get::<Transform>(entity_a)
        .expect("Frame N undone local transform on Member A");
    let undo_a_frame_n_global = *app
        .world()
        .get::<GlobalTransform>(entity_a)
        .expect("Frame N undone global transform on Member A");
    let undo_mesh_a_frame_n_global = *app
        .world()
        .get::<GlobalTransform>(mesh_entity_a)
        .expect("Frame N undone global transform on Member A mesh");
    assert!(
        (undo_a_frame_n_local.translation - baseline_a_local.translation).length() < 1e-4
            && undo_a_frame_n_local
                .rotation
                .angle_between(baseline_a_local.rotation)
                < 1e-3,
        "Frame N Undo must immediately restore Member A local Transform (got {:?}, expected {:?})",
        undo_a_frame_n_local,
        baseline_a_local
    );
    assert!(
        (undo_a_frame_n_global.translation() - baseline_a_global.translation()).length() < 1e-4,
        "Frame N Undo must immediately propagate Member A GlobalTransform (got {:?}, expected {:?})",
        undo_a_frame_n_global.translation(),
        baseline_a_global.translation()
    );
    assert!(
        (undo_mesh_a_frame_n_global.translation() - baseline_mesh_a_global.translation()).length()
            < 1e-4,
        "Frame N Undo must immediately propagate descendant mesh GlobalTransform (got {:?}, expected {:?})",
        undo_mesh_a_frame_n_global.translation(),
        baseline_mesh_a_global.translation()
    );

    // Frame N+1: LiveStageSet::Reconcile runs XformRoute::patch and must be 100% idempotent (zero double transform).
    app.update();
    let _ = drain_events(&mut app);
    let undo_a_frame_n1_local = *app
        .world()
        .get::<Transform>(entity_a)
        .expect("Frame N+1 undone local transform on Member A");
    let undo_a_frame_n1_global = *app
        .world()
        .get::<GlobalTransform>(entity_a)
        .expect("Frame N+1 undone global transform on Member A");
    let undo_mesh_a_frame_n1_global = *app
        .world()
        .get::<GlobalTransform>(mesh_entity_a)
        .expect("Frame N+1 undone global transform on Member A mesh");
    assert_eq!(
        undo_a_frame_n1_local, undo_a_frame_n_local,
        "Frame N+1 reconcile must be bit-for-bit idempotent on Member A local Transform"
    );
    assert_eq!(
        undo_a_frame_n1_global, undo_a_frame_n_global,
        "Frame N+1 reconcile must be bit-for-bit idempotent on Member A GlobalTransform"
    );
    assert_eq!(
        undo_mesh_a_frame_n1_global, undo_mesh_a_frame_n_global,
        "Frame N+1 reconcile must be bit-for-bit idempotent on descendant mesh GlobalTransform"
    );

    // Frame N: RedoEditor emits EditorCommandCompleted AND must update Transform + GlobalTransform synchronously.
    push_cmd(&mut app, "redo-a", ViewportCommand::RedoEditor);
    app.update();
    let redo_a_events = drain_events(&mut app);
    assert!(
        redo_a_events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::Redo,
                state,
                ..
            } if state.can_undo && !state.can_redo
        )),
        "Frame N must emit EditorCommandCompleted(Redo), got {redo_a_events:?}"
    );
    let redo_a_frame_n_local = *app
        .world()
        .get::<Transform>(entity_a)
        .expect("Frame N redone local transform on Member A");
    let redo_a_frame_n_global = *app
        .world()
        .get::<GlobalTransform>(entity_a)
        .expect("Frame N redone global transform on Member A");
    let redo_mesh_a_frame_n_global = *app
        .world()
        .get::<GlobalTransform>(mesh_entity_a)
        .expect("Frame N redone global transform on Member A mesh");
    assert!(
        (redo_a_frame_n_local.translation - applied_a_local.translation).length() < 1e-4
            && redo_a_frame_n_local
                .rotation
                .angle_between(applied_a_local.rotation)
                < 1e-3,
        "Frame N Redo must immediately restore applied Member A local Transform (got {:?}, expected {:?})",
        redo_a_frame_n_local,
        applied_a_local
    );
    assert!(
        (redo_a_frame_n_global.translation() - applied_a_global.translation()).length() < 1e-4,
        "Frame N Redo must immediately propagate applied Member A GlobalTransform"
    );
    assert!(
        (redo_mesh_a_frame_n_global.translation() - applied_mesh_a_global.translation()).length()
            < 1e-4,
        "Frame N Redo must immediately propagate applied descendant mesh GlobalTransform"
    );

    // Frame N+1: Reconcile after Redo must remain bit-for-bit identical.
    app.update();
    let _ = drain_events(&mut app);
    assert_eq!(
        *app.world().get::<Transform>(entity_a).unwrap(),
        redo_a_frame_n_local,
        "Frame N+1 reconcile after Redo must be bit-for-bit idempotent on local Transform"
    );
    assert_eq!(
        *app.world().get::<GlobalTransform>(entity_a).unwrap(),
        redo_a_frame_n_global,
        "Frame N+1 reconcile after Redo must be bit-for-bit idempotent on GlobalTransform"
    );
    assert_eq!(
        *app.world().get::<GlobalTransform>(mesh_entity_a).unwrap(),
        redo_mesh_a_frame_n_global,
        "Frame N+1 reconcile after Redo must be bit-for-bit idempotent on descendant mesh GlobalTransform"
    );

    // Case B (None / cleared-transform restore): Clear Member B's initial xformOpOrder so
    // TransformHistory records `before: None`, move Member B, Apply, and verify Frame N Undo/Redo.
    {
        let live = app.world().non_send::<LiveStage>();
        let prim = openusd::sdf::path(&path_b).expect("member B path");
        let _ = live
            .stage
            .remove_property(prim.append_property("xformOp:transform").unwrap());
        let _ = live
            .stage
            .remove_property(prim.append_property("xformOpOrder").unwrap());
    }
    let _ = step_settle(&mut app);

    let entity_b = prim_entity(&app, &path_b);
    let mesh_entity_b = prim_entity(&app, &mesh_b);
    let unauthored_b_local = *app
        .world()
        .get::<Transform>(entity_b)
        .expect("unauthored local transform on Member B");
    let unauthored_b_global = *app
        .world()
        .get::<GlobalTransform>(entity_b)
        .expect("unauthored global transform on Member B");
    let unauthored_mesh_b_global = *app
        .world()
        .get::<GlobalTransform>(mesh_entity_b)
        .expect("unauthored global transform on Member B mesh");
    assert_eq!(
        unauthored_b_local,
        Transform::IDENTITY,
        "cleared Member B must start at Transform::IDENTITY"
    );
    {
        let live = app.world().non_send::<LiveStage>();
        assert!(
            current_transform_matrix(&live.stage, &path_b).is_none(),
            "Member B must start with unauthored xformOpOrder so Undo exercises clear_transform"
        );
    }

    push_cmd(
        &mut app,
        "begin-b",
        ViewportCommand::BeginImportReposition {
            target: SceneAnchor::active_session(&path_b),
        },
    );
    push_cmd(
        &mut app,
        "xform-b",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [6.0, -4.0, 2.0],
            rotation_z_deg: 30.0,
        },
    );
    push_cmd(&mut app, "apply-b", ViewportCommand::ApplyImportReposition);
    let _ = step_settle(&mut app);

    let applied_b_local = *app
        .world()
        .get::<Transform>(entity_b)
        .expect("applied local transform on Member B");
    let applied_b_global = *app
        .world()
        .get::<GlobalTransform>(entity_b)
        .expect("applied global transform on Member B");
    let applied_mesh_b_global = *app
        .world()
        .get::<GlobalTransform>(mesh_entity_b)
        .expect("applied global transform on Member B mesh");
    assert!(
        applied_b_local.translation.length() > 1.0,
        "Apply must visibly move Member B before cleared-transform Undo"
    );

    // Frame N: Undo clears transform back to Transform::IDENTITY immediately.
    push_cmd(&mut app, "undo-b", ViewportCommand::UndoEditor);
    app.update();
    let undo_b_events = drain_events(&mut app);
    assert!(
        undo_b_events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::Undo,
                ..
            }
        )),
        "Frame N must emit EditorCommandCompleted(Undo) for Member B"
    );
    let undo_b_frame_n_local = *app.world().get::<Transform>(entity_b).unwrap();
    let undo_b_frame_n_global = *app.world().get::<GlobalTransform>(entity_b).unwrap();
    let undo_mesh_b_frame_n_global = *app.world().get::<GlobalTransform>(mesh_entity_b).unwrap();
    assert_eq!(
        undo_b_frame_n_local, unauthored_b_local,
        "Frame N cleared-transform Undo must immediately restore Transform::IDENTITY"
    );
    assert!(
        (undo_b_frame_n_global.translation() - unauthored_b_global.translation()).length() < 1e-4,
        "Frame N cleared-transform Undo must immediately propagate Member B GlobalTransform"
    );
    assert!(
        (undo_mesh_b_frame_n_global.translation() - unauthored_mesh_b_global.translation())
            .length()
            < 1e-4,
        "Frame N cleared-transform Undo must immediately propagate Member B mesh GlobalTransform"
    );

    // Frame N+1: Reconcile must be bit-for-bit idempotent.
    app.update();
    let _ = drain_events(&mut app);
    assert_eq!(
        *app.world().get::<Transform>(entity_b).unwrap(),
        undo_b_frame_n_local
    );
    assert_eq!(
        *app.world().get::<GlobalTransform>(entity_b).unwrap(),
        undo_b_frame_n_global
    );
    assert_eq!(
        *app.world().get::<GlobalTransform>(mesh_entity_b).unwrap(),
        undo_mesh_b_frame_n_global
    );

    // Frame N: Redo restores Member B transform synchronously.
    push_cmd(&mut app, "redo-b", ViewportCommand::RedoEditor);
    app.update();
    let redo_b_events = drain_events(&mut app);
    assert!(
        redo_b_events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::Redo,
                ..
            }
        )),
        "Frame N must emit EditorCommandCompleted(Redo) for Member B"
    );
    let redo_b_frame_n_local = *app.world().get::<Transform>(entity_b).unwrap();
    let redo_b_frame_n_global = *app.world().get::<GlobalTransform>(entity_b).unwrap();
    let redo_mesh_b_frame_n_global = *app.world().get::<GlobalTransform>(mesh_entity_b).unwrap();
    assert!(
        (redo_b_frame_n_local.translation - applied_b_local.translation).length() < 1e-4
            && redo_b_frame_n_local
                .rotation
                .angle_between(applied_b_local.rotation)
                < 1e-3,
        "Frame N Redo after cleared-transform Undo must restore applied local Transform"
    );
    assert!((redo_b_frame_n_global.translation() - applied_b_global.translation()).length() < 1e-4);
    assert!(
        (redo_mesh_b_frame_n_global.translation() - applied_mesh_b_global.translation()).length()
            < 1e-4
    );

    app.update();
    let _ = drain_events(&mut app);
    assert_eq!(
        *app.world().get::<Transform>(entity_b).unwrap(),
        redo_b_frame_n_local
    );
    assert_eq!(
        *app.world().get::<GlobalTransform>(entity_b).unwrap(),
        redo_b_frame_n_global
    );
    assert_eq!(
        *app.world().get::<GlobalTransform>(mesh_entity_b).unwrap(),
        redo_mesh_b_frame_n_global
    );
}
