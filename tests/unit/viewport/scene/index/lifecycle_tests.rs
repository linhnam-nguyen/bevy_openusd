use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bevy::app::App;
use project_protocol::ProjectStageTarget;
use tempfile::tempdir;
use usd_bevy::{LiveStagePlugin, PrimEntities, UsdPlugin};
use usd_project::ProjectRoot;

use super::*;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::service::ProjectApplicationService;
use crate::viewport::rendering::scene::hierarchy::CurrentHierarchyProjection;
use crate::viewport::stage::{
    ReloadRequest, Spawned, StageInfo, StagePresentationContext,
    activate_stage_with_cache_context_for_generation, handle_usd_hot_reload, spawn_when_ready,
};

fn assert_project_names(app: &App, root_name: &str) {
    let index = app.world().resource::<SceneAnchorIndex>();
    let root = index
        .roots_read_model()
        .prims
        .into_iter()
        .find(|node| node.anchor.prim_path == "/SceneRoot")
        .expect("canonical Scene root is in the protocol read model");
    assert_eq!(root.display_name.as_deref(), Some(root_name));
    let visible_names = index
        .nodes
        .iter()
        .filter_map(|node| node.display_name.as_deref())
        .collect::<BTreeSet<_>>();
    for expected in [root_name, "Sc1", "Sc2", "Kitchen_set"] {
        assert!(
            visible_names.contains(expected),
            "semantic name {expected} is present in the protocol hierarchy"
        );
    }
    assert!(
        app.world()
            .resource::<CurrentHierarchyProjection>()
            .snapshot()
            .nodes
            .iter()
            .all(|node| !node.name.starts_with("Member_"))
    );
    assert!(
        index
            .roots_read_model()
            .prims
            .iter()
            .chain(index.nodes.iter())
            .all(|node| !node
                .display_name
                .as_deref()
                .is_some_and(|name| name.starts_with("Member_")))
    );
    let physical_member_anchors = index
        .by_anchor
        .keys()
        .filter(|anchor| anchor.prim_path.contains("/Member_"))
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        !physical_member_anchors.is_empty(),
        "physical Project member anchors remain indexed"
    );
    assert!(
        physical_member_anchors
            .iter()
            .all(|anchor| index.resolve(anchor).is_some()),
        "transparent semantic wrappers remain selectable by physical anchor"
    );
}

fn update_until_projected(app: &mut App, expected_root_name: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update();
        let index = app.world().resource::<SceneAnchorIndex>();
        let spawned = app.world().resource::<Spawned>().0;
        let root_projected = spawned
            && !index.by_anchor.is_empty()
            && index
                .roots_read_model()
                .prims
                .iter()
                .find(|node| node.anchor.prim_path == "/SceneRoot")
                .is_some_and(|root| root.display_name.as_deref() == Some(expected_root_name));
        let visible_names = index
            .nodes
            .iter()
            .filter_map(|node| node.display_name.as_deref())
            .collect::<BTreeSet<_>>();
        let semantic_names_projected = [expected_root_name, "Sc1", "Sc2", "Kitchen_set"]
            .iter()
            .all(|expected| visible_names.contains(expected));
        if root_projected && semantic_names_projected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for protocol Scene root {expected_root_name:?} and semantic names; read model: {:?}",
            index.roots_read_model()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn project_and_direct_scene_activation_keep_root_authority_through_refresh() {
    let directory = tempdir().expect("temporary Project directory");
    let projects = directory.path().join("projects");
    std::fs::create_dir(&projects).expect("Project parent directory");
    let mut service = ProjectApplicationService::open(directory.path().join("workspace.json"))
        .expect("Project service opens");
    let project = service
        .create_project(&projects, "Pro3")
        .expect("Project creates");
    let root_scene_id = match project.root {
        ProjectRoot::Scene(scene_id) => scene_id,
        _ => panic!("new Project has a protected Scene root"),
    };
    let sc1 = service
        .create_scene(
            project.id,
            project_protocol::ProjectWriteTarget::Scene(root_scene_id),
            "Sc1",
        )
        .expect("Sc1 creates");
    let _sc2 = service
        .create_scene(
            project.id,
            project_protocol::ProjectWriteTarget::Scene(root_scene_id),
            "Sc2",
        )
        .expect("Sc2 creates");
    service
        .create_scene(
            project.id,
            project_protocol::ProjectWriteTarget::Scene(sc1.scene_id),
            "Kitchen_set",
        )
        .expect("Kitchen_set creates");

    let project_root = projects.join("Pro3");
    let mut manifest = ManifestStore::read_validated(&project_root)
        .expect("canonical manifest reads")
        .raw()
        .clone();
    manifest
        .scenes
        .iter_mut()
        .find(|scene| scene.id == root_scene_id)
        .expect("protected root is registered")
        .display_name = "Sc3".to_owned();
    ManifestStore::write_manifest_atomic(&project_root, &manifest).expect("manifest updates");
    let root_path = crate::project::scene::authoring::scene_path(&project_root, root_scene_id);
    crate::project::scene::authoring::update_display_name_atomic(&root_path, "/SceneRoot", "Sc3")
        .expect("authored root label updates");

    let project_target = service
        .resolve_stage_activation(
            project.id,
            ProjectStageTarget::ProjectRoot(ProjectRoot::Scene(root_scene_id)),
        )
        .expect("Project root resolves")
        .expect("Project root has a Stage");
    let direct_target = service
        .resolve_stage_activation(project.id, ProjectStageTarget::Scene(root_scene_id))
        .expect("direct Scene resolves")
        .expect("direct Scene has a Stage");
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<CurrentHierarchyProjection>()
        .init_resource::<PrimEntities>()
        .init_resource::<Spawned>()
        .init_resource::<StageInfo>()
        .add_systems(
            bevy::app::Update,
            (spawn_when_ready, refresh_scene_anchor_index)
                .chain()
                .after(usd_bevy::LiveStageSet::Reconcile),
        );
    register_scene_index_observers(&mut app);
    app.world_mut()
        .insert_resource(ReloadRequest { requested: false });
    activate_stage_with_cache_context_for_generation(
        app.world_mut(),
        project_target.path.clone(),
        None,
        1,
        crate::document::stage_project::stage_presentation_context_from_project(
            project_target.presentation,
        ),
    )
    .expect("Project root activation opens the canonical Stage");
    let index = app.world().resource::<SceneAnchorIndex>();
    assert!(index.canonical_hierarchy_stamp.is_some());
    assert!(index.canonical_hierarchy_needs_reconciliation);
    update_until_projected(&mut app, "Pro3");
    assert_project_names(&app, "Pro3");
    assert!(
        !app.world()
            .resource::<SceneAnchorIndex>()
            .canonical_hierarchy_needs_reconciliation
    );

    app.world_mut()
        .resource_mut::<crate::viewport::stage::StagePresentationContext>()
        .root_name = Some("Updated title".to_owned());
    app.update();
    assert_project_names(&app, "Updated title");

    activate_stage_with_cache_context_for_generation(
        app.world_mut(),
        direct_target.path.clone(),
        None,
        2,
        crate::document::stage_project::stage_presentation_context_from_project(
            direct_target.presentation.clone(),
        ),
    )
    .expect("direct Scene activation opens the canonical Stage");
    update_until_projected(&mut app, "Sc3");
    assert_project_names(&app, "Sc3");

    app.world_mut().resource_mut::<ReloadRequest>().requested = true;
    handle_usd_hot_reload(app.world_mut());
    update_until_projected(&mut app, "Sc3");
    assert_project_names(&app, "Sc3");

    let project_context = service
        .resolve_stage_activation(
            project.id,
            ProjectStageTarget::ProjectRoot(ProjectRoot::Scene(root_scene_id)),
        )
        .expect("Project root resolves after refresh")
        .expect("Project root remains available");
    activate_stage_with_cache_context_for_generation(
        app.world_mut(),
        project_context.path,
        None,
        3,
        crate::document::stage_project::stage_presentation_context_from_project(
            project_context.presentation,
        ),
    )
    .expect("Project root activation remains available after Refresh");
    update_until_projected(&mut app, "Pro3");
    assert_project_names(&app, "Pro3");

    app.world_mut().resource_mut::<ReloadRequest>().requested = true;
    handle_usd_hot_reload(app.world_mut());
    update_until_projected(&mut app, "Pro3");
    assert_project_names(&app, "Pro3");

    let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
    usd_bevy::authoring::define_prim(&live.stage, "/SceneRoot/AddedAfterActivation", "Xform")
        .expect("canonical edit adds a prim after hierarchy publication");
    app.update();
    assert!(
        app.world()
            .resource::<SceneAnchorIndex>()
            .contains_logical_anchor(&viewport_protocol::SceneAnchor::active_session(
                "/SceneRoot/AddedAfterActivation"
            ))
    );
}

#[test]
fn pure_transform_batch_advances_canonical_hierarchy_stamp_without_rebuilding_and_non_transform_rebuilds()
 {
    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
)
def Xform "World" {
    def Xform "Node" {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#;
    let stage = usd_bevy::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("open stage");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        usd_bevy::UsdPlugin,
        usd_bevy::LiveStagePlugin,
    ))
    .init_resource::<Assets<Mesh>>()
    .init_resource::<Assets<StandardMaterial>>()
    .init_resource::<SceneAnchorIndex>()
    .init_resource::<CurrentHierarchyProjection>()
    .init_resource::<crate::viewport::stage::Spawned>()
    .insert_resource(crate::viewport::stage::StageInfo {
        activation_generation: 1,
        ..Default::default()
    })
    .add_systems(
        Update,
        refresh_scene_anchor_index.after(usd_bevy::LiveStageSet::Drain),
    );
    app.world_mut()
        .resource_mut::<crate::viewport::stage::Spawned>()
        .0 = true;
    app.world_mut()
        .insert_non_send(usd_bevy::LiveStage::new(stage));

    app.update();
    assert!(
        app.world()
            .resource::<SceneAnchorIndex>()
            .canonical_hierarchy_stamp
            .is_some()
    );
    assert!(
        !app.world()
            .resource::<SceneAnchorIndex>()
            .canonical_hierarchy_needs_reconciliation
    );

    // Pure transform edit advances the canonical stamp without marking
    // reconciliation dirty or rebuilding logical records.
    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(3.0, 4.0, 5.0)).to_cols_array(),
    );
    {
        let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/Node", &moved)
            .expect("author pure transform");
    }
    app.update();
    {
        let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
        let index = app.world().resource::<SceneAnchorIndex>();
        assert!(
            index.canonical_spatial_membership_current(live),
            "pure transform batch must advance canonical hierarchy stamp to current live revision"
        );
        assert!(
            !index.canonical_hierarchy_needs_reconciliation,
            "pure transform fast advance must not trigger full hierarchy reinstall"
        );
    }

    // Non-transform edit (adding a prim) must bypass fast advance and rebuild logical hierarchy.
    {
        let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
        usd_bevy::authoring::define_prim(&live.stage, "/World/Added", "Xform")
            .expect("define new prim");
    }
    app.update();
    assert!(
        app.world()
            .resource::<SceneAnchorIndex>()
            .contains_logical_anchor(&viewport_protocol::SceneAnchor::active_session(
                "/World/Added"
            )),
        "structural prim addition must rebuild logical hierarchy"
    );
}
