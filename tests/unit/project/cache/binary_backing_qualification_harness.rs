use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bevy::prelude::{App, Handle};
use openusd::sdf;
use openusd::usd::{PrimPredicate, Stage, TimeCode};
use openusd::vt::Value;
use project_protocol::{
    ProjectActivationCommand, ProjectCommitRequest, ProjectCommitTarget, ProjectStageTarget,
    ProjectWriteTarget,
};
use serde::Serialize;
use tempfile::TempDir;
use usd_bevy::live::{BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, PreparedDocumentSource};
use usd_bevy::{LiveStage, PrimEntities};
use usd_git::{GitRepository, Repository, RevisionId};
use usd_model::SnapshotSource;
use usd_project::{ProjectId, SceneId};
use usd_semantic::{SemanticConfig, SemanticExtractor};
use viewport_protocol::{EditorOperation, ViewportCommand, ViewportEvent};

use super::super::*;
use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
use crate::app::headless::OffscreenTarget;
use crate::cache::SceneCacheStore;
use crate::cache::contract::SceneCacheState;
use crate::cache::hydration::default_project_cache_config_hash;
use crate::cache::warming::ProjectCacheWarmQueue;
use crate::cache::warming::runtime::build_and_publish_managed_scene_cache_generation_with_delta;
use crate::document::stages::activation::ProjectStageActivation;
use crate::project::scene::authoring::scene_path;
use crate::project::service::ProjectApplicationService;
use crate::project::storage::ProjectStorageLayout;
use crate::viewport::stage::{SceneCacheOwnershipContext, StageHandle};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SceneKind {
    GeometryHeavy,
    SmallComposed,
}

impl SceneKind {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::GeometryHeavy => "geometry_heavy",
            Self::SmallComposed => "small_composed",
        }
    }
}

pub(super) fn eligible_profile(min_layer_source_bytes: usize) -> BinaryBackingProfile {
    BinaryBackingProfile {
        policy_version: BINARY_BACKING_POLICY_VERSION,
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        openusd_pin_rev: OPENUSD_QUALIFIED_PIN_REV.to_owned(),
        min_layer_source_bytes,
        allow_dirty_worktree_owned: true,
        allow_historical_materialized_owned: true,
    }
}

pub(super) fn eligible_qual(min_bytes: usize) -> BinaryBackingQualification {
    BinaryBackingQualification::Eligible(eligible_profile(min_bytes))
}

pub(super) fn disabled_qual() -> BinaryBackingQualification {
    BinaryBackingQualification::Disabled {
        policy_version: BINARY_BACKING_POLICY_VERSION,
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        reason: BinaryBackingDisableReason::Unqualified {
            detail: "baseline".to_owned(),
        },
    }
}

pub(super) fn passing_evidence() -> QualificationEvidence {
    QualificationEvidence {
        openusd_pin_rev: OPENUSD_QUALIFIED_PIN_REV.to_owned(),
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        platform_supported: true,
        functional_proofs_complete: true,
        missing_proof_detail: None,
        regression_detail: None,
        comparable_samples: 7,
        baseline_readiness_median_ms: 100.0,
        candidate_readiness_median_ms: 70.0,
        baseline_peak_heap_median_bytes: 1_000_000.0,
        candidate_peak_heap_median_bytes: 750_000.0,
        save_usda_median_ms: 10.0,
        regen_usdc_median_ms: 5.0,
        canonical_usda_total_bytes: 100_000,
        mirror_disk_total_bytes: 80_000,
        candidate_profile: eligible_profile(DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES),
    }
}

fn build_grid_mesh(prefix: &str, idx: usize, side: usize, id_base: usize, z0: f32) -> String {
    let (ds, x0, zo, q) = (
        idx % 2 == 0,
        ((idx % 4) * 8) as f32,
        z0 + ((idx / 4) * 8) as f32,
        side - 1,
    );
    let mut out = format!(
        "    def Mesh \"{prefix}_{idx:02}\" (\n        customData = {{\n            string panelId = \"{prefix}-{idx:02}\"\n            int meshIndex = {idx}\n        }}\n    )\n    {{\n        bool doubleSided = {ds}\n        custom string bim:category = \"Panel\"\n        custom int bim:elementId = {}\n        custom double bim:areaM2 = {:.2}\n        custom token[] bim:tags = [\"grid\", \"quad\"]\n        custom float[] bim:coefficients = [0.5, 1.0, 1.5]\n        point3f[] points = [",
        id_base + idx,
        (q as f64) * 0.25 * (q as f64) * 0.25
    );
    for r in 0..side {
        for c in 0..side {
            if r + c > 0 {
                out.push_str(", ");
            }
            let y = ((r + c + idx) % 4) as f32 * 0.125;
            let _ = write!(
                &mut out,
                "({}, {y}, {})",
                x0 + c as f32 * 0.25,
                zo + r as f32 * 0.25
            );
        }
    }
    out.push_str("]\n        int[] faceVertexCounts = [");
    for i in 0..(q * q) {
        out.push_str(if i > 0 { ", 4" } else { "4" });
    }
    out.push_str("]\n        int[] faceVertexIndices = [");
    for r in 0..q {
        for c in 0..q {
            if r + c > 0 {
                out.push_str(", ");
            }
            let v = r * side + c;
            let _ = write!(&mut out, "{v}, {}, {}, {}", v + 1, v + side + 1, v + side);
        }
    }
    let ny: f32 = if ds { 1.0 } else { -1.0 };
    out.push_str("]\n        normal3f[] normals = [");
    for i in 0..(side * side) {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(&mut out, "(0, {ny}, 0)");
    }
    out.push_str("]\n    }\n");
    out
}

pub(super) fn write_scene_layers(
    scene_path: &Path,
    id: SceneId,
    kind: SceneKind,
    extra: &str,
) -> Result<Vec<PathBuf>> {
    let dir = scene_path.parent().context("scene parent")?;
    let (n1, b1, n2, b2, root) = match kind {
        SceneKind::GeometryHeavy => {
            let mut g = String::from(
                "#usda 1.0\n(\n    defaultPrim = \"GeometryRoot\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\ndef Xform \"GeometryRoot\" (\n    prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n    customData = {\n        string bundle = \"dense_panels\"\n        int meshCount = 16\n    }\n)\n{\n    token ui:displayName = \"Dense Panel Array\"\n    custom string bim:category = \"Roof Cladding\"\n",
            );
            for i in 0..16 {
                g.push_str(&build_grid_mesh("Mesh", i, 25, 10_000, 0.0));
            }
            g.push_str("}\n");
            let mut d = String::from(
                "#usda 1.0\n(\n    defaultPrim = \"DetailGeometryRoot\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\ndef Xform \"DetailGeometryRoot\" (\n    prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n    customData = {\n        string bundle = \"detail_panels\"\n        int meshCount = 4\n    }\n)\n{\n    token ui:displayName = \"Detail Panel Array\"\n    custom string bim:category = \"Fascia Trim\"\n",
            );
            for i in 0..4 {
                d.push_str(&build_grid_mesh("DetailMesh", i, 16, 20_000, 40.0));
            }
            d.push_str("}\n");
            let r = format!(
                "#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n    timeCodesPerSecond = 24\n    startTimeCode = 0\n    endTimeCode = 24\n)\n\ndef Xform \"SceneRoot\" (\n    prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n    customData = {{\n        int \"usdhub:schemaVersion\" = 2\n        string \"usdhub:sceneId\" = \"{id}\"\n        string project = \"geometry_heavy\"\n    }}\n)\n{{\n    token ui:displayName = \"Geometry World\"\n    custom string bim:site = \"South Yard\"\n    custom int bim:zoneId = 7\n    custom double bim:spanMeters = 32.0\n    custom token[] bim:tags = [\"cladding\", \"dense\"]\n    custom float[] bim:weights = [1.0, 2.5, 4.0]\n    rel bim:primaryMesh = </SceneRoot/Geometry/Mesh_00>\n{extra}    def Xform \"Geometry\" (prepend references = @./geometry.usda@) {{\n        double3 xformOp:translate.timeSamples = {{\n            0: (0, 0, 0),\n            12: (1.5, 0.5, 0),\n            24: (3, 0, 0),\n        }}\n        uniform token[] xformOpOrder = [\"xformOp:translate\"]\n    }}\n    def Xform \"DetailGeometry\" (\n        prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n        prepend payload = @./detail_geometry.usda@\n        prepend variantSets = [\"lod\"]\n        variants = {{\n            string lod = \"high\"\n        }}\n    ) {{\n        token ui:displayName = \"Detail Geometry\"\n        variantSet \"lod\" = {{\n            \"low\" {{\n                custom string bim:detailTier = \"low\"\n                custom double bim:toleranceMm = 8.0\n            }}\n            \"high\" {{\n                custom string bim:detailTier = \"high\"\n                custom double bim:toleranceMm = 1.0\n            }}\n        }}\n    }}\n}}\n"
            );
            ("geometry.usda", g, "detail_geometry.usda", d, r)
        }
        SceneKind::SmallComposed => {
            let a = "#usda 1.0\n(\n    defaultPrim = \"AssemblyRoot\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\ndef Xform \"AssemblyRoot\" (\n    prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n    customData = {\n        string assemblyCode = \"ASM-100\"\n    }\n)\n{\n    token ui:displayName = \"Structural Frame\"\n    custom string bim:category = \"Structural Framing\"\n    def Mesh \"ColumnMesh\" {\n        bool doubleSided = true\n        custom int bim:elementId = 101\n        custom double bim:lengthM = 4.25\n        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 4, 0), (0, 4, 0)]\n        int[] faceVertexCounts = [4]\n        int[] faceVertexIndices = [0, 1, 2, 3]\n        normal3f[] normals = [(0, 0, 1), (0, 0, 1), (0, 0, 1), (0, 0, 1)]\n    }\n}\n".to_owned();
            let d = "#usda 1.0\n(\n    defaultPrim = \"DetailRoot\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\ndef Xform \"DetailRoot\" (\n    prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n    customData = {\n        string detailCode = \"DET-200\"\n    }\n)\n{\n    token ui:displayName = \"Curtain Wall Panel\"\n    def Mesh \"GlazingPanel\" {\n        bool doubleSided = false\n        custom string bim:glazing = \"Triple Low-E\"\n        custom float custom:thermalIndex = 0.25\n        custom float custom:thermalIndex.timeSamples = {\n            0: 0.25,\n            12: 0.5,\n            24: 1.0,\n        }\n        point3f[] points = [(0, 0, 0), (2, 0, 0), (2, 3, 0), (0, 3, 0)]\n        int[] faceVertexCounts = [4]\n        int[] faceVertexIndices = [0, 1, 2, 3]\n        normal3f[] normals = [(0, 0, 1), (0, 0, 1), (0, 0, 1), (0, 0, 1)]\n    }\n}\n".to_owned();
            let r = format!(
                "#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n    timeCodesPerSecond = 24\n    startTimeCode = 0\n    endTimeCode = 24\n)\n\ndef Xform \"SceneRoot\" (\n    prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n    customData = {{\n        int \"usdhub:schemaVersion\" = 2\n        string \"usdhub:sceneId\" = \"{id}\"\n        string project = \"small_composed\"\n    }}\n)\n{{\n    token ui:displayName = \"Project World\"\n    custom string bim:site = \"North Campus\"\n    custom int bim:floorCount = 5\n    custom double bim:grossAreaM2 = 1250.5\n    custom token[] bim:disciplines = [\"structure\", \"architecture\"]\n    custom float[] bim:elevations = [0.0, 3.5, 7.0, 10.5]\n    rel bim:linkedAssembly = </SceneRoot/Assembly>\n{extra}    def Xform \"Assembly\" (\n        prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n        prepend references = @./assembly.usda@\n    ) {{\n        token ui:displayName = \"Main Frame\"\n        double3 xformOp:translate.timeSamples = {{\n            0: (0, 0, 0),\n            12: (2.5, 1.25, 0),\n            24: (5, 0, 0),\n        }}\n        uniform token[] xformOpOrder = [\"xformOp:translate\"]\n    }}\n    def Xform \"DetailNode\" (\n        prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n        prepend payload = @./detail_payload.usda@\n        prepend variantSets = [\"lod\"]\n        variants = {{\n            string lod = \"high\"\n        }}\n    ) {{\n        token ui:displayName = \"Detail Assembly\"\n        custom string bim:discipline = \"Architectural\"\n        variantSet \"lod\" = {{\n            \"low\" {{\n                custom string bim:detailTier = \"low\"\n                custom double bim:toleranceMm = 10.0\n            }}\n            \"high\" {{\n                custom string bim:detailTier = \"high\"\n                custom double bim:toleranceMm = 1.5\n            }}\n        }}\n    }}\n}}\n"
            );
            ("assembly.usda", a, "detail_payload.usda", d, r)
        }
    };
    let (p1, p2) = (dir.join(n1), dir.join(n2));
    fs::write(&p1, b1.as_bytes())?;
    fs::write(&p2, b2.as_bytes())?;
    fs::write(scene_path, root.as_bytes())?;
    Ok(vec![scene_path.to_path_buf(), p1, p2])
}

pub(super) struct ManagedFixture {
    _tempdir: TempDir,
    pub(super) service: ProjectApplicationService,
    pub(super) project_id: ProjectId,
    pub(super) project_root: PathBuf,
    pub(super) scene_id: SceneId,
    pub(super) scene_path: PathBuf,
    pub(super) layer_paths: Vec<PathBuf>,
    pub(super) kind: SceneKind,
}

impl ManagedFixture {
    pub(super) fn create(name: &str, kind: SceneKind) -> Result<Self> {
        let tempdir = tempfile::tempdir()?;
        let parent = tempdir.path().join("projects");
        fs::create_dir(&parent)?;
        let mut service = ProjectApplicationService::open(tempdir.path().join("workspace.json"))
            .map_err(|e| anyhow!("{e:?}"))?;
        let proj = service
            .create_project(&parent, name)
            .map_err(|e| anyhow!("{e:?}"))?;
        let scene = service
            .create_scene(
                proj.id,
                ProjectWriteTarget::Project(proj.id),
                "PrimaryScene",
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let root = parent.join(name);
        let sp = scene_path(&root, scene.scene_id);
        assert!(service.wait_for_cache_idle(&root));
        let layers = write_scene_layers(&sp, scene.scene_id, kind, "")?;
        let mut f = Self {
            _tempdir: tempdir,
            service,
            project_id: proj.id,
            project_root: root,
            scene_id: scene.scene_id,
            scene_path: sp,
            layer_paths: layers,
            kind,
        };
        f.commit("Initial baseline")?;
        Ok(f)
    }

    /// Copies canonical Project files (excluding `.usdhub/cache/`) into a fresh
    /// directory and imports it with an idle service so each clone starts with
    /// clean cache state and valid directory-local paths.
    pub(super) fn clone_canonical(&self, name: &str) -> Result<Self> {
        let tempdir = tempfile::tempdir()?;
        let root = tempdir.path().join(name);
        copy_canonical_project_dir(&self.project_root, &self.project_root, &root)?;
        let mut service = ProjectApplicationService::open(tempdir.path().join("workspace.json"))
            .map_err(|e| anyhow!("{e:?}"))?;
        service.cache_warm.shutdown_without_waiting();
        let insp = service
            .inspect_project(&root)
            .map_err(|e| anyhow!("{e:?}"))?;
        let sum = service
            .import_project(&root, &insp)
            .map_err(|e| anyhow!("{e:?}"))?;
        let layers = self
            .layer_paths
            .iter()
            .map(|p| Ok(root.join(p.strip_prefix(&self.project_root)?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            _tempdir: tempdir,
            service,
            project_id: sum.id,
            scene_path: scene_path(&root, self.scene_id),
            project_root: root,
            scene_id: self.scene_id,
            layer_paths: layers,
            kind: self.kind,
        })
    }

    pub(super) fn commit(&mut self, msg: &str) -> Result<RevisionId> {
        let req = ProjectCommitRequest {
            project_id: self.project_id,
            target: ProjectCommitTarget::Project,
            message: msg.to_owned(),
        };
        let r = self.service.commit(req).map_err(|e| anyhow!("{e:?}"))?;
        assert!(self.service.wait_for_cache_idle(&self.project_root));
        Ok(RevisionId::new(r.revision.id))
    }

    pub(super) fn warm(&self, qual: &BinaryBackingQualification) -> Result<f64> {
        let t0 = Instant::now();
        let store = SceneCacheStore::new(&self.project_root);
        let _ = store.advance_generation(self.scene_id, default_project_cache_config_hash())?;
        let mut desc = store
            .load_descriptor(self.scene_id)?
            .context("descriptor")?;
        desc.state = SceneCacheState::Ready;
        let res = build_and_publish_managed_scene_cache_generation_with_delta(
            &self.project_root,
            &desc,
            None,
            qual,
        )?;
        ensure!(res.is_some(), "managed scene cache build returned None");
        Ok(t0.elapsed().as_secs_f64() * 1_000.0)
    }

    pub(super) fn open(
        &self,
        generation: u64,
        src: Option<PreparedDocumentSource>,
        qual: &BinaryBackingQualification,
    ) -> Result<LiveStage> {
        let target_id = ProjectStageTarget::Scene(self.scene_id);
        let cmd = ProjectActivationCommand::new(
            format!("q-{generation}"),
            generation,
            self.project_id,
            target_id.clone(),
        );
        let tgt = self
            .service
            .resolve_stage_activation(self.project_id, target_id)
            .map_err(|e| anyhow!("{e:?}"))?
            .context("target")?;
        let act = ProjectStageActivation::open_with_prepared_source(&cmd, tgt, src, qual)
            .map_err(|e| anyhow!("{e}"))?;
        Ok(act.into_live_stage())
    }

    pub(super) fn digests(&self) -> Result<BTreeMap<String, (u64, String)>> {
        let mut m = BTreeMap::new();
        for p in &self.layer_paths {
            let b = fs::read(p)?;
            let k = p
                .strip_prefix(&self.project_root)?
                .to_string_lossy()
                .replace('\\', "/");
            m.insert(k, (b.len() as u64, blake3::hash(&b).to_hex().to_string()));
        }
        Ok(m)
    }

    pub(super) fn canonical_bytes(&self) -> Result<u64> {
        self.layer_paths
            .iter()
            .try_fold(0u64, |acc, p| Ok(acc + fs::metadata(p)?.len()))
    }

    pub(super) fn mirror_disk_bytes(&self) -> Result<u64> {
        let layout = ProjectStorageLayout::new(&self.project_root);
        let (mut total, mut blobs, mut jsons) = (0u64, BTreeSet::new(), Vec::new());
        if layout.cache_layer_mirrors_dir().is_dir() {
            for e in fs::read_dir(layout.cache_layer_mirrors_dir())? {
                let p = e?.path();
                if p.is_file() {
                    jsons.push(p);
                }
            }
        }
        let sidecar = layout.scene_cache_binary_mirrors_path(self.scene_id);
        if sidecar.is_file() {
            jsons.push(sidecar);
        }
        for path in jsons {
            let bytes = fs::read(&path)?;
            total += bytes.len() as u64;
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(id) = v.get("blob_id").and_then(serde_json::Value::as_str) {
                    blobs.insert(id.to_owned());
                }
                if let Some(ls) = v.get("layers").and_then(serde_json::Value::as_object) {
                    for e in ls.values() {
                        if let Some(id) = e.get("blob_id").and_then(serde_json::Value::as_str) {
                            blobs.insert(id.to_owned());
                        }
                    }
                }
            }
        }
        for id in blobs.into_iter().filter(|id| id.len() == 64) {
            let p = layout
                .shared_cache_objects_dir()
                .join(&id[..2])
                .join(format!("{id}.blob"));
            if p.is_file() {
                total += fs::metadata(&p)?.len();
            }
        }
        Ok(total)
    }
}

impl Drop for ManagedFixture {
    fn drop(&mut self) {
        let _ = self.service.wait_for_cache_idle(&self.project_root);
        self.service.cache_warm.shutdown_without_waiting();
    }
}

fn copy_canonical_project_dir(src_root: &Path, src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let sp = e.path();
        let rel = sp
            .strip_prefix(src_root)?
            .to_string_lossy()
            .replace('\\', "/");
        if rel == ".usdhub/cache" || rel.starts_with(".usdhub/cache/") {
            continue;
        }
        let dp = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_canonical_project_dir(src_root, &sp, &dp)?;
        } else if e.file_type()?.is_file() {
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

pub(super) struct EditorHarness {
    pub(super) app: App,
    schedule: bevy::ecs::schedule::Schedule,
}

impl EditorHarness {
    pub(super) fn new(offscreen: bool) -> Self {
        let mut app = App::new();
        let schedule = crate::api::test_harness::cached_playback_command_schedule(&mut app);
        app.world_mut().insert_resource(PrimEntities::default());
        if offscreen {
            app.world_mut().insert_resource(OffscreenTarget {
                image_handle: Handle::default(),
                width: 1280,
                height: 720,
                generation: 1,
            });
        }
        Self { app, schedule }
    }

    pub(super) fn with_live(f: &ManagedFixture, live: LiveStage) -> Self {
        let mut h = Self::new(false);
        h.app.world_mut().insert_non_send(live);
        h.app.world_mut().insert_resource(StageHandle {
            path: f.scene_path.clone(),
            error: None,
        });
        h.app
            .world_mut()
            .insert_resource(SceneCacheOwnershipContext {
                project_root: f.project_root.clone(),
                scene_id: f.scene_id,
                config_hash: default_project_cache_config_hash(),
            });
        h
    }

    pub(super) fn send(&mut self, cmd: ViewportCommand) -> ViewportEvent {
        let id = self
            .app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(cmd);
        self.schedule.run(self.app.world_mut());
        let ev = self
            .app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("event");
        assert_eq!(ev.request_id.as_deref(), Some(id.as_str()));
        ev.event
    }

    pub(super) fn define_prim(&mut self, path: &str) {
        let ev = self.send(ViewportCommand::DefinePrim {
            path: path.to_owned(),
            type_name: "Xform".to_owned(),
        });
        assert!(
            matches!(
                ev,
                ViewportEvent::EditorCommandCompleted {
                    operation: EditorOperation::DefinePrim,
                    ..
                }
            ),
            "{ev:?}"
        );
    }

    pub(super) fn save(&mut self, q: &ProjectCacheWarmQueue) -> Result<()> {
        crate::api::save_owner_document(self.app.world_mut(), q)
    }

    pub(super) fn live(&self) -> &LiveStage {
        self.app.world().get_non_send::<LiveStage>().expect("live")
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct StageParity {
    pub(super) prim_count: usize,
    mesh_count: usize,
    total_vertices: usize,
    total_faces: usize,
    total_indices: usize,
    total_normals: usize,
    bim_property_count: usize,
    variant_selections: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

pub(super) fn inspect_stage(stage: &Stage) -> Result<(StageParity, f64, f64)> {
    let (cfg, abs_root, t0) = (
        SemanticConfig::default(),
        sdf::Path::abs_root(),
        Instant::now(),
    );
    let mut paths = Vec::new();
    stage.traverse(PrimPredicate::ALL, |p| {
        if *p != abs_root {
            paths.push(p.clone());
        }
    })?;
    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let (mut meshes, mut bim_props, mut variants) = (Vec::new(), 0usize, BTreeMap::new());
    for p in &paths {
        let prim = stage.prim(p.clone())?;
        if prim
            .type_name()?
            .as_ref()
            .is_some_and(|t| t.as_str() == "Mesh")
        {
            meshes.push(p.clone());
        }
        bim_props += usd_semantic::extract_metadata(stage, p, &cfg)?.1.len();
        let sets = prim.variant_sets().names()?;
        if !sets.is_empty() {
            let mut sel = BTreeMap::new();
            for s in sets {
                sel.insert(s.clone(), prim.variant_sets().get(&s).selection()?);
            }
            variants.insert(p.to_string(), sel);
        }
    }
    let hier_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let (t1, mut v, mut f, mut idx, mut n) = (Instant::now(), 0, 0, 0, 0);
    for p in &meshes {
        let prim = stage.prim(p.clone())?;
        let Some(Value::Vec3fVec(pts)) = prim.attribute("points").get::<Value>()? else {
            bail!("{p}: pts");
        };
        let Some(Value::IntVec(fvc)) = prim.attribute("faceVertexCounts").get::<Value>()? else {
            bail!("{p}: fvc");
        };
        let Some(Value::IntVec(fvi)) = prim.attribute("faceVertexIndices").get::<Value>()? else {
            bail!("{p}: fvi");
        };
        let Some(Value::Vec3fVec(nrm)) = prim.attribute("normals").get::<Value>()? else {
            bail!("{p}: nrm");
        };
        (v, f, idx, n) = (v + pts.len(), f + fvc.len(), idx + fvi.len(), n + nrm.len());
    }
    let parity = StageParity {
        prim_count: paths.len(),
        mesh_count: meshes.len(),
        total_vertices: v,
        total_faces: f,
        total_indices: idx,
        total_normals: n,
        bim_property_count: bim_props,
        variant_selections: variants,
    };
    Ok((parity, hier_ms, t1.elapsed().as_secs_f64() * 1_000.0))
}

pub(super) fn paused_queue(q: BinaryBackingQualification) -> ProjectCacheWarmQueue {
    let queue = ProjectCacheWarmQueue::new(q);
    queue.shutdown_without_waiting();
    queue
}

pub(super) fn has_layer(admitted: &BTreeSet<PathBuf>, canon: &Path) -> bool {
    admitted
        .iter()
        .any(|p| fs::canonicalize(p).ok().as_deref() == Some(canon) || p == canon)
}

pub(super) fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8")
}

pub(super) fn assert_git_excludes_cache(root: &Path) -> Result<()> {
    assert!(!Repository::open(root)?.has_tracked_path_prefix(".usdhub/cache")?);
    for line in run_git(root, &["status", "--porcelain"]).lines() {
        assert!(
            !line.replace('\\', "/").contains(".usdhub/cache"),
            "cache in git status: {line}"
        );
    }
    Ok(())
}

pub(super) fn assert_semantic_categories_intact(stage: &Stage) -> Result<()> {
    let root = stage.prim("/SceneRoot")?;
    assert!(root.metadata::<Value>("customData")?.is_some());
    assert_eq!(
        root.attribute("bim:site").get::<String>()?.as_deref(),
        Some("North Campus")
    );
    assert_eq!(root.attribute("bim:floorCount").get::<i32>()?, Some(5));
    assert_eq!(
        root.attribute("bim:grossAreaM2").get::<f64>()?,
        Some(1250.5)
    );
    assert!(root.attribute("bim:disciplines").get::<Value>()?.is_some());
    assert!(root.attribute("bim:elevations").get::<Value>()?.is_some());
    assert!(root.attribute("ui:displayName").get::<Value>()?.is_some());
    let rel = root
        .relationships()?
        .into_iter()
        .find(|r| r.name() == "bim:linkedAssembly")
        .context("rel")?;
    assert_eq!(rel.targets()?, vec![sdf::path("/SceneRoot/Assembly")?]);

    let tr = stage
        .prim("/SceneRoot/Assembly")?
        .attribute("xformOp:translate");
    assert_eq!(tr.time_samples()?.map(|s| s.len()), Some(3));
    assert!(tr.get_at::<Value>(TimeCode::new(12.0))?.is_some());

    let det = stage.prim("/SceneRoot/DetailNode")?;
    assert_eq!(
        det.variant_sets().get("lod").selection()?.as_deref(),
        Some("high")
    );
    assert_eq!(
        det.attribute("bim:detailTier").get::<String>()?.as_deref(),
        Some("high")
    );
    let glz = stage.prim("/SceneRoot/DetailNode/GlazingPanel")?;
    assert!(glz.attribute("points").get::<Value>()?.is_some());
    assert_eq!(
        glz.attribute("custom:thermalIndex")
            .time_samples()?
            .map(|s| s.len()),
        Some(3)
    );

    let snap = SemanticExtractor::new(SemanticConfig::default()).extract(
        stage,
        SnapshotSource::Working {
            session: "qualification".to_owned(),
            live_revision: 0,
        },
    )?;
    assert!(snap.entities.len() >= 5);
    Ok(())
}
