//! Integration and unit tests for read-only historical geometry acquisition,
//! viewport comparison overlays, crop-box clipping, exact ghost picking,
//! packed instancing compatibility, failure honesty, and lifecycle cleanup.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use bevy::asset::{AssetApp, AssetPlugin, Assets};
use bevy::camera::RenderTargetInfo;
use bevy::camera::primitives::Aabb;
use bevy::mesh::{Mesh, Mesh3d};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use project_protocol::{
    PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION, RevisionComparisonRequest, RevisionComparisonTarget,
};
use tempfile::tempdir;
use usd_bevy::UsdPrimRef;
use usd_bevy::route::gpu_instancing::UsdGpuInstancing;
use usd_bevy::route::material::ProjectedSourceMaterial;
use usd_model::comparison::{
    ChangeCategory, ChangeCategorySet, ChangePresence, ComparisonIdentity, ComparisonRecipe,
    ComparisonSummary, EngineeringEntityChange, GenericTechnicalChange, ImpactCause,
    ImpactCauseKind, ImpactedOccurrence, SemanticComparisonResult, TemporalQualifier,
    UncertainImpactReason, UncertainImpactRecord,
};
use usd_model::hash::HashDigest;
use usd_model::identity::{EngineeringEntityKey, EngineeringRole, SourceDocumentScope};
use usd_model::index::{OccurrenceEngineeringBinding, PhysicalOccurrenceKey};
use usd_project::{ProjectId, ProjectRoot};
use viewport_protocol::{
    ComparisonLegendRole, ComparisonPresentationFilter, ComparisonPresentationIntent,
    ComparisonPresentationMode, ComparisonSide, HistoricalGeometryAvailabilityStatus,
    PointerButtons, SceneAnchor, ViewportCommand, ViewportCommandEnvelope, ViewportEvent,
};

use super::acquisition::ComparisonAcquisitionResult;
use super::filter::build_comparison_overlay_plan;
use super::*;
use crate::api::{
    ViewportBridgePlugin, ViewportCommandInbox, ViewportEventOutbox, product_stage_lifecycle_hooks,
};
use crate::document::stages::recovery::RecoverySettings;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::service::ProjectApplicationService;
use crate::project::storage::ProjectStorageLayout;
use crate::viewport::navigation::camera::{
    ArcballCamera, CameraMount, CameraOrientationState, FlyTo,
};
use crate::viewport::navigation::input::ViewportNavigationInput;
use crate::viewport::navigation::section_box::crop::ViewportCrop;
use crate::viewport::navigation::section_box::{
    OverlayClipCandidate, SectionBoxState, SectionClipDiagnostics, SectionClipMaterial,
    SectionClipProjectionState, sync_section_box_clipping,
};
use crate::viewport::navigation::selection::{
    ClickedOverlayPick, HoverPickStats, HoveredOverlayPick, HoveredTarget, OverlayPickTarget,
    PointClick, SelectedPrim, SelectedTargets, color_from_rgb8, init_selection_color_material,
    register_selection_projection_observers, select_point_click,
    sync_selected_renderable_projection, sync_selection_color_overrides, update_hover_target,
};
use crate::viewport::presentation::{
    DisplayToggles, PresentationOverlaySet, PresentationVisualCompatibility,
    ProductMaterialOverride, ViewerSettingsState,
};
use crate::viewport::rendering::sampling::{
    DlssCameraActivation, DlssCapability, SamplingCoordinatorState,
};
use crate::viewport::rendering::scene::{
    SceneAnchorIndex, SolariCapability, register_scene_index_observers,
};
use crate::viewport::stage::{LoaderTuning, ReloadRequest, Spawned, StageHandle, StageInfo};

const UNIT_BOX_POINTS: &str = "[(-0.5, -0.5, -0.5), (0.5, -0.5, -0.5), (0.5, 0.5, -0.5), (-0.5, 0.5, -0.5), (-0.5, -0.5, 0.5), (0.5, -0.5, 0.5), (0.5, 0.5, 0.5), (-0.5, 0.5, 0.5)]";
const UNIT_BOX_COUNTS: &str = "[4, 4, 4, 4, 4, 4]";
const UNIT_BOX_INDICES: &str =
    "[0, 1, 2, 3, 4, 7, 6, 5, 0, 4, 5, 1, 1, 5, 6, 2, 2, 6, 7, 3, 3, 7, 4, 0]";

struct ComparisonFixtureProject {
    _dir: tempfile::TempDir,
    project_root: PathBuf,
    scene_path: PathBuf,
    baseline_commit: String,
    target_commit: String,
    comparison_identity_key: String,
}

fn git_commit_all(project_root: &Path, message: &str, epoch_secs: i64) -> String {
    let run = |args: &[&str], env_pairs: &[(&str, &str)]| -> String {
        let mut cmd = Command::new("git");
        cmd.current_dir(project_root)
            .args([
                "-c",
                "user.name=Test Engineer",
                "-c",
                "user.email=test@example.com",
            ])
            .args(args);
        for (key, value) in env_pairs {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("spawn git command");
        assert!(
            output.status.success(),
            "git {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    run(&["add", "-A"], &[]);
    let timestamp = format!("{epoch_secs} +0000");
    run(
        &["commit", "-m", message],
        &[
            ("GIT_AUTHOR_DATE", &timestamp),
            ("GIT_COMMITTER_DATE", &timestamp),
        ],
    );
    run(&["rev-parse", "HEAD"], &[])
}

fn build_real_git_comparison_project() -> ComparisonFixtureProject {
    let dir = tempdir().expect("create temp workspace");
    let parent = dir.path().join("projects");
    fs::create_dir(&parent).expect("create projects directory");
    let registry_path = dir.path().join("workspace.json");
    let mut service = ProjectApplicationService::open(&registry_path).expect("open service");
    let project = service
        .create_project(&parent, "comparison-review")
        .expect("create project");
    let project_id: ProjectId = project.id;
    let project_root = parent.join("comparison-review");
    let manifest = ManifestStore::read_validated(&project_root).expect("read manifest");
    let ProjectRoot::Scene(scene_id) = manifest.raw().root else {
        panic!("expected ProjectRoot::Scene");
    };
    let scene = manifest.scene(scene_id).expect("root scene");
    let scene_path =
        ProjectStorageLayout::new(&project_root).readable_scene_path(manifest.raw(), scene);

    let baseline_usda = format!(
        r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1.0
    upAxis = "Y"
)

def Xform "World" (
    customData = {{
        int usdhub:sceneSchemaVersion = 2
        string usdhub:sceneId = "{scene_id}"
    }}
)
{{
    def Mesh "DeletedPump" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-deleted-pump"
                string name = "Deleted Pump"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-deleted-pump"
        custom string BIM:Category = "Mechanical"
        custom string BIM:Tag = "P-101"
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}

    def Mesh "MovedValve" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-moved-valve"
                string name = "Moved Valve"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-moved-valve"
        custom string BIM:Category = "Valves"
        custom string BIM:Tag = "V-202"
        double3 xformOp:translate = (2, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}

    def Mesh "MovedValveTwin" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-moved-valve-twin"
                string name = "Moved Valve Twin"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-moved-valve-twin"
        custom string BIM:Category = "Valves"
        custom string BIM:Tag = "V-203"
        double3 xformOp:translate = (4, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}

    def Mesh "UnchangedPipe" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-unchanged-pipe"
                string name = "Unchanged Pipe"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-unchanged-pipe"
        custom string BIM:Category = "Piping"
        double3 xformOp:translate = (8, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}
}}
"#
    );
    fs::write(&scene_path, baseline_usda).expect("write baseline stage");
    let baseline_commit = git_commit_all(
        &project_root,
        "Baseline engineering revision",
        1_700_000_100,
    );

    let target_usda = format!(
        r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1.0
    upAxis = "Y"
)

def Xform "World" (
    customData = {{
        int usdhub:sceneSchemaVersion = 2
        string usdhub:sceneId = "{scene_id}"
    }}
)
{{
    def Mesh "MovedValve" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-moved-valve"
                string name = "Moved Valve"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-moved-valve"
        custom string BIM:Category = "Valves"
        custom string BIM:Tag = "V-202"
        double3 xformOp:translate = (2, 0, 5)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}

    def Mesh "MovedValveTwin" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-moved-valve-twin"
                string name = "Moved Valve Twin"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-moved-valve-twin"
        custom string BIM:Category = "Valves"
        custom string BIM:Tag = "V-203"
        double3 xformOp:translate = (4, 0, 5)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}

    def Mesh "CreatedTank" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-created-tank"
                string name = "Created Tank"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-created-tank"
        custom string BIM:Category = "Vessels"
        double3 xformOp:translate = (-3, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}

    def Mesh "UnchangedPipe" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "eng-unchanged-pipe"
                string name = "Unchanged Pipe"
            }}
        }}
    )
    {{
        custom string Revit:UniqueId = "eng-unchanged-pipe"
        custom string BIM:Category = "Piping"
        double3 xformOp:translate = (8, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        int[] faceVertexCounts = {UNIT_BOX_COUNTS}
        int[] faceVertexIndices = {UNIT_BOX_INDICES}
        point3f[] points = {UNIT_BOX_POINTS}
    }}
}}
"#
    );
    fs::write(&scene_path, target_usda).expect("write target stage");
    let target_commit = git_commit_all(&project_root, "Target engineering revision", 1_700_000_200);

    let cancelled = AtomicBool::new(false);
    let response = service
        .compare_revisions(
            RevisionComparisonRequest {
                protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
                project_id,
                baseline: RevisionComparisonTarget::Commit {
                    commit_id: baseline_commit.clone(),
                },
                target: RevisionComparisonTarget::Commit {
                    commit_id: target_commit.clone(),
                },
                query_generation: 1,
            },
            &cancelled,
        )
        .expect("authoritative compare_revisions succeeds");
    let comparison_identity_key = response.result.identity.to_canonical_key();

    ComparisonFixtureProject {
        _dir: dir,
        project_root,
        scene_path,
        baseline_commit,
        target_commit,
        comparison_identity_key,
    }
}

fn unit_cube_mesh() -> Mesh {
    Mesh::from(Cuboid::new(1.0, 1.0, 1.0))
}

fn build_comparison_test_app(project_root: &Path, scene_path: &Path) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        usd_bevy::UsdPlugin,
        usd_bevy::LiveStagePlugin,
    ));
    app.init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>();
    app.insert_resource(RecoverySettings {
        project_root: project_root.to_path_buf(),
        ..Default::default()
    })
    .insert_resource(StageHandle {
        path: scene_path.to_path_buf(),
        error: None,
    })
    .insert_resource(StageInfo {
        activation_generation: 1,
        path: scene_path.to_string_lossy().into_owned(),
        ..Default::default()
    })
    .insert_resource(Spawned(true))
    .init_resource::<ReloadRequest>()
    .init_resource::<SelectedPrim>()
    .init_resource::<CameraMount>()
    .init_resource::<CameraOrientationState>()
    .init_resource::<FlyTo>()
    .init_resource::<crate::animation::UsdStageTime>()
    .init_resource::<DisplayToggles>()
    .init_resource::<LoaderTuning>()
    .init_resource::<crate::physics::PhysicsActive>()
    .init_resource::<SamplingCoordinatorState>()
    .init_resource::<DlssCapability>()
    .init_resource::<DlssCameraActivation>()
    .init_resource::<ViewerSettingsState>()
    .init_resource::<HoveredTarget>()
    .init_resource::<HoveredOverlayPick>()
    .init_resource::<ClickedOverlayPick>()
    .init_resource::<PointClick>()
    .init_resource::<HoverPickStats>()
    .init_resource::<ViewportNavigationInput>()
    .init_resource::<SectionBoxState>()
    .init_resource::<SectionClipProjectionState>()
    .init_resource::<SectionClipDiagnostics>()
    .init_resource::<crate::viewport::navigation::section_box::clipping::InspectionTransparency>()
    .init_resource::<crate::viewport::navigation::selection::SelectionColorOverrideState>()
    .init_resource::<crate::viewport::navigation::selection::SelectedRenderableProjection>()
    .init_resource::<crate::viewport::navigation::selection::SelectionBoundaryFallback>()
    .init_resource::<ViewportCrop>()
    .init_resource::<PresentationVisualCompatibility>()
    .add_plugins(ViewportBridgePlugin);

    install_comparison_presentation_resources(&mut app);
    app.configure_sets(
        Update,
        (
            PresentationOverlaySet::BaseRenderMode,
            PresentationOverlaySet::ProductStyle,
            PresentationOverlaySet::SelectionAndOverlays,
            PresentationOverlaySet::PostOverlay,
        )
            .chain()
            .after(crate::api::ViewportBridgeSet::ApplyCommands)
            .before(crate::api::ViewportBridgeSet::ReduceEvents),
    );
    install_comparison_presentation_systems(&mut app);
    app
}

fn spawn_live_prim(
    app: &mut App,
    prim_path: &str,
    translation: Vec3,
    authored_color: Color,
) -> (Entity, Handle<StandardMaterial>) {
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(unit_cube_mesh());
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: authored_color,
            ..Default::default()
        });
    let entity = app
        .world_mut()
        .spawn((
            UsdPrimRef {
                path: prim_path.to_owned(),
            },
            Mesh3d(mesh),
            MeshMaterial3d(material.clone()),
            ProjectedSourceMaterial(material.clone()),
            Aabb::from_min_max(Vec3::splat(-0.5), Vec3::splat(0.5)),
            Transform::from_translation(translation),
            GlobalTransform::from_translation(translation),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    (entity, material)
}

fn wait_for_acquisition(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        app.update();
        let state = app.world().resource::<ComparisonPresentationState>();
        if state.active_cancel_token.is_none() {
            app.update();
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for background historical geometry acquisition");
}

fn count_overlay_ghosts(app: &mut App) -> usize {
    app.world_mut()
        .query_filtered::<Entity, With<OverlayPickTarget>>()
        .iter(app.world())
        .count()
}

fn drain_outbox(app: &mut App) -> Vec<viewport_protocol::ViewportEventEnvelope> {
    let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
    let mut events = Vec::new();
    while let Some(envelope) = outbox.pop() {
        events.push(envelope);
    }
    events
}

fn send_command(app: &mut App, request_id: &str, command: ViewportCommand) {
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .push(ViewportCommandEnvelope::new(request_id, command));
}

#[test]
fn real_git_comparison_modes_filters_deduplication_and_read_only_invariants() {
    let fixture = build_real_git_comparison_project();
    let scene_bytes_before = fs::read(&fixture.scene_path).expect("read working tree USD");
    let git_index_before =
        fs::read(fixture.project_root.join(".git/index")).expect("read .git/index");

    let mut app = build_comparison_test_app(&fixture.project_root, &fixture.scene_path);
    let (moved_valve, moved_valve_mat) = spawn_live_prim(
        &mut app,
        "/World/MovedValve",
        Vec3::new(2.0, 0.0, 5.0),
        Color::srgb(0.2, 0.4, 0.6),
    );
    let (moved_twin, moved_twin_mat) = spawn_live_prim(
        &mut app,
        "/World/MovedValveTwin",
        Vec3::new(4.0, 0.0, 5.0),
        Color::srgb(0.3, 0.4, 0.6),
    );
    let (created_tank, created_tank_mat) = spawn_live_prim(
        &mut app,
        "/World/CreatedTank",
        Vec3::new(-3.0, 0.0, 0.0),
        Color::srgb(0.1, 0.7, 0.2),
    );
    let (unchanged_pipe, unchanged_pipe_mat) = spawn_live_prim(
        &mut app,
        "/World/UnchangedPipe",
        Vec3::new(8.0, 0.0, 0.0),
        Color::srgb(0.5, 0.5, 0.5),
    );
    app.update();

    let base_intent = ComparisonPresentationIntent {
        comparison_identity_key: fixture.comparison_identity_key.clone(),
        baseline_revision_id: format!("git:{}", fixture.baseline_commit),
        target_revision_id: format!("git:{}", fixture.target_commit),
        mode: ComparisonPresentationMode::Overlay,
        filter: ComparisonPresentationFilter {
            categories: ChangeCategorySet::empty(),
            temporal_qualifiers: Vec::new(),
            include_indirect_impacts: false,
            show_unchanged: false,
            show_before_ghosts: true,
        },
        focused_occurrence_key: None,
    };

    // Drain startup events so event-correlation assertions only inspect comparison traffic.
    let _ = drain_outbox(&mut app);

    // 1. Overlay mode with show_unchanged=false and show_before_ghosts=true.
    send_command(
        &mut app,
        "cmp-overlay",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(base_intent.clone()),
        },
    );
    wait_for_acquisition(&mut app);

    {
        let published = drain_outbox(&mut app);
        let cmp_envelopes: Vec<_> = published
            .into_iter()
            .filter(|env| {
                matches!(
                    env.event,
                    ViewportEvent::ComparisonPresentationChanged { .. }
                )
            })
            .collect();
        let correlated: Vec<_> = cmp_envelopes
            .iter()
            .filter(|env| env.request_id.as_deref() == Some("cmp-overlay"))
            .collect();
        assert_eq!(
            correlated.len(),
            1,
            "SetComparisonPresentation must emit exactly one correlated request_id response"
        );
        if let ViewportEvent::ComparisonPresentationChanged { state } = &correlated[0].event {
            assert_ne!(
                state.availability.status,
                HistoricalGeometryAvailabilityStatus::Complete,
                "synchronous response while background acquisition is loading must not claim premature Complete"
            );
        }
        assert!(
            cmp_envelopes.iter().any(|env| env.request_id.is_none()),
            "async acquisition completion must publish with request_id == None"
        );
    }

    {
        let state = app.world().resource::<ComparisonPresentationState>();
        let read_model = state.read_model();
        assert!(read_model.read_only_guaranteed);
        assert_eq!(
            read_model.availability.status,
            HistoricalGeometryAvailabilityStatus::Complete
        );
        assert_eq!(read_model.availability.resolved_before_occurrences, 3);
        assert_eq!(read_model.availability.missing_before_occurrences, 0);
        // All three unit-box ghosts share identical mesh geometry and MUST
        // deduplicate into a single Handle<Mesh> in ComparisonLeaseRegistry.
        assert_eq!(state.leases.resident_mesh_count(), 1);
    }

    // Verify ghosts exist at exact baseline world transforms, carry neutral
    // clip/pick markers, translucent material, and zero authoring components.
    {
        let world = app.world_mut();
        let mut ghosts = world.query_filtered::<(
            Entity,
            &Mesh3d,
            &MeshMaterial3d<StandardMaterial>,
            &Transform,
            Has<OverlayClipCandidate>,
            Has<OverlayPickTarget>,
            Has<UsdPrimRef>,
        ), With<OverlayPickTarget>>();
        let mut entries = Vec::new();
        for (_entity, mesh, material, transform, has_clip, has_pick, has_prim) in ghosts.iter(world)
        {
            assert!(has_clip, "ghost must opt into crop clipping");
            assert!(has_pick, "ghost must opt into exact overlay picking");
            assert!(!has_prim, "ghost must never carry UsdPrimRef");
            let std_mat = world
                .resource::<Assets<StandardMaterial>>()
                .get(&material.0)
                .expect("ghost material asset");
            assert_eq!(std_mat.alpha_mode, AlphaMode::Blend);
            entries.push((mesh.0.clone(), transform.translation));
        }
        assert_eq!(entries.len(), 3);
        let find_at = |target: Vec3| -> Handle<Mesh> {
            entries
                .iter()
                .find_map(|(handle, pos)| ((*pos - target).length() < 1e-4).then(|| handle.clone()))
                .unwrap_or_else(|| panic!("expected baseline ghost at {target:?}"))
        };
        let _deleted_mesh = find_at(Vec3::new(0.0, 0.0, 0.0));
        let moved_mesh = find_at(Vec3::new(2.0, 0.0, 0.0));
        let moved_twin_mesh = find_at(Vec3::new(4.0, 0.0, 0.0));
        assert_eq!(
            moved_mesh, moved_twin_mesh,
            "identical historical meshes must reuse one deduplicated Handle<Mesh>"
        );
    }

    // Verify live overrides: Created/Modified tinted, Unchanged hidden when
    // show_unchanged == false, and authored StandardMaterial assets untouched.
    assert_eq!(
        *app.world().get::<Visibility>(unchanged_pipe).unwrap(),
        Visibility::Hidden
    );
    assert_eq!(
        *app.world().get::<Visibility>(created_tank).unwrap(),
        Visibility::Visible
    );
    assert!(
        app.world()
            .get::<ProductMaterialOverride>(created_tank)
            .is_some()
    );
    assert_ne!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
            .unwrap()
            .0,
        created_tank_mat
    );
    assert_eq!(
        app.world()
            .resource::<Assets<StandardMaterial>>()
            .get(&created_tank_mat)
            .unwrap()
            .base_color,
        Color::srgb(0.1, 0.7, 0.2),
        "global authored StandardMaterial must never be mutated"
    );

    // 2. Toggle show_unchanged = true -> UnchangedPipe revealed with Unchanged tint
    // and zero redundant worker dispatch (all baseline ghosts already cached).
    let mut show_unchanged_intent = base_intent.clone();
    show_unchanged_intent.filter.show_unchanged = true;
    send_command(
        &mut app,
        "cmp-unchanged",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(show_unchanged_intent),
        },
    );
    app.update();
    assert!(
        app.world()
            .resource::<ComparisonPresentationState>()
            .active_cancel_token
            .is_none(),
        "same-comparison filter toggle must reuse cached ghosts without launching Git worker"
    );
    app.update();
    assert_eq!(
        *app.world().get::<Visibility>(unchanged_pipe).unwrap(),
        Visibility::Visible
    );
    assert_ne!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(unchanged_pipe)
            .unwrap()
            .0,
        unchanged_pipe_mat
    );

    // 3. Before mode -> CreatedTank AND displaced live target prims (MovedValve,
    // MovedValveTwin) are hidden regardless of show_unchanged so only Before
    // ghosts + unchanged context are visible (zero double-drawing).
    let mut before_intent = base_intent.clone();
    before_intent.mode = ComparisonPresentationMode::Before;
    before_intent.filter.show_unchanged = true;
    send_command(
        &mut app,
        "cmp-before",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(before_intent),
        },
    );
    app.update();
    app.update();
    assert_eq!(
        *app.world().get::<Visibility>(created_tank).unwrap(),
        Visibility::Hidden,
        "Before mode must hide Created live prims regardless of show_unchanged"
    );
    assert_eq!(
        *app.world().get::<Visibility>(moved_valve).unwrap(),
        Visibility::Hidden,
        "Before mode must hide displaced MovedValve live mesh to avoid double-drawing"
    );
    assert_eq!(
        *app.world().get::<Visibility>(moved_twin).unwrap(),
        Visibility::Hidden,
        "Before mode must hide displaced MovedValveTwin live mesh to avoid double-drawing"
    );
    assert_eq!(
        *app.world().get::<Visibility>(unchanged_pipe).unwrap(),
        Visibility::Visible,
        "Before mode with show_unchanged=true keeps unchanged context visible"
    );
    assert_eq!(count_overlay_ghosts(&mut app), 3);

    // 4. After mode -> all Before ghosts hidden/despawned, live target prims restored & tinted.
    let mut after_intent = base_intent.clone();
    after_intent.mode = ComparisonPresentationMode::After;
    send_command(
        &mut app,
        "cmp-after",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(after_intent),
        },
    );
    app.update();
    app.update();
    assert_eq!(
        count_overlay_ghosts(&mut app),
        0,
        "After mode must despawn all Before ghosts"
    );
    assert_eq!(
        *app.world().get::<Visibility>(created_tank).unwrap(),
        Visibility::Visible
    );
    assert_eq!(
        *app.world().get::<Visibility>(moved_valve).unwrap(),
        Visibility::Visible
    );

    // 5. Exit comparison -> ghosts despawned, leases released, every live
    // material handle and Visibility restored verbatim, ProductMaterialOverride cleared.
    send_command(
        &mut app,
        "cmp-exit",
        ViewportCommand::SetComparisonPresentation { intent: None },
    );
    app.update();
    app.update();

    {
        let state = app.world().resource::<ComparisonPresentationState>();
        assert!(!state.is_active());
        assert_eq!(state.leases.resident_mesh_count(), 0);
        assert_eq!(state.leases.resident_bytes(), 0);
    }
    assert_eq!(count_overlay_ghosts(&mut app), 0);
    for (entity, original_mat) in [
        (moved_valve, moved_valve_mat),
        (moved_twin, moved_twin_mat),
        (created_tank, created_tank_mat),
        (unchanged_pipe, unchanged_pipe_mat),
    ] {
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .unwrap()
                .0,
            original_mat,
            "exact prior material handle must be restored on exit"
        );
        assert_eq!(
            *app.world().get::<Visibility>(entity).unwrap(),
            Visibility::Visible,
            "exact prior Visibility must be restored on exit"
        );
        assert!(
            app.world().get::<ProductMaterialOverride>(entity).is_none(),
            "ProductMaterialOverride must be removed on comparison exit"
        );
    }

    // 6. Verify working tree USD and .git/index are byte-for-byte unchanged.
    assert_eq!(
        fs::read(&fixture.scene_path).expect("read working tree USD after review"),
        scene_bytes_before,
        "comparison presentation must never mutate working tree USD files"
    );
    assert_eq!(
        fs::read(fixture.project_root.join(".git/index")).expect("read .git/index after review"),
        git_index_before,
        "comparison presentation must never mutate .git/index"
    );
}

#[test]
fn overlay_plan_enforces_presence_precedence_and_filters_without_double_drawing() {
    let eng_key = |id: &str| {
        EngineeringEntityKey::try_new(
            SourceDocumentScope::try_new("scene:test").expect("valid scope"),
            "revit",
            EngineeringRole::Instance,
            id,
        )
        .expect("valid key")
    };
    let occ_key =
        |path: &str| PhysicalOccurrenceKey::try_new(Vec::new(), path, None).expect("valid occ");

    let mut modified_cats = ChangeCategorySet::empty();
    modified_cats.insert(ChangeCategory::Transform);
    modified_cats.insert(ChangeCategory::Properties);

    let result = SemanticComparisonResult {
        identity: ComparisonIdentity {
            baseline_index_id: HashDigest::new([1; 32]),
            target_index_id: HashDigest::new([2; 32]),
            baseline_source_proof_hash: HashDigest::new([3; 32]),
            target_source_proof_hash: HashDigest::new([4; 32]),
            baseline_revision_id: "git:base".to_owned(),
            target_revision_id: "git:target".to_owned(),
            baseline_is_dirty_working: false,
            target_is_dirty_working: false,
            recipe: ComparisonRecipe {
                engine_recipe_version: usd_model::COMPARISON_ENGINE_RECIPE_VERSION,
                schema_version: usd_model::COMPARISON_RESULT_SCHEMA_VERSION,
                profile_id: None,
                profile_version: None,
                profile_hash: None,
                semantic_config_hash: HashDigest::new([5; 32]),
                extraction_recipe_version: 1,
                derived_index_schema_version: 1,
                geometry: Default::default(),
                collect_field_details: true,
                include_representation_order_changes: false,
            },
        },
        summary: ComparisonSummary::default(),
        profile_migration: None,
        engineering_instances: vec![
            EngineeringEntityChange {
                key: eng_key("created-1"),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Created,
                categories: ChangeCategorySet::from_category(ChangeCategory::Geometry),
                temporal_qualifiers: Vec::new(),
                old_display_name: None,
                new_display_name: Some("Created".to_owned()),
                old_prim_path: None,
                new_prim_path: Some("/World/Created".to_owned()),
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            },
            EngineeringEntityChange {
                key: eng_key("mod-1"),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Modified,
                categories: modified_cats,
                temporal_qualifiers: vec![TemporalQualifier::TimeSamplesModified],
                old_display_name: Some("Valve".to_owned()),
                new_display_name: Some("Valve".to_owned()),
                old_prim_path: Some("/World/Valve".to_owned()),
                new_prim_path: Some("/World/Valve".to_owned()),
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            },
            EngineeringEntityChange {
                key: eng_key("multi-pump"),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Modified,
                categories: ChangeCategorySet::from_category(ChangeCategory::Transform),
                temporal_qualifiers: Vec::new(),
                old_display_name: Some("Shared Pump".to_owned()),
                new_display_name: Some("Shared Pump".to_owned()),
                old_prim_path: Some("/World/PumpA".to_owned()),
                new_prim_path: Some("/World/PumpA".to_owned()),
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            },
        ],
        engineering_types: Vec::new(),
        shared_materials: Vec::new(),
        stage_and_layer_changes: Vec::new(),
        generic_technical_changes: vec![GenericTechnicalChange {
            layer_id: "root".to_owned(),
            prim_path: "/World/Guides/OldMarker".to_owned(),
            presence: ChangePresence::Deleted,
            categories: ChangeCategorySet::from_category(ChangeCategory::Geometry),
            temporal_qualifiers: Vec::new(),
            technical_change_ids: Vec::new(),
        }],
        technical_changes: Vec::new(),
        geometry_evaluations: Vec::new(),
        impacted_occurrences: vec![
            // Same occurrence as mod-1 plus indirect cause: must merge, no double drawing!
            ImpactedOccurrence {
                key: occ_key("/World/Valve"),
                prim_path: "/World/Valve".to_owned(),
                binding: OccurrenceEngineeringBinding::GenericTechnical,
                owning_engineering_key: Some(eng_key("mod-1")),
                type_key: None,
                is_direct: true,
                is_indirect: true,
                effective_world_transform_changed: true,
                effective_material_changed: false,
                causes: vec![ImpactCause {
                    kind: ImpactCauseKind::DirectInstanceChange {
                        instance_key: eng_key("mod-1"),
                        categories: modified_cats,
                    },
                    is_direct: true,
                    hop_depth: 0,
                }],
            },
            // Two placements owned by multi-pump: both must receive canonical keys and metadata.
            ImpactedOccurrence {
                key: occ_key("/World/PumpA"),
                prim_path: "/World/PumpA".to_owned(),
                binding: OccurrenceEngineeringBinding::GenericTechnical,
                owning_engineering_key: Some(eng_key("multi-pump")),
                type_key: None,
                is_direct: true,
                is_indirect: false,
                effective_world_transform_changed: true,
                effective_material_changed: false,
                causes: vec![ImpactCause {
                    kind: ImpactCauseKind::DirectInstanceChange {
                        instance_key: eng_key("multi-pump"),
                        categories: ChangeCategorySet::from_category(ChangeCategory::Transform),
                    },
                    is_direct: true,
                    hop_depth: 0,
                }],
            },
            ImpactedOccurrence {
                key: occ_key("/World/PumpB"),
                prim_path: "/World/PumpB".to_owned(),
                binding: OccurrenceEngineeringBinding::GenericTechnical,
                owning_engineering_key: Some(eng_key("multi-pump")),
                type_key: None,
                is_direct: true,
                is_indirect: false,
                effective_world_transform_changed: true,
                effective_material_changed: false,
                causes: vec![ImpactCause {
                    kind: ImpactCauseKind::DirectInstanceChange {
                        instance_key: eng_key("multi-pump"),
                        categories: ChangeCategorySet::from_category(ChangeCategory::Transform),
                    },
                    is_direct: true,
                    hop_depth: 0,
                }],
            },
            // Indirectly impacted occurrence whose world transform changed via ancestor.
            ImpactedOccurrence {
                key: occ_key("/World/IndirectWall"),
                prim_path: "/World/IndirectWall".to_owned(),
                binding: OccurrenceEngineeringBinding::GenericTechnical,
                owning_engineering_key: None,
                type_key: None,
                is_direct: false,
                is_indirect: true,
                effective_world_transform_changed: true,
                effective_material_changed: true,
                causes: vec![ImpactCause {
                    kind: ImpactCauseKind::SharedMaterialChange {
                        layer_id: "root".to_owned(),
                        material_prim_path: "/World/Mat".to_owned(),
                        categories: ChangeCategorySet::from_category(ChangeCategory::Appearance),
                    },
                    is_direct: false,
                    hop_depth: 1,
                }],
            },
        ],
        uncertain_impacts: vec![UncertainImpactRecord {
            occurrence_key: Some(occ_key("/World/Created")),
            prim_path: "/World/Created".to_owned(),
            owning_engineering_key: Some(eng_key("created-1")),
            reason: UncertainImpactReason::UnknownTypeOrigin {
                detail: "test".to_owned(),
            },
        }],
        diagnostics: Vec::new(),
        fast_path_unchanged: false,
    };

    let mut intent = ComparisonPresentationIntent {
        comparison_identity_key: result.identity.to_canonical_key(),
        baseline_revision_id: "git:base".to_owned(),
        target_revision_id: "git:target".to_owned(),
        mode: ComparisonPresentationMode::Overlay,
        filter: ComparisonPresentationFilter::default(),
        focused_occurrence_key: None,
    };

    // Default filter: indirect impacts excluded; Created beats Uncertain via presence-first precedence.
    let plan = build_comparison_overlay_plan(&result, &intent);
    assert_eq!(
        plan.live_overrides["/World/Created"].role,
        ComparisonLegendRole::Created
    );
    assert_eq!(
        plan.live_overrides["/World/Valve"].role,
        ComparisonLegendRole::Modified
    );
    assert!(!plan.live_overrides.contains_key("/World/IndirectWall"));
    // Valve + PumpA + PumpB + deleted GenericTechnicalChange OldMarker = 4 before ghosts.
    assert_eq!(plan.before_ghosts.len(), 4);
    assert!(
        plan.before_ghosts
            .iter()
            .any(|ghost| ghost.prim_path == "/World/Valve")
    );
    // Multi-placement engineering entity populates BOTH canonical impacted keys
    // without creating an orphan synthetic key.
    let pump_a_key = occ_key("/World/PumpA").to_canonical_key();
    let pump_b_key = occ_key("/World/PumpB").to_canonical_key();
    let pump_a = plan
        .occurrences_by_key
        .get(&pump_a_key)
        .expect("PumpA canonical key");
    let pump_b = plan
        .occurrences_by_key
        .get(&pump_b_key)
        .expect("PumpB canonical key");
    assert_eq!(pump_a.display_name, "Shared Pump");
    assert_eq!(pump_b.display_name, "Shared Pump");
    assert_eq!(pump_a.legend_role, ComparisonLegendRole::Modified);
    assert_eq!(pump_b.legend_role, ComparisonLegendRole::Modified);
    assert_eq!(
        plan.occurrences_by_key
            .values()
            .filter(|detail| detail.target_prim_path.as_deref() == Some("/World/PumpA"))
            .count(),
        1,
        "multi-placement entity must not emit an orphan duplicate occurrence key"
    );
    // GenericTechnicalChange must match PhysicalOccurrenceKey canonical encoding.
    let marker_key = occ_key("/World/Guides/OldMarker").to_canonical_key();
    assert_eq!(
        plan.occurrences_by_key
            .get(&marker_key)
            .expect("generic technical canonical key")
            .legend_role,
        ComparisonLegendRole::Deleted
    );
    // Verify multi-category retention on merged occurrence detail.
    let valve_detail = plan
        .occurrences_by_key
        .get(&occ_key("/World/Valve").to_canonical_key())
        .expect("valve detail");
    assert!(valve_detail.categories.contains(ChangeCategory::Transform));
    assert!(valve_detail.categories.contains(ChangeCategory::Properties));

    // Enable include_indirect_impacts -> IndirectWall appears AND requests a Before
    // ghost because its effective world transform changed.
    intent.filter.include_indirect_impacts = true;
    let plan_indirect = build_comparison_overlay_plan(&result, &intent);
    assert_eq!(
        plan_indirect.live_overrides["/World/IndirectWall"].role,
        ComparisonLegendRole::IndirectImpact
    );
    assert!(
        plan_indirect
            .before_ghosts
            .iter()
            .any(|ghost| ghost.prim_path == "/World/IndirectWall"),
        "indirectly displaced occurrence must request a Before ghost"
    );

    // Before mode with show_unchanged = true and Properties-only filter:
    // PumpA/PumpB (Transform-only) are filtered out of Before ghosts, yet their
    // live target meshes MUST still be hidden (visible = false) so displaced
    // target meshes never leak as Unchanged or After geometry!
    let mut before_filtered_intent = intent.clone();
    before_filtered_intent.mode = ComparisonPresentationMode::Before;
    before_filtered_intent.filter.show_unchanged = true;
    before_filtered_intent.filter.categories =
        ChangeCategorySet::from_category(ChangeCategory::Properties);
    let plan_before_filtered = build_comparison_overlay_plan(&result, &before_filtered_intent);
    assert!(
        !plan_before_filtered.live_overrides["/World/PumpA"].visible,
        "Before mode must hide filtered-out displaced target prims"
    );
    assert!(
        !plan_before_filtered.live_overrides["/World/PumpB"].visible,
        "Before mode must hide filtered-out displaced target prims"
    );
    assert!(
        !plan_before_filtered.live_overrides["/World/Created"].visible,
        "Before mode must hide Created live prims"
    );
    assert!(
        !plan_before_filtered
            .before_ghosts
            .iter()
            .any(|ghost| ghost.prim_path == "/World/PumpA"),
        "filtered-out displaced prim must not emit a Before ghost"
    );
    assert!(
        plan_before_filtered
            .before_ghosts
            .iter()
            .any(|ghost| ghost.prim_path == "/World/Valve"),
        "matching modified prim still emits a Before ghost in Before mode"
    );

    // Temporal qualifier filter -> only TimeSamplesModified matches (/World/Valve).
    intent.filter.temporal_qualifiers = vec![TemporalQualifier::TimeSamplesModified];
    let plan_temporal = build_comparison_overlay_plan(&result, &intent);
    assert!(plan_temporal.live_overrides.contains_key("/World/Valve"));
    assert!(!plan_temporal.live_overrides.contains_key("/World/Created"));
    assert!(
        !plan_temporal
            .live_overrides
            .contains_key("/World/IndirectWall")
    );

    // Category filter -> Transform only matches /World/Valve, /World/PumpA, /World/PumpB.
    intent.filter.temporal_qualifiers.clear();
    intent.filter.categories = ChangeCategorySet::from_category(ChangeCategory::Transform);
    let plan_cat = build_comparison_overlay_plan(&result, &intent);
    assert!(plan_cat.live_overrides.contains_key("/World/Valve"));
    assert!(!plan_cat.live_overrides.contains_key("/World/Created"));
}

#[test]
fn select_historical_occurrence_enforces_per_side_provenance_and_displaced_indirect_default() {
    let eng_key = |id: &str| {
        EngineeringEntityKey::try_new(
            SourceDocumentScope::try_new("scene:prov").expect("valid scope"),
            "revit",
            EngineeringRole::Instance,
            id,
        )
        .expect("valid key")
    };
    let occ_key =
        |path: &str| PhysicalOccurrenceKey::try_new(Vec::new(), path, None).expect("valid occ");

    let result = SemanticComparisonResult {
        identity: ComparisonIdentity {
            baseline_index_id: HashDigest::new([11; 32]),
            target_index_id: HashDigest::new([12; 32]),
            baseline_source_proof_hash: HashDigest::new([13; 32]),
            target_source_proof_hash: HashDigest::new([14; 32]),
            baseline_revision_id: "git:baseline-sha".to_owned(),
            target_revision_id: "git:target-sha".to_owned(),
            baseline_is_dirty_working: false,
            target_is_dirty_working: false,
            recipe: ComparisonRecipe {
                engine_recipe_version: usd_model::COMPARISON_ENGINE_RECIPE_VERSION,
                schema_version: usd_model::COMPARISON_RESULT_SCHEMA_VERSION,
                profile_id: None,
                profile_version: None,
                profile_hash: None,
                semantic_config_hash: HashDigest::new([15; 32]),
                extraction_recipe_version: 1,
                derived_index_schema_version: 1,
                geometry: Default::default(),
                collect_field_details: true,
                include_representation_order_changes: false,
            },
        },
        summary: ComparisonSummary::default(),
        profile_migration: None,
        engineering_instances: vec![
            EngineeringEntityChange {
                key: eng_key("created-unit"),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Created,
                categories: ChangeCategorySet::from_category(ChangeCategory::Geometry),
                temporal_qualifiers: Vec::new(),
                old_display_name: None,
                new_display_name: Some("Created Unit".to_owned()),
                old_prim_path: None,
                new_prim_path: Some("/World/CreatedUnit".to_owned()),
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            },
            EngineeringEntityChange {
                key: eng_key("deleted-unit"),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Deleted,
                categories: ChangeCategorySet::from_category(ChangeCategory::Geometry),
                temporal_qualifiers: Vec::new(),
                old_display_name: Some("Deleted Unit".to_owned()),
                new_display_name: None,
                old_prim_path: Some("/World/DeletedUnit".to_owned()),
                new_prim_path: None,
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            },
            EngineeringEntityChange {
                key: eng_key("prop-only"),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Modified,
                categories: ChangeCategorySet::from_category(ChangeCategory::Properties),
                temporal_qualifiers: Vec::new(),
                old_display_name: Some("Prop Only".to_owned()),
                new_display_name: Some("Prop Only".to_owned()),
                old_prim_path: Some("/World/PropOnly".to_owned()),
                new_prim_path: Some("/World/PropOnly".to_owned()),
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            },
            EngineeringEntityChange {
                key: eng_key("path-moved"),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Modified,
                categories: ChangeCategorySet::from_category(ChangeCategory::Hierarchy),
                temporal_qualifiers: Vec::new(),
                old_display_name: Some("Moved Path".to_owned()),
                new_display_name: Some("Moved Path".to_owned()),
                old_prim_path: Some("/World/OldZone/Valve".to_owned()),
                new_prim_path: Some("/World/NewZone/Valve".to_owned()),
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            },
        ],
        engineering_types: Vec::new(),
        shared_materials: Vec::new(),
        stage_and_layer_changes: Vec::new(),
        generic_technical_changes: Vec::new(),
        technical_changes: Vec::new(),
        geometry_evaluations: Vec::new(),
        impacted_occurrences: vec![ImpactedOccurrence {
            key: occ_key("/World/DisplacedIndirect"),
            prim_path: "/World/DisplacedIndirect".to_owned(),
            binding: OccurrenceEngineeringBinding::GenericTechnical,
            owning_engineering_key: None,
            type_key: None,
            is_direct: false,
            is_indirect: true,
            effective_world_transform_changed: true,
            effective_material_changed: false,
            causes: vec![ImpactCause {
                kind: ImpactCauseKind::ParentGroupChange {
                    prim_path: "/World/Parent".to_owned(),
                    categories: ChangeCategorySet::from_category(ChangeCategory::Transform),
                },
                is_direct: false,
                hop_depth: 1,
            }],
        }],
        uncertain_impacts: vec![UncertainImpactRecord {
            occurrence_key: Some(occ_key("/World/CreatedUnit")),
            prim_path: "/World/CreatedUnit".to_owned(),
            owning_engineering_key: Some(eng_key("created-unit")),
            reason: UncertainImpactReason::UnknownTypeOrigin {
                detail: "uncertain".to_owned(),
            },
        }],
        diagnostics: Vec::new(),
        fast_path_unchanged: false,
    };

    let intent = ComparisonPresentationIntent {
        comparison_identity_key: result.identity.to_canonical_key(),
        baseline_revision_id: "git:baseline-sha".to_owned(),
        target_revision_id: "git:target-sha".to_owned(),
        mode: ComparisonPresentationMode::Overlay,
        filter: ComparisonPresentationFilter {
            include_indirect_impacts: true,
            ..ComparisonPresentationFilter::default()
        },
        focused_occurrence_key: None,
    };

    let plan = build_comparison_overlay_plan(&result, &intent);
    let mut state = ComparisonPresentationState {
        generation: 1,
        active_intent: Some(intent),
        active_plan: Some(plan),
        ..Default::default()
    };
    let scene_index = SceneAnchorIndex::default();

    // 1. Displaced IndirectImpact selected with Some(Before) AND None defaults to
    // Before with baseline_revision_id and baseline_prim_path.
    let indirect_key = occ_key("/World/DisplacedIndirect").to_canonical_key();
    for requested_side in [Some(ComparisonSide::Before), None] {
        let model = state
            .select_historical_occurrence(Some(indirect_key.clone()), requested_side, &scene_index)
            .expect("displaced indirect occurrence resolves on Before");
        let sel = model.historical_selection.expect("historical selection");
        assert_eq!(sel.side, ComparisonSide::Before);
        assert_eq!(sel.source_revision_id, "git:baseline-sha");
        assert_eq!(sel.prim_path, "/World/DisplacedIndirect");
    }

    // 2. Non-ghost property-only Modified occurrence: Before -> baseline_revision_id
    // with geometry_available == false; After -> target_revision_id.
    let prop_only_key = occ_key("/World/PropOnly").to_canonical_key();
    let prop_before = state
        .select_historical_occurrence(
            Some(prop_only_key.clone()),
            Some(ComparisonSide::Before),
            &scene_index,
        )
        .expect("property-only modified resolves on Before")
        .historical_selection
        .expect("historical selection");
    assert_eq!(prop_before.side, ComparisonSide::Before);
    assert_eq!(prop_before.source_revision_id, "git:baseline-sha");
    assert_eq!(prop_before.prim_path, "/World/PropOnly");
    assert!(!prop_before.geometry_available);

    let prop_after = state
        .select_historical_occurrence(
            Some(prop_only_key),
            Some(ComparisonSide::After),
            &scene_index,
        )
        .expect("property-only modified resolves on After")
        .historical_selection
        .expect("historical selection");
    assert_eq!(prop_after.side, ComparisonSide::After);
    assert_eq!(prop_after.source_revision_id, "git:target-sha");
    assert_eq!(prop_after.prim_path, "/World/PropOnly");

    // 3. Created occurrence selected with Some(Before) must fail and NOT overwrite historical_selection.
    let _ = state.select_historical_occurrence(None, None, &scene_index);
    let created_key = occ_key("/World/CreatedUnit").to_canonical_key();
    assert!(
        state
            .select_historical_occurrence(
                Some(created_key),
                Some(ComparisonSide::Before),
                &scene_index,
            )
            .is_err(),
        "Created occurrence must reject Before selection"
    );
    assert!(state.read_model().historical_selection.is_none());

    // 4. Deleted occurrence selected with Some(After) must fail and NOT overwrite historical_selection.
    let deleted_key = occ_key("/World/DeletedUnit").to_canonical_key();
    assert!(
        state
            .select_historical_occurrence(
                Some(deleted_key),
                Some(ComparisonSide::After),
                &scene_index,
            )
            .is_err(),
        "Deleted occurrence must reject After selection"
    );
    assert!(state.read_model().historical_selection.is_none());

    // 5. Path-moved Modified occurrence queried with Before vs After returns
    // (baseline_revision_id, old_path) vs (target_revision_id, new_path).
    let moved_key = occ_key("/World/NewZone/Valve").to_canonical_key();
    let moved_before = state
        .select_historical_occurrence(
            Some(moved_key.clone()),
            Some(ComparisonSide::Before),
            &scene_index,
        )
        .expect("path-moved modified resolves on Before")
        .historical_selection
        .expect("historical selection");
    assert_eq!(moved_before.side, ComparisonSide::Before);
    assert_eq!(moved_before.source_revision_id, "git:baseline-sha");
    assert_eq!(moved_before.prim_path, "/World/OldZone/Valve");

    let moved_after = state
        .select_historical_occurrence(Some(moved_key), Some(ComparisonSide::After), &scene_index)
        .expect("path-moved modified resolves on After")
        .historical_selection
        .expect("historical selection");
    assert_eq!(moved_after.side, ComparisonSide::After);
    assert_eq!(moved_after.source_revision_id, "git:target-sha");
    assert_eq!(moved_after.prim_path, "/World/NewZone/Valve");
}

#[test]
fn comparison_tint_survives_hover_selection_and_partial_crop_with_projected_source_material() {
    let fixture = build_real_git_comparison_project();
    let mut app = build_comparison_test_app(&fixture.project_root, &fixture.scene_path);
    register_scene_index_observers(&mut app);
    register_selection_projection_observers(&mut app);
    crate::viewport::navigation::section_box::clipping::register_surface_observers(&mut app);
    {
        let mut settings = app.world_mut().resource_mut::<ViewerSettingsState>();
        settings.0.selection.color_change_enabled = true;
        settings.0.selection.hover_color_change_enabled = true;
    }
    app.add_systems(Startup, init_selection_color_material)
        .add_systems(
            Update,
            (
                sync_selected_renderable_projection,
                sync_selection_color_overrides,
            )
                .chain()
                .in_set(PresentationOverlaySet::SelectionAndOverlays),
        )
        .add_systems(PostUpdate, sync_section_box_clipping);

    let (created_tank, authored_mat) = spawn_live_prim(
        &mut app,
        "/World/CreatedTank",
        Vec3::new(-3.0, 0.0, 0.0),
        Color::srgb(0.1, 0.7, 0.2),
    );
    app.update();

    send_command(
        &mut app,
        "cmp-coexist",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: fixture.comparison_identity_key.clone(),
                baseline_revision_id: format!("git:{}", fixture.baseline_commit),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Overlay,
                filter: ComparisonPresentationFilter::default(),
                focused_occurrence_key: None,
            }),
        },
    );
    wait_for_acquisition(&mut app);

    let comparison_tint_handle = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
        .expect("live mesh has standard material")
        .0
        .clone();
    assert_ne!(
        comparison_tint_handle, authored_mat,
        "comparison mode must apply comparison tint over ProjectedSourceMaterial"
    );
    let expected_tint_color = color_from_rgb8(ComparisonLegendRole::Created.default_color());

    // 1. Hover -> Unhover must preserve the comparison tint, NOT revert to ProjectedSourceMaterial.
    app.world_mut().resource_mut::<HoveredTarget>().anchor =
        Some(SceneAnchor::active_session("/World/CreatedTank"));
    app.update();
    app.update();
    assert_ne!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
            .unwrap()
            .0,
        comparison_tint_handle,
        "hover must apply hover tint on top of comparison tint"
    );

    app.world_mut().resource_mut::<HoveredTarget>().anchor = None;
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
            .unwrap()
            .0,
        comparison_tint_handle,
        "unhovering during comparison must restore comparison tint, not raw ProjectedSourceMaterial"
    );

    // 2. Select -> Deselect must preserve the comparison tint.
    send_command(
        &mut app,
        "sel-created",
        ViewportCommand::SelectTarget {
            target: Some(SceneAnchor::active_session("/World/CreatedTank")),
        },
    );
    app.update();
    app.update();
    assert_ne!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
            .unwrap()
            .0,
        comparison_tint_handle,
        "selection must apply selection tint"
    );

    send_command(&mut app, "sel-clear", ViewportCommand::ClearSelection);
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
            .unwrap()
            .0,
        comparison_tint_handle,
        "deselecting during comparison must restore comparison tint"
    );

    // 3. Partial crop box intersecting CreatedTank at (-3, 0, 0) must wrap the
    // comparison tint inside SectionClipMaterial, and uncropping must restore it.
    app.world_mut()
        .resource_mut::<ViewportCrop>()
        .restore(
            1,
            viewport_protocol::viewport::interaction::CropBoxPose {
                center: [-2.75, 0.0, 0.0],
                half_extents: [0.3, 1.0, 1.0],
                rotation_xyzw: Quat::IDENTITY.to_array(),
            },
        )
        .expect("restore partial crop box");
    app.update();
    app.update();
    let clip_handle = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(created_tank)
        .expect("partially cropped comparison mesh must use SectionClipMaterial")
        .0
        .clone();
    let clip_material = app
        .world()
        .resource::<Assets<SectionClipMaterial>>()
        .get(&clip_handle)
        .expect("SectionClipMaterial asset");
    assert_eq!(
        clip_material.base.base_color, expected_tint_color,
        "partial crop material must preserve comparison tint rather than raw ProjectedSourceMaterial"
    );

    app.world_mut().resource_mut::<ViewportCrop>().clear();
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
            .expect("uncropped mesh restores StandardMaterial")
            .0,
        comparison_tint_handle,
        "uncropping during comparison must restore comparison tint"
    );

    // 4. Exiting comparison must remove ProductMaterialOverride and restore exact ProjectedSourceMaterial.
    send_command(
        &mut app,
        "cmp-coexist-exit",
        ViewportCommand::SetComparisonPresentation { intent: None },
    );
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(created_tank)
            .unwrap()
            .0,
        authored_mat,
        "exiting comparison must restore exact ProjectedSourceMaterial handle"
    );
    assert!(
        app.world()
            .get::<ProductMaterialOverride>(created_tank)
            .is_none()
    );
}

#[test]
fn packed_route_and_solari_capability_reporting_are_honest() {
    let fixture = build_real_git_comparison_project();
    let mut app = build_comparison_test_app(&fixture.project_root, &fixture.scene_path);
    app.insert_resource(UsdGpuInstancing {
        enabled: true,
        ..Default::default()
    })
    .insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: true,
    });
    app.update();

    send_command(
        &mut app,
        "cmp-caps-on",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: fixture.comparison_identity_key.clone(),
                baseline_revision_id: format!("git:{}", fixture.baseline_commit),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Overlay,
                filter: ComparisonPresentationFilter::default(),
                focused_occurrence_key: None,
            }),
        },
    );
    wait_for_acquisition(&mut app);

    let availability = app
        .world()
        .resource::<ComparisonPresentationState>()
        .read_model()
        .availability;
    assert!(
        availability.packed_route_active,
        "packed GPU instancing status must be reported honestly"
    );
    assert!(
        !availability.solari_supported,
        "Solari ray tracing must be reported unsupported while translucent comparison ghosts are rasterized"
    );
}

#[test]
fn exact_ghost_ray_picking_and_crop_box_clipping_isolation() {
    let fixture = build_real_git_comparison_project();
    let mut app = build_comparison_test_app(&fixture.project_root, &fixture.scene_path);
    app.init_resource::<crate::viewport::navigation::interaction::InteractionState>()
        .init_resource::<bevy_glacial::gizmo::mouse_interact::ExternalGizmoInput>()
        .add_systems(
            Update,
            crate::viewport::navigation::interaction::prepare_interaction,
        );
    register_scene_index_observers(&mut app);

    // Add real hover + click + crop clipping systems (`consume_comparison_overlay_picks`
    // is already installed after `select_point_click` by `install_comparison_presentation_systems`).
    app.add_systems(
        PostUpdate,
        (
            sync_section_box_clipping,
            update_hover_target,
            select_point_click,
        )
            .chain(),
    );

    // Spawn camera looking straight down -Z from (0, 0, 10) toward origin.
    let projection = Projection::Perspective(PerspectiveProjection::default());
    let mut camera = Camera::default();
    camera.computed.clip_from_view = projection.get_clip_from_view();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.0,
    });
    let cam_transform = Transform::from_xyz(0.0, 0.0, 10.0).looking_at(Vec3::ZERO, Vec3::Y);
    let cam_global = GlobalTransform::from(cam_transform);
    app.world_mut().spawn((
        Camera3d::default(),
        camera,
        projection.clone(),
        cam_transform,
        cam_global,
        ArcballCamera::default(),
    ));

    // Spawn live target prims so SceneAnchorIndex contains /World/MovedValve
    // (for verified linked_current_anchor) and does NOT contain /World/DeletedPump.
    spawn_live_prim(
        &mut app,
        "/World/MovedValve",
        Vec3::new(2.0, 0.0, 5.0),
        Color::srgb(0.2, 0.4, 0.6),
    );
    app.update();

    // Activate comparison presentation and wait for real historical ghosts.
    send_command(
        &mut app,
        "cmp-pick",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: fixture.comparison_identity_key.clone(),
                baseline_revision_id: format!("git:{}", fixture.baseline_commit),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Overlay,
                filter: ComparisonPresentationFilter::default(),
                focused_occurrence_key: None,
            }),
        },
    );
    wait_for_acquisition(&mut app);

    // Ensure ghost GlobalTransforms and local AABBs are synced from baseline Transforms.
    let ghost_updates: Vec<(Entity, Transform)> = app
        .world_mut()
        .query_filtered::<(Entity, &Transform), With<OverlayPickTarget>>()
        .iter(app.world())
        .map(|(entity, transform)| (entity, *transform))
        .collect();
    for (entity, transform) in ghost_updates {
        app.world_mut().entity_mut(entity).insert((
            GlobalTransform::from(transform),
            Aabb::from_min_max(Vec3::splat(-0.5), Vec3::splat(0.5)),
            InheritedVisibility::VISIBLE,
        ));
    }
    app.update();

    // Compute exact screen coordinate for DeletedPump ghost at (0, 0, 0).
    let deleted_screen = {
        let mut q = app
            .world_mut()
            .query_filtered::<(&Camera, &GlobalTransform), With<Camera3d>>();
        let (cam, global) = q.single(app.world()).unwrap();
        cam.world_to_viewport(global, Vec3::ZERO)
            .expect("origin projects into viewport")
    };
    let moved_screen = {
        let mut q = app
            .world_mut()
            .query_filtered::<(&Camera, &GlobalTransform), With<Camera3d>>();
        let (cam, global) = q.single(app.world()).unwrap();
        cam.world_to_viewport(global, Vec3::new(2.0, 0.0, 0.0))
            .expect("moved baseline projects into viewport")
    };

    // Click DeletedPump ghost -> must select read-only HistoricalSelectionReadModel
    // with linked_current_anchor == None and NEVER mutate SelectedTargets!
    click_viewport_at(&mut app, deleted_screen);
    {
        let selected = app.world().resource::<SelectedTargets>();
        assert!(
            selected.0.targets.is_empty(),
            "clicking historical ghost must NEVER mutate live SelectedTargets"
        );
        let read_model = app
            .world()
            .resource::<ComparisonPresentationState>()
            .read_model();
        let hist = read_model
            .historical_selection
            .expect("deleted ghost click produces historical_selection");
        assert!(hist.read_only);
        assert_eq!(hist.side, ComparisonSide::Before);
        assert_eq!(hist.prim_path, "/World/DeletedPump");
        assert_eq!(hist.linked_current_anchor, None);
        assert!(hist.geometry_available);
        assert!(
            hist.properties
                .iter()
                .any(|prop| prop.name == "BIM:Tag" && prop.value == "P-101"),
            "deleted ghost must carry read-only historical BIM properties: {:?}",
            hist.properties
        );
    }

    // Click MovedValve ghost -> linked_current_anchor MUST resolve and verify!
    click_viewport_at(&mut app, moved_screen);
    {
        let selected = app.world().resource::<SelectedTargets>();
        assert!(
            selected.0.targets.is_empty(),
            "clicking displaced ghost must NEVER mutate live SelectedTargets"
        );
        let read_model = app
            .world()
            .resource::<ComparisonPresentationState>()
            .read_model();
        let hist = read_model
            .historical_selection
            .expect("displaced ghost click produces historical_selection");
        assert!(hist.read_only);
        assert_eq!(hist.prim_path, "/World/MovedValve");
        assert_eq!(
            hist.linked_current_anchor,
            Some(SceneAnchor::active_session("/World/MovedValve"))
        );
    }

    // Rejected live selection command must NOT clear active historical_selection.
    send_command(
        &mut app,
        "sel-invalid",
        ViewportCommand::SelectTarget {
            target: Some(SceneAnchor::active_session("invalid-relative-path")),
        },
    );
    app.update();
    assert!(
        app.world()
            .resource::<ComparisonPresentationState>()
            .read_model()
            .historical_selection
            .is_some(),
        "rejected live selection must preserve historical_selection"
    );

    // Accepted live selection command MUST clear historical_selection and emit update.
    let _ = drain_outbox(&mut app);
    send_command(
        &mut app,
        "sel-live-valve",
        ViewportCommand::SelectTarget {
            target: Some(SceneAnchor::active_session("/World/MovedValve")),
        },
    );
    app.update();
    assert!(
        app.world()
            .resource::<ComparisonPresentationState>()
            .read_model()
            .historical_selection
            .is_none(),
        "accepted live SelectTarget must clear historical_selection"
    );
    let published = drain_outbox(&mut app);
    assert!(
        published.iter().any(|env| {
            env.request_id.is_none()
                && matches!(
                    &env.event,
                    ViewportEvent::ComparisonPresentationChanged { state }
                        if state.historical_selection.is_none()
                )
        }),
        "clearing historical_selection on live selection must emit ComparisonPresentationChanged"
    );

    // Re-click DeletedPump ghost, then ClearSelection must also clear historical_selection.
    click_viewport_at(&mut app, deleted_screen);
    assert!(
        app.world()
            .resource::<ComparisonPresentationState>()
            .read_model()
            .historical_selection
            .is_some()
    );
    send_command(&mut app, "sel-clear-all", ViewportCommand::ClearSelection);
    app.update();
    assert!(
        app.world()
            .resource::<ComparisonPresentationState>()
            .read_model()
            .historical_selection
            .is_none(),
        "accepted ClearSelection must clear historical_selection"
    );

    // Activate a partial crop box cutting DeletedPump (unit cube [-0.5..0.5] at origin)
    // in half along X: keeps x in [-0.05, 0.55], clips x < -0.05.
    {
        let mut crop = app.world_mut().resource_mut::<ViewportCrop>();
        crop.restore(
            1,
            viewport_protocol::viewport::interaction::CropBoxPose {
                center: [0.25, 0.0, 0.0],
                half_extents: [0.3, 1.0, 1.0],
                rotation_xyzw: Quat::IDENTITY.to_array(),
            },
        )
        .expect("restore partial crop box");
    }
    app.update();
    app.update();

    let (inside_half_screen, clipped_half_screen) = {
        let mut q = app
            .world_mut()
            .query_filtered::<(&Camera, &GlobalTransform), With<Camera3d>>();
        let (cam, global) = q.single(app.world()).unwrap();
        (
            cam.world_to_viewport(global, Vec3::new(0.25, 0.0, 0.0))
                .expect("unclipped ghost half projects into viewport"),
            cam.world_to_viewport(global, Vec3::new(-0.25, 0.0, 0.0))
                .expect("clipped ghost half projects into viewport"),
        )
    };

    // Clicking inside the kept half of DeletedPump picks the ghost.
    click_viewport_at(&mut app, inside_half_screen);
    assert_eq!(
        app.world()
            .resource::<ComparisonPresentationState>()
            .read_model()
            .historical_selection
            .as_ref()
            .map(|sel| sel.prim_path.as_str()),
        Some("/World/DeletedPump"),
        "clicking unclipped portion of partially cropped ghost must pick it"
    );

    // Clear selection, then click the clipped half -> observable selection stays None!
    send_command(
        &mut app,
        "clear-hist",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: None,
            side: None,
        },
    );
    app.update();
    click_viewport_at(&mut app, clipped_half_screen);
    assert_eq!(
        app.world()
            .resource::<ComparisonPresentationState>()
            .read_model()
            .historical_selection,
        None,
        "clicking clipped portion of partially cropped ghost must miss"
    );
    assert!(
        app.world_mut()
            .resource_mut::<ClickedOverlayPick>()
            .take()
            .is_none(),
        "clipped ghost hit must not enqueue an overlay pick"
    );
}

fn click_viewport_at(app: &mut App, pos: Vec2) {
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.focused = true;
        input.viewport_size = Vec2::new(800.0, 600.0);
        input.pointer_position = Some(pos);
    }
    app.update();
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.pointer_position = Some(pos);
        input.record_button_state(PointerButtons {
            primary: true,
            secondary: false,
            auxiliary: false,
        });
        input.record_button_state(PointerButtons {
            primary: false,
            secondary: false,
            auxiliary: false,
        });
    }
    // Frame 1 queues the click; frame 2 updates hover for the click sequence;
    // frame 3 resolves select_point_click and consume_comparison_overlay_picks.
    app.update();
    app.update();
    app.update();
}

#[test]
fn missing_or_corrupt_historical_geometry_fails_closed_without_substitution() {
    let fixture = build_real_git_comparison_project();
    let mut app = build_comparison_test_app(&fixture.project_root, &fixture.scene_path);
    app.update();

    // Case A: Unknown comparison identity key not present in Turso.
    send_command(
        &mut app,
        "cmp-missing-key",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: "cmp-id:v1:nonexistent-key".to_owned(),
                baseline_revision_id: format!("git:{}", fixture.baseline_commit),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Overlay,
                filter: ComparisonPresentationFilter::default(),
                focused_occurrence_key: None,
            }),
        },
    );
    app.update();

    {
        let read_model = app
            .world()
            .resource::<ComparisonPresentationState>()
            .read_model();
        assert_eq!(
            read_model.availability.status,
            HistoricalGeometryAvailabilityStatus::Unavailable
        );
        assert!(!read_model.availability.missing_reasons.is_empty());
        for reason in &read_model.availability.missing_reasons {
            assert!(
                !reason.contains(&fixture.project_root.to_string_lossy().to_string()),
                "availability reason must be sanitized and never leak host paths: {reason}"
            );
        }
    }
    assert_eq!(count_overlay_ghosts(&mut app), 0);

    // Case B: Empty baseline comparison -> actually activate via SetComparisonPresentation
    // and verify honest Complete (0 before ghosts) with zero spawned ghosts and zero panics.
    let cancelled = AtomicBool::new(false);
    let registry_path = fixture
        .project_root
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("workspace.json");
    let service = ProjectApplicationService::open(&registry_path).expect("reopen service");
    let manifest = ManifestStore::read_validated(&fixture.project_root).expect("manifest");
    let response = service
        .compare_revisions(
            RevisionComparisonRequest {
                protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
                project_id: manifest.raw().project_id,
                baseline: RevisionComparisonTarget::Empty,
                target: RevisionComparisonTarget::Commit {
                    commit_id: fixture.target_commit.clone(),
                },
                query_generation: 2,
            },
            &cancelled,
        )
        .expect("empty-to-target compare succeeds");
    let empty_key = response.result.identity.to_canonical_key();
    send_command(
        &mut app,
        "cmp-empty-baseline",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: empty_key,
                baseline_revision_id: "empty".to_owned(),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Overlay,
                filter: ComparisonPresentationFilter::default(),
                focused_occurrence_key: None,
            }),
        },
    );
    wait_for_acquisition(&mut app);
    {
        let read_model = app
            .world()
            .resource::<ComparisonPresentationState>()
            .read_model();
        assert_eq!(
            read_model.availability.status,
            HistoricalGeometryAvailabilityStatus::Complete
        );
        assert_eq!(read_model.availability.resolved_before_occurrences, 0);
        assert_eq!(read_model.availability.missing_before_occurrences, 0);
    }
    assert_eq!(count_overlay_ghosts(&mut app), 0);

    // Case C: Before mode with unmaterializable baseline repository (Turso cache
    // copied into a directory without `.git`) MUST report Unavailable, spawn 0
    // ghosts, AND keep live MovedValve hidden so current geometry is never substituted!
    let no_git_dir = tempdir().expect("create non-git project copy");
    let src_cache = fixture.project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    let dst_cache = no_git_dir.path().join(SEMANTIC_CACHE_RELATIVE_PATH);
    let src_cache_dir = src_cache.parent().expect("src cache dir");
    let dst_cache_dir = dst_cache.parent().expect("dst cache dir");
    fs::create_dir_all(dst_cache_dir).expect("create cache dir");
    for entry in fs::read_dir(src_cache_dir).expect("read src cache dir") {
        let entry = entry.expect("cache dir entry");
        let path = entry.path();
        if path.is_file() {
            fs::copy(&path, dst_cache_dir.join(entry.file_name())).expect("copy cache db file");
        }
    }
    let mut no_git_app = build_comparison_test_app(no_git_dir.path(), &fixture.scene_path);
    let (moved_valve, _) = spawn_live_prim(
        &mut no_git_app,
        "/World/MovedValve",
        Vec3::new(2.0, 0.0, 5.0),
        Color::srgb(0.2, 0.4, 0.6),
    );
    no_git_app.update();

    send_command(
        &mut no_git_app,
        "cmp-before-no-git",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: fixture.comparison_identity_key.clone(),
                baseline_revision_id: format!("git:{}", fixture.baseline_commit),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Before,
                filter: ComparisonPresentationFilter {
                    show_unchanged: true,
                    ..ComparisonPresentationFilter::default()
                },
                focused_occurrence_key: None,
            }),
        },
    );
    wait_for_acquisition(&mut no_git_app);
    {
        let read_model = no_git_app
            .world()
            .resource::<ComparisonPresentationState>()
            .read_model();
        assert_eq!(
            read_model.availability.status,
            HistoricalGeometryAvailabilityStatus::Unavailable
        );
        assert_eq!(read_model.availability.resolved_before_occurrences, 0);
        assert_eq!(read_model.availability.missing_before_occurrences, 3);
        for reason in &read_model.availability.missing_reasons {
            assert!(!reason.contains(&no_git_dir.path().to_string_lossy().to_string()));
        }
    }
    assert_eq!(count_overlay_ghosts(&mut no_git_app), 0);
    assert_eq!(
        *no_git_app.world().get::<Visibility>(moved_valve).unwrap(),
        Visibility::Hidden,
        "Before mode must keep live target mesh hidden when baseline geometry fails to materialize"
    );

    // Case D: Same-comparison filter toggle when occurrences are already marked
    // unavailable must NOT re-launch Git materialization!
    send_command(
        &mut no_git_app,
        "cmp-before-toggle-filter",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: fixture.comparison_identity_key.clone(),
                baseline_revision_id: format!("git:{}", fixture.baseline_commit),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Overlay,
                filter: ComparisonPresentationFilter {
                    show_unchanged: false,
                    ..ComparisonPresentationFilter::default()
                },
                focused_occurrence_key: None,
            }),
        },
    );
    no_git_app.update();
    assert!(
        no_git_app
            .world()
            .resource::<ComparisonPresentationState>()
            .active_cancel_token
            .is_none(),
        "toggling mode/filter within the same comparison must reuse cached unavailable state without re-materializing Git"
    );
    assert_eq!(
        no_git_app
            .world()
            .resource::<ComparisonPresentationState>()
            .read_model()
            .availability
            .status,
        HistoricalGeometryAvailabilityStatus::Unavailable
    );

    // Directly test worker failure on bogus git commit OID (corrupt/missing revision).
    let result = super::acquisition::ComparisonAcquisitionRuntime::new();
    let cancel_token = Arc::new(AtomicBool::new(false));
    assert!(
        result.submit(super::acquisition::ComparisonAcquisitionRequest {
            comparison_generation: 99,
            stage_generation: 1,
            project_root: fixture.project_root.clone(),
            stage_relative_path: None,
            baseline_revision_id: "git:0000000000000000000000000000000000000000".to_owned(),
            requests: vec![super::filter::BeforeGhostRequest {
                occurrence_key: "occ:v1:0:18:/World/DeletedPump:0:".to_owned(),
                prim_path: "/World/DeletedPump".to_owned(),
                legend_role: ComparisonLegendRole::Deleted,
                ghost_opacity_percent: 38,
                source_revision_id: "git:0000000000000000000000000000000000000000".to_owned(),
            }],
            cancelled: cancel_token,
        })
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got = None;
    while Instant::now() < deadline {
        let mut drained = result.drain_results();
        if let Some(item) = drained.pop() {
            got = Some(item);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let acquired = got.expect("worker returned failure result");
    let reason = acquired
        .global_unavailable_reason
        .expect("corrupt commit must produce explicit unavailable reason");
    assert!(!reason.contains(&fixture.project_root.to_string_lossy().to_string()));
}

#[test]
fn generation_invalidation_discards_stale_acquisition_and_stage_switch_resets_cleanly() {
    let fixture = build_real_git_comparison_project();
    let mut app = build_comparison_test_app(&fixture.project_root, &fixture.scene_path);
    let (moved_valve, moved_valve_mat) = spawn_live_prim(
        &mut app,
        "/World/MovedValve",
        Vec3::new(2.0, 0.0, 5.0),
        Color::srgb(0.2, 0.4, 0.6),
    );
    app.update();

    send_command(
        &mut app,
        "cmp-gen",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                comparison_identity_key: fixture.comparison_identity_key.clone(),
                baseline_revision_id: format!("git:{}", fixture.baseline_commit),
                target_revision_id: format!("git:{}", fixture.target_commit),
                mode: ComparisonPresentationMode::Overlay,
                filter: ComparisonPresentationFilter::default(),
                focused_occurrence_key: None,
            }),
        },
    );
    wait_for_acquisition(&mut app);

    let active_gen = app
        .world()
        .resource::<ComparisonPresentationState>()
        .read_model()
        .generation;
    assert!(active_gen > 0);
    assert_eq!(count_overlay_ghosts(&mut app), 3);

    // Stage switch via product_stage_lifecycle_hooks().on_reset_derived MUST
    // increment generation, clear intent, release leases, despawn ghosts,
    // restore live overrides, and publish inactive ComparisonPresentationChanged.
    let hooks = product_stage_lifecycle_hooks();
    (hooks.on_reset_derived)(app.world_mut(), 2);
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.update();
    app.update();

    {
        let state = app.world().resource::<ComparisonPresentationState>();
        assert!(!state.is_active());
        assert!(state.read_model().generation > active_gen);
        assert_eq!(state.leases.resident_mesh_count(), 0);
        assert_eq!(state.leases.resident_bytes(), 0);
    }
    assert_eq!(count_overlay_ghosts(&mut app), 0);
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(moved_valve)
            .unwrap()
            .0,
        moved_valve_mat
    );

    // Deliver a stale acquisition result from the old generation/stage directly
    // through production `process_acquisition_result` and verify it is discarded!
    let stale_result = ComparisonAcquisitionResult {
        comparison_generation: active_gen,
        stage_generation: 1,
        occurrences: Vec::new(),
        global_unavailable_reason: Some("stale error".to_owned()),
    };
    let accepted =
        app.world_mut()
            .resource_scope(|world, mut state: Mut<ComparisonPresentationState>| {
                let mut meshes = world.resource_mut::<Assets<Mesh>>();
                super::acquisition::process_acquisition_result(
                    &mut state,
                    2,
                    stale_result,
                    &mut meshes,
                )
            });
    assert!(
        !accepted,
        "stale acquisition result from superseded generation must be discarded"
    );
    {
        let state = app.world().resource::<ComparisonPresentationState>();
        assert!(
            state.read_model().availability.missing_reasons.is_empty(),
            "discarded stale error must never pollute active availability"
        );
        assert_eq!(state.leases.resident_mesh_count(), 0);
    }
    assert_eq!(count_overlay_ghosts(&mut app), 0);
    let _ = app
        .world_mut()
        .resource_mut::<ViewportEventOutbox>()
        .take_published();
}
