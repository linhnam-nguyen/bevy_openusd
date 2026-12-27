use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use openusd::usd::Stage;
use usd_git::GitRepository;
use usd_model::{
    EngineeringEntityKey, EngineeringRole, HashDigest, OccurrenceEngineeringBinding,
    RuntimeOccurrenceRef, SourceDocumentScope,
};
use usd_project::{ModelId, SceneMemberId};
use usd_semantic::{DerivedExtractionInput, ProfileRegistry, SemanticConfig, SemanticExtractor};

use super::{
    compute_portable_stage_source_proof_hash, match_stage_engineering_profile,
    regenerate_git_snapshot, resolve_project_layer_source_scopes,
};

fn git(repository: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(repository)
        .args(args)
        .output()
        .expect("git should be installed for the regeneration test");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn materialized_git_revision_regenerates_a_snapshot() {
    let repository_dir = tempfile::tempdir().expect("repository tempdir should create");
    git(repository_dir.path(), &["init"]);
    git(
        repository_dir.path(),
        &["config", "user.name", "USDHub Tests"],
    );
    git(
        repository_dir.path(),
        &["config", "user.email", "tests@usdhub.invalid"],
    );
    fs::write(
        repository_dir.path().join("model.usda"),
        usd_support::MODEL_USDA,
    )
    .expect("USD fixture should write");
    git(repository_dir.path(), &["add", "model.usda"]);
    git(repository_dir.path(), &["commit", "-m", "initial"]);

    let repository = usd_git::Repository::open(repository_dir.path()).expect("repository opens");
    let revision = repository
        .head()
        .expect("HEAD resolves")
        .expect("HEAD exists");
    let destination = tempfile::tempdir().expect("materialization tempdir should create");
    let snapshot = regenerate_git_snapshot(
        repository_dir.path(),
        revision.id(),
        destination.path().join("tree").as_path(),
        Path::new("model.usda"),
        usd_semantic::SemanticConfig::default(),
    )
    .expect("materialized stage should regenerate");

    assert_eq!(
        snapshot.source,
        usd_model::SnapshotSource::GitCommit {
            oid: revision.id().to_string()
        }
    );
    assert!(!snapshot.entities.is_empty());
}

#[test]
fn scene_member_paths_bridge_preserves_many_to_many_refs_and_distinct_identities() {
    let member_a = SceneMemberId::new_v4();
    let member_b = SceneMemberId::new_v4();

    let dir = tempfile::tempdir().expect("tempdir creates");
    let stage_path = dir.path().join("scene_placements.usda");
    let member_a_path = crate::project::scene::authoring::scene_member_path(member_a);
    let member_b_path = crate::project::scene::authoring::scene_member_path(member_b);
    let member_a_name = member_a_path.rsplit('/').next().expect("member A name");
    let member_b_name = member_b_path.rsplit('/').next().expect("member B name");

    // Two identical render meshes placed under two Scene members with distinct verified native IDs.
    let usda = format!(
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "SceneRoot"
{{
    def Xform "{member_a_name}"
    {{
        def Mesh "IdenticalBox" (
            customData = {{
                dictionary nemeton = {{
                    string source = "revit"
                    string role = "instance"
                    string id = "box-instance-a"
                }}
            }}
        )
        {{
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        }}
    }}

    def Xform "{member_b_name}"
    {{
        double3 xformOp:translate = (10, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]

        def Mesh "IdenticalBox" (
            customData = {{
                dictionary nemeton = {{
                    string source = "revit"
                    string role = "instance"
                    string id = "box-instance-b"
                }}
            }}
        )
        {{
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        }}
    }}
}}
"#
    );
    fs::write(&stage_path, &usda).expect("scene stage writes");
    let stage = Stage::open(&stage_path.to_string_lossy()).expect("scene stage opens");

    let scope = SourceDocumentScope::try_new("scene:placements").expect("valid scope");
    let input = DerivedExtractionInput {
        source_scope: scope.clone(),
        source_proof_hash: HashDigest::new(*blake3::hash(usda.as_bytes()).as_bytes()),
        revision_id: "git:placements-1".to_owned(),
        is_dirty_working: false,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: Some(dir.path().to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: vec![
            (member_a.to_string(), member_a_path.clone()),
            (member_b.to_string(), member_b_path.clone()),
        ],
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived = SemanticExtractor::new(SemanticConfig::default())
        .extract_derived_index(&stage, &input)
        .expect("derived index extracts");

    let box_a_path = format!("{member_a_path}/IdenticalBox");
    let box_b_path = format!("{member_b_path}/IdenticalBox");

    let member_a_ref = RuntimeOccurrenceRef::SceneMember {
        member_id: member_a.to_string(),
        local_prim_path: "/IdenticalBox".to_owned(),
    };
    let member_b_ref = RuntimeOccurrenceRef::SceneMember {
        member_id: member_b.to_string(),
        local_prim_path: "/IdenticalBox".to_owned(),
    };
    let occ_a = derived
        .physical_occurrences
        .values()
        .find(|record| record.runtime_occurrences.contains(&member_a_ref))
        .expect("occurrence A resolves by SceneMember ref");
    let occ_b = derived
        .physical_occurrences
        .values()
        .find(|record| record.runtime_occurrences.contains(&member_b_ref))
        .expect("occurrence B resolves by SceneMember ref");

    assert_eq!(occ_a.prim_path, box_a_path);
    assert_eq!(occ_b.prim_path, box_b_path);
    assert!(
        occ_a
            .runtime_occurrences
            .contains(&RuntimeOccurrenceRef::PrimPath {
                prim_path: box_a_path,
            })
    );
    assert!(
        occ_a
            .runtime_occurrences
            .contains(&RuntimeOccurrenceRef::SceneMember {
                member_id: member_a.to_string(),
                local_prim_path: "/IdenticalBox".to_owned(),
            })
    );
    assert_eq!(
        occ_a.geometry.as_ref().map(|geom| geom.shape_hash),
        occ_b.geometry.as_ref().map(|geom| geom.shape_hash),
        "test fixture meshes must share identical render geometry digest"
    );

    let key_a = EngineeringEntityKey::try_new(
        scope.clone(),
        "revit",
        EngineeringRole::Instance,
        "box-instance-a",
    )
    .unwrap();
    let key_b =
        EngineeringEntityKey::try_new(scope, "revit", EngineeringRole::Instance, "box-instance-b")
            .unwrap();
    assert_ne!(key_a, key_b);
    assert_eq!(
        occ_a.binding,
        OccurrenceEngineeringBinding::VerifiedInstance { key: key_a }
    );
    assert_eq!(
        occ_b.binding,
        OccurrenceEngineeringBinding::VerifiedInstance { key: key_b }
    );
}

#[test]
fn match_stage_engineering_profile_loads_untraversed_refs_and_fails_closed_on_conflicts_and_disabled_capability()
 {
    let builtin_registry = ProfileRegistry::load_builtin().expect("builtin profiles load");

    // 1. Freshly opened UNTRAVERSED Scene referencing a nested Revit model layer.
    let dir = tempfile::tempdir().expect("tempdir creates");
    let model_dir = dir.path().join("imports").join("models").join("m1");
    fs::create_dir_all(&model_dir).expect("model dir creates");
    let revit_model = model_dir.join("building.usda");
    fs::write(
        &revit_model,
        r#"#usda 1.0
(
    defaultPrim = "Root"
    customLayerData = {
        string creator = "hoops_cad_converter 2025.1"
    }
)
def Xform "Root" {}
"#,
    )
    .expect("revit model writes");

    let scene_path = dir.path().join("scene.usda");
    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
)
def Xform "SceneRoot"
{
    def Xform "MemberA" (
        prepend references = @./imports/models/m1/building.usda@
    )
    {
    }
}
"#,
    )
    .expect("scene writes");

    let untraversed_stage = Stage::open(&scene_path.to_string_lossy()).expect("scene opens");
    let matched = match_stage_engineering_profile(&untraversed_stage, &builtin_registry)
        .expect("untraversed scene must load and match referenced revit_hoops_cad layer");
    assert_eq!(matched.profile().profile_id, "revit_hoops_cad");

    // 2. Cross-layer conflicting profiles (root matches revit_hoops_cad, ref matches revit_omni_plugin_203).
    let omni_model = model_dir.join("omni.usda");
    fs::write(
        &omni_model,
        r#"#usda 1.0
(
    defaultPrim = "Root"
    customLayerData = {
        string creator = "Autodesk Revit / RevitOmniPlugin 203.1.0"
    }
)
def Xform "Root" {}
"#,
    )
    .expect("omni model writes");
    let conflict_scene = dir.path().join("conflict_scene.usda");
    fs::write(
        &conflict_scene,
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    customLayerData = {
        string creator = "hoops_cad_converter 2025.1"
    }
)
def Xform "SceneRoot"
{
    def Xform "MemberOmni" (
        prepend references = @./imports/models/m1/omni.usda@
    )
    {
    }
}
"#,
    )
    .expect("conflict scene writes");
    let conflict_stage =
        Stage::open(&conflict_scene.to_string_lossy()).expect("conflict scene opens");
    assert!(
        match_stage_engineering_profile(&conflict_stage, &builtin_registry).is_none(),
        "conflicting root and referenced profiles must fail closed to None"
    );

    let profile_json = |profile_id: &str, creator_contains: &str, eng_identity: bool| {
        format!(
            r#"{{
                "schema_version": 1,
                "profile_id": "{profile_id}",
                "profile_version": "1.0.0",
                "source_system": "revit",
                "selector": {{
                    "layer_creator_prefix": null,
                    "layer_creator_contains": "{creator_contains}",
                    "required_source_extensions": []
                }},
                "boundary": {{
                    "allowed_specifiers": ["def"],
                    "allowed_prim_types": ["Xform"],
                    "allowed_kinds": ["component"],
                    "allow_nested_identified_prims": true
                }},
                "exclusions": {{
                    "excluded_path_segments": ["Prototypes"],
                    "exclude_prototype_subtrees": true,
                    "exclude_non_owned_layers": true
                }},
                "identity": {{
                    "instance_id_attribute": "BIM:UniqueId",
                    "instance_id_source": "revit_unique_id",
                    "allowed_value_types": ["string"],
                    "display_name_attribute": null
                }},
                "type_mapping": null,
                "classification": {{
                    "category_attribute": null,
                    "family_name_attribute": null,
                    "type_name_attribute": null
                }},
                "normalization": {{
                    "permit_safe_sibling_sort": true
                }},
                "capabilities": {{
                    "engineering_identity": {eng_identity},
                    "bim_classification": true
                }},
                "conflict_policy": {{
                    "duplicate_id": "fail_closed",
                    "existing_nemeton_namespace": "idempotent_if_equal_else_fail_closed"
                }}
            }}"#
        )
    };

    // 3. Single-layer AmbiguousProfileMatch on root must NOT fall through to a weaker single-matching layer.
    let ambig_profiles_dir = dir.path().join("ambig_profiles");
    fs::create_dir_all(&ambig_profiles_dir).expect("ambig profiles dir creates");
    fs::write(
        ambig_profiles_dir.join("profile_a.json"),
        profile_json("ambig_alpha", "SharedConverter", true),
    )
    .expect("profile_a writes");
    fs::write(
        ambig_profiles_dir.join("profile_b.json"),
        profile_json("ambig_beta", "SharedConverter", true),
    )
    .expect("profile_b writes");
    fs::write(
        ambig_profiles_dir.join("profile_c.json"),
        profile_json("unique_gamma", "UniqueGammaExporter", true),
    )
    .expect("profile_c writes");
    let ambig_registry =
        ProfileRegistry::load_from_directory(&ambig_profiles_dir).expect("ambig registry loads");

    let gamma_model = model_dir.join("gamma.usda");
    fs::write(
        &gamma_model,
        r#"#usda 1.0
(
    defaultPrim = "Root"
    customLayerData = {
        string creator = "UniqueGammaExporter 2.0"
    }
)
def Xform "Root" {}
"#,
    )
    .expect("gamma model writes");
    let ambig_scene = dir.path().join("ambig_scene.usda");
    fs::write(
        &ambig_scene,
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    customLayerData = {
        string creator = "SharedConverter 9.0"
    }
)
def Xform "SceneRoot"
{
    def Xform "MemberGamma" (
        prepend references = @./imports/models/m1/gamma.usda@
    )
    {
    }
}
"#,
    )
    .expect("ambig scene writes");
    let ambig_stage = Stage::open(&ambig_scene.to_string_lossy()).expect("ambig scene opens");
    assert!(
        match_stage_engineering_profile(&ambig_stage, &ambig_registry).is_none(),
        "single-layer ambiguous profile match must fail closed and never fall through to weaker layer"
    );

    // 4. Profile with capabilities.engineering_identity = false must be rejected.
    let disabled_profiles_dir = dir.path().join("disabled_profiles");
    fs::create_dir_all(&disabled_profiles_dir).expect("disabled profiles dir creates");
    fs::write(
        disabled_profiles_dir.join("disabled.json"),
        profile_json("disabled_eng_id", "UniqueGammaExporter", false),
    )
    .expect("disabled profile writes");
    let disabled_registry = ProfileRegistry::load_from_directory(&disabled_profiles_dir)
        .expect("disabled registry loads");
    let gamma_stage = Stage::open(&gamma_model.to_string_lossy()).expect("gamma stage opens");
    assert!(
        match_stage_engineering_profile(&gamma_stage, &disabled_registry).is_none(),
        "profile with engineering_identity=false must not match for engineering extraction"
    );
}

#[test]
fn resolve_project_layer_source_scopes_isolates_federated_models_and_shares_repeated_model() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let project_root = dir.path().join("project");
    let model_a_id = ModelId::new_v4();
    let model_b_id = ModelId::new_v4();
    let member_a1 = SceneMemberId::new_v4();
    let member_a2 = SceneMemberId::new_v4();
    let member_b1 = SceneMemberId::new_v4();

    let scenes_dir = project_root.join("scenes");
    let model_a_dir = project_root.join("models").join("model_a");
    let model_b_dir = project_root.join("models").join("model_b");
    let import_a_dir = project_root
        .join("imports")
        .join("models")
        .join(model_a_id.to_string());
    let import_b_dir = project_root
        .join("imports")
        .join("models")
        .join(model_b_id.to_string());
    for folder in [
        &scenes_dir,
        &model_a_dir,
        &model_b_dir,
        &import_a_dir,
        &import_b_dir,
    ] {
        fs::create_dir_all(folder).expect("project subdir creates");
    }

    // Both distinct models author the EXACT SAME native ID "LEVEL-01" and type ID "TYPE-01".
    let shared_model_source = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
    def Xform "LevelOne" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "LEVEL-01"
                string name = "Level 1"
            }
        }
    )
    {
        custom string BIM:Type:Id = "TYPE-01"
    }
}
"#;
    fs::write(import_a_dir.join("source.usda"), shared_model_source).expect("import A writes");
    fs::write(import_b_dir.join("source.usda"), shared_model_source).expect("import B writes");

    let wrapper_a_path = model_a_dir.join("model.usda");
    fs::write(
        &wrapper_a_path,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
)
def Xform "ModelRoot" (
    customData = {{
        string "usdhub:modelId" = "{model_a_id}"
        int "usdhub:schemaVersion" = 1
    }}
)
{{
    def Xform "Source" (
        prepend references = @../../imports/models/{model_a_id}/source.usda@
    )
    {{
    }}
}}
"#
        ),
    )
    .expect("wrapper A writes");

    let wrapper_b_path = model_b_dir.join("model.usda");
    fs::write(
        &wrapper_b_path,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
)
def Xform "ModelRoot" (
    customData = {{
        string "usdhub:modelId" = "{model_b_id}"
        int "usdhub:schemaVersion" = 1
    }}
)
{{
    def Xform "Source" (
        prepend references = @../../imports/models/{model_b_id}/source.usda@
    )
    {{
    }}
}}
"#
        ),
    )
    .expect("wrapper B writes");

    let member_a1_path = crate::project::scene::authoring::scene_member_path(member_a1);
    let member_a2_path = crate::project::scene::authoring::scene_member_path(member_a2);
    let member_b1_path = crate::project::scene::authoring::scene_member_path(member_b1);
    let member_a1_name = member_a1_path.rsplit('/').next().expect("a1 name");
    let member_a2_name = member_a2_path.rsplit('/').next().expect("a2 name");
    let member_b1_name = member_b1_path.rsplit('/').next().expect("b1 name");

    let scene_path = scenes_dir.join("federated.usda");
    fs::write(
        &scene_path,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
)
def Xform "SceneRoot"
{{
    def Xform "{member_a1_name}" (
        prepend references = @../models/model_a/model.usda@
    )
    {{
    }}

    def Xform "{member_a2_name}" (
        prepend references = @../models/model_a/model.usda@
    )
    {{
        double3 xformOp:translate = (20, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }}

    def Xform "{member_b1_name}" (
        prepend references = @../models/model_b/model.usda@
    )
    {{
        double3 xformOp:translate = (40, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }}
}}
"#
        ),
    )
    .expect("federated scene writes");

    let mut config = SemanticConfig::default();
    config.type_id_property = Some("BIM:Type:Id".to_owned());

    let scene_stage = Stage::open(&scene_path.to_string_lossy()).expect("federated scene opens");
    let layer_scopes = resolve_project_layer_source_scopes(&scene_stage, Some(&project_root));

    let scope_a = SourceDocumentScope::try_new(format!("model:{model_a_id}")).unwrap();
    let scope_b = SourceDocumentScope::try_new(format!("model:{model_b_id}")).unwrap();
    assert_eq!(
        layer_scopes.get(&format!("imports/models/{model_a_id}/source.usda")),
        Some(&scope_a)
    );
    assert_eq!(
        layer_scopes.get(&format!("imports/models/{model_b_id}/source.usda")),
        Some(&scope_b)
    );

    let scene_input = DerivedExtractionInput {
        source_scope: SourceDocumentScope::try_new("scene:federated").unwrap(),
        source_proof_hash: HashDigest::new([0x33; HashDigest::BYTE_LEN]),
        revision_id: "git:federated-1".to_owned(),
        is_dirty_working: false,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: Some(project_root.clone()),
        layer_source_scopes: layer_scopes,
        placement_prefix: Vec::new(),
        scene_member_paths: vec![
            (member_a1.to_string(), member_a1_path),
            (member_a2.to_string(), member_a2_path),
            (member_b1.to_string(), member_b1_path),
        ],
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived = SemanticExtractor::new(config.clone())
        .extract_derived_index(&scene_stage, &scene_input)
        .expect("federated derived index extracts");

    assert!(
        !derived.has_identity_collisions(),
        "distinct models sharing native IDs must not collide: {:?}",
        derived.diagnostics
    );

    let key_a = EngineeringEntityKey::try_new(
        scope_a.clone(),
        "revit",
        EngineeringRole::Instance,
        "LEVEL-01",
    )
    .unwrap();
    let key_b = EngineeringEntityKey::try_new(
        scope_b.clone(),
        "revit",
        EngineeringRole::Instance,
        "LEVEL-01",
    )
    .unwrap();
    assert!(derived.engineering_entities.contains_key(&key_a));
    assert!(derived.engineering_entities.contains_key(&key_b));
    assert_eq!(derived.engineering_types.len(), 2);

    // Model A placed twice yields 1 EngineeringEntityKey and 2 distinct PhysicalOccurrenceKeys.
    let model_a_occurrences: Vec<_> = derived
        .physical_occurrences
        .values()
        .filter(|record| {
            matches!(
                &record.binding,
                OccurrenceEngineeringBinding::VerifiedInstance { key } if key == &key_a
            )
        })
        .collect();
    assert_eq!(
        model_a_occurrences.len(),
        2,
        "same model placed twice must yield 2 physical occurrences for 1 engineering key"
    );

    // Standalone extraction of Model A produces the exact same EngineeringEntityKey.
    let standalone_stage =
        Stage::open(&wrapper_a_path.to_string_lossy()).expect("standalone model A opens");
    let standalone_scopes =
        resolve_project_layer_source_scopes(&standalone_stage, Some(&project_root));
    let standalone_input = DerivedExtractionInput {
        source_scope: scope_a,
        source_proof_hash: HashDigest::new([0x44; HashDigest::BYTE_LEN]),
        revision_id: "git:model-a-1".to_owned(),
        is_dirty_working: false,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: Some(project_root),
        layer_source_scopes: standalone_scopes,
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let standalone_derived = SemanticExtractor::new(config)
        .extract_derived_index(&standalone_stage, &standalone_input)
        .expect("standalone model A extracts");
    assert!(standalone_derived.engineering_entities.contains_key(&key_a));

    // Zero absolute OS paths in any TechnicalSpecKey logical_layer_id.
    for spec_key in derived.technical_specs.keys() {
        let layer_id = spec_key.logical_layer_id();
        assert!(
            !layer_id.contains(":/") && !layer_id.starts_with('/'),
            "expected portable relative logical_layer_id, got '{layer_id}'"
        );
    }
}

#[test]
fn portable_source_proof_hash_is_identical_across_sibling_directories_and_tempdirs() {
    let model_id = ModelId::new_v4();
    let create_project_tree = |root: &Path| {
        let scenes_dir = root.join("scenes");
        let model_dir = root.join("models").join("pump");
        let import_dir = root
            .join("imports")
            .join("models")
            .join(model_id.to_string());
        fs::create_dir_all(&scenes_dir).expect("scenes dir creates");
        fs::create_dir_all(&model_dir).expect("model dir creates");
        fs::create_dir_all(&import_dir).expect("import dir creates");

        let import_path = import_dir.join("pump.usda");
        fs::write(
            &import_path,
            r#"#usda 1.0
(
    defaultPrim = "Pump"
    metersPerUnit = 1.0
    upAxis = "Z"
)
def Xform "Pump"
{
    custom double flowRate = 15.0
}
"#,
        )
        .expect("import layer writes");

        let wrapper_path = model_dir.join("model.usda");
        fs::write(
            &wrapper_path,
            format!(
                r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
)
def Xform "ModelRoot" (
    customData = {{
        string "usdhub:modelId" = "{model_id}"
        int "usdhub:schemaVersion" = 1
    }}
)
{{
    def Xform "Source" (
        prepend references = @../../imports/models/{model_id}/pump.usda@
    )
    {{
    }}
}}
"#
            ),
        )
        .expect("wrapper writes");

        let site_path = scenes_dir.join("site.usda");
        fs::write(
            &site_path,
            r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
)
def Xform "SceneRoot"
{
    def Xform "PumpPlacement" (
        prepend references = @../models/pump/model.usda@
    )
    {
    }
}
"#,
        )
        .expect("site scene writes");
        (site_path, import_path)
    };

    let dir_a = tempfile::tempdir().expect("dir_a creates");
    let dir_b = tempfile::tempdir().expect("dir_b creates");
    let (site_a, _) = create_project_tree(dir_a.path());
    let (site_b, import_b) = create_project_tree(dir_b.path());

    let project_hash_a = compute_portable_stage_source_proof_hash(&site_a, Some(dir_a.path()))
        .expect("project hash A computes");
    let project_hash_b = compute_portable_stage_source_proof_hash(&site_b, Some(dir_b.path()))
        .expect("project hash B computes");
    assert_eq!(
        project_hash_a, project_hash_b,
        "identical multi-directory Project trees in distinct tempdirs must produce identical source_proof_hash"
    );

    let standalone_hash_a = compute_portable_stage_source_proof_hash(&site_a, None)
        .expect("standalone hash A computes");
    let standalone_hash_b = compute_portable_stage_source_proof_hash(&site_b, None)
        .expect("standalone hash B computes");
    assert_eq!(
        standalone_hash_a, standalone_hash_b,
        "standalone sibling-directory closures in distinct tempdirs must produce identical source_proof_hash"
    );

    // Mutate 1 byte in a transitive referenced import layer and verify proof hash changes.
    let updated = fs::read_to_string(&import_b)
        .expect("import B reads")
        .replace("15.0", "16.0");
    fs::write(&import_b, updated).expect("import B mutates");
    let mutated_hash_b = compute_portable_stage_source_proof_hash(&site_b, Some(dir_b.path()))
        .expect("mutated project hash B computes");
    assert_ne!(
        project_hash_a, mutated_hash_b,
        "mutating a transitive dependency layer must invalidate source_proof_hash"
    );
}

#[test]
fn resolve_project_layer_source_scopes_loads_referenced_models_on_sublayered_untraversed_scene() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let project_root = dir.path().join("project");
    let model_a_id = ModelId::new_v4();
    let model_b_id = ModelId::new_v4();

    let scenes_dir = project_root.join("scenes");
    let model_a_dir = project_root.join("models").join("model_a");
    let model_b_dir = project_root.join("models").join("model_b");
    let import_a_dir = project_root
        .join("imports")
        .join("models")
        .join(model_a_id.to_string());
    let import_b_dir = project_root
        .join("imports")
        .join("models")
        .join(model_b_id.to_string());
    for folder in [
        &scenes_dir,
        &model_a_dir,
        &model_b_dir,
        &import_a_dir,
        &import_b_dir,
    ] {
        fs::create_dir_all(folder).expect("project dir creates");
    }

    let source_usda = r#"#usda 1.0
(
    defaultPrim = "Root"
)
def Xform "Root" {}
"#;
    fs::write(import_a_dir.join("source.usda"), source_usda).expect("import A writes");
    fs::write(import_b_dir.join("source.usda"), source_usda).expect("import B writes");

    for (model_dir, model_id) in [(&model_a_dir, model_a_id), (&model_b_dir, model_b_id)] {
        fs::write(
            model_dir.join("model.usda"),
            format!(
                r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
)
def Xform "ModelRoot" (
    customData = {{
        string "usdhub:modelId" = "{model_id}"
        int "usdhub:schemaVersion" = 1
    }}
)
{{
    def Xform "Source" (
        prepend references = @../../imports/models/{model_id}/source.usda@
    )
    {{
    }}
}}
"#
            ),
        )
        .expect("model wrapper writes");
    }

    fs::write(
        scenes_dir.join("scene_overlay.usda"),
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
)
def Xform "SceneRoot" {}
"#,
    )
    .expect("scene overlay writes");

    let scene_path = scenes_dir.join("site.usda");
    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    subLayers = [
        @./scene_overlay.usda@
    ]
)
def Xform "SceneRoot"
{
    def Xform "MemberA" (
        prepend references = @../models/model_a/model.usda@
    )
    {
    }

    def Xform "MemberB" (
        prepend references = @../models/model_b/model.usda@
    )
    {
    }
}
"#,
    )
    .expect("sublayered scene writes");

    let stage = Stage::open(&scene_path.to_string_lossy()).expect("sublayered scene opens");
    assert!(
        stage.layer_identifiers().len() >= 2,
        "sublayered root stack must already have >= 2 layers before traversal"
    );

    let scopes = resolve_project_layer_source_scopes(&stage, Some(&project_root));
    let scope_a = SourceDocumentScope::try_new(format!("model:{model_a_id}")).unwrap();
    let scope_b = SourceDocumentScope::try_new(format!("model:{model_b_id}")).unwrap();

    assert_eq!(scopes.get("models/model_a/model.usda"), Some(&scope_a));
    assert_eq!(scopes.get("models/model_b/model.usda"), Some(&scope_b));
    assert_eq!(
        scopes.get(&format!("imports/models/{model_a_id}/source.usda")),
        Some(&scope_a)
    );
    assert_eq!(
        scopes.get(&format!("imports/models/{model_b_id}/source.usda")),
        Some(&scope_b)
    );
    assert!(
        !scopes.contains_key("scenes/site.usda")
            && !scopes.contains_key("scenes/scene_overlay.usda"),
        "scene-owned layers must remain outside model source scope overrides"
    );
}
