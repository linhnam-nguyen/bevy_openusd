use std::collections::HashMap;
use std::fs;

use openusd::{sdf, usd::Stage, vt::Value};
use tempfile::tempdir;
use usd_project::{ModelId, SceneMemberId};
use viewport_protocol::{RuntimeMutation, RuntimeMutationBatch, ViewportCommand};

use super::validate_command;

fn model_stage() -> (Stage, ModelId) {
    let stage = Stage::builder()
        .in_memory("model-boundary.usda")
        .expect("model boundary stage");
    let model_id = ModelId::new_v4();
    stage
        .define_prim("/ModelRoot")
        .expect("model root")
        .set_metadata(
            "customData",
            Value::Dictionary(
                HashMap::from([(
                    "usdhub:modelId".to_owned(),
                    Value::String(model_id.to_string()),
                )])
                .into(),
            ),
        )
        .expect("model identity");
    stage
        .define_prim("/ModelRoot/Source/Body")
        .expect("model source");
    stage.define_prim("/SceneRoot").expect("Scene root");
    stage
        .define_prim("/SceneRoot/ModelMember")
        .expect("model member")
        .set_metadata(
            "customData",
            Value::Dictionary(
                HashMap::from([
                    (
                        "usdhub:targetKind".to_owned(),
                        Value::String("model".to_owned()),
                    ),
                    (
                        "usdhub:targetId".to_owned(),
                        Value::String(model_id.to_string()),
                    ),
                ])
                .into(),
            ),
        )
        .expect("model member identity");
    (stage, model_id)
}

#[test]
fn model_source_mutations_are_rejected_by_identity() {
    let (stage, _) = model_stage();
    let command = ViewportCommand::SetAttribute {
        prim_path: "/ModelRoot/Source/Body".to_owned(),
        name: "locked".to_owned(),
        type_name: "bool".to_owned(),
        value: serde_json::json!(true),
    };
    let error = validate_command(&stage, &command).expect_err("Model source must be immutable");
    assert!(error.contains("Model source is immutable"));
}

#[test]
fn model_member_root_remains_editable_but_its_source_does_not() {
    let (stage, _) = model_stage();
    let member = stage
        .prim("/SceneRoot/ModelMember")
        .expect("model member prim exists");
    assert!(member.is_defined().expect("model member is defined"));
    assert!(
        member
            .metadata::<Value>("customData")
            .expect("model member custom data")
            .is_some()
    );
    let transform = ViewportCommand::SetTransform {
        prim_path: "/SceneRoot/ModelMember".to_owned(),
        translation: [1.0, 2.0, 3.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
        scale: [1.0, 1.0, 1.0],
    };
    assert!(validate_command(&stage, &transform).is_ok());
    let define = ViewportCommand::DefinePrim {
        path: "/SceneRoot/ModelMember/Override".to_owned(),
        type_name: "Xform".to_owned(),
    };
    assert!(validate_command(&stage, &define).is_err());
}

#[test]
fn runtime_batches_are_validated_before_model_source_authoring() {
    let (stage, _) = model_stage();
    let command = ViewportCommand::ApplyRuntimeMutationBatch {
        batch: RuntimeMutationBatch {
            source_id: "test-runtime".to_owned(),
            sequence: 1,
            base_revision: 0,
            operations: vec![RuntimeMutation::RemovePrim {
                path: "/ModelRoot/Source/Body".to_owned(),
            }],
        },
    };
    assert!(validate_command(&stage, &command).is_err());
}

#[test]
fn composed_model_member_allows_root_placement_and_rejects_descendants_and_standalone_model() {
    let dir = tempdir().expect("tempdir");
    let model_id = ModelId::new_v4();
    let member_id = SceneMemberId::new_v4();
    let model_path = dir.path().join("model.usda");
    fs::write(
        &model_path,
        format!(
            "#usda 1.0\n(\n    defaultPrim = \"ModelRoot\"\n)\ndef Xform \"ModelRoot\" (\n    customData = {{\n        string \"usdhub:modelId\" = \"{model_id}\"\n    }}\n)\n{{\n    def Xform \"Source\"\n    {{\n        def Cube \"Body\" {{}}\n    }}\n}}\n"
        ),
    )
    .expect("write model wrapper");

    let scene_path = dir.path().join("scene.usda");
    let member_name = format!("Member_{}", member_id.to_string().replace('-', ""));
    let member_path = format!("/SceneRoot/{member_name}");
    let stage = Stage::builder()
        .in_memory("composed-boundary.usda")
        .expect("in-memory scene");
    stage
        .define_prim("/SceneRoot")
        .expect("SceneRoot")
        .set_type_name("Xform")
        .expect("Xform");
    let reference = sdf::Reference {
        asset_path: model_path.to_string_lossy().into_owned(),
        prim_path: sdf::path("/ModelRoot").expect("model root path"),
        ..Default::default()
    };
    stage
        .define_prim(member_path.as_str())
        .expect("member prim")
        .set_type_name("Xform")
        .expect("Xform")
        .set_metadata(
            "customData",
            Value::Dictionary(
                HashMap::from([
                    (
                        "usdhub:memberId".to_owned(),
                        Value::String(member_id.to_string()),
                    ),
                    (
                        "usdhub:targetKind".to_owned(),
                        Value::String("model".to_owned()),
                    ),
                    (
                        "usdhub:targetId".to_owned(),
                        Value::String(model_id.to_string()),
                    ),
                ])
                .into(),
            ),
        )
        .expect("member customData")
        .set_metadata(
            "references",
            Value::ReferenceListOp(sdf::ReferenceListOp::prepended([reference])),
        )
        .expect("member reference");
    stage
        .root_layer()
        .export(scene_path.to_string_lossy().as_ref())
        .expect("export scene");

    let composed = Stage::open(scene_path.to_string_lossy().as_ref()).expect("reopen scene");
    // Confirm the composed prim merges usdhub:modelId from referenced ModelRoot.
    let composed_data = composed
        .prim(member_path.as_str())
        .expect("member")
        .metadata::<Value>("customData")
        .expect("customData");
    assert!(
        matches!(composed_data, Some(Value::Dictionary(ref map)) if map.contains_key("usdhub:modelId")),
        "composed member prim should inherit usdhub:modelId from referenced ModelRoot"
    );

    // Placement transform edit on the Member_* root itself MUST be allowed.
    let root_transform = ViewportCommand::SetTransform {
        prim_path: member_path.clone(),
        translation: [4.0, 0.0, -2.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
        scale: [1.0, 1.0, 1.0],
    };
    assert!(
        validate_command(&composed, &root_transform).is_ok(),
        "composed Member_* root must allow placement transform edits"
    );

    // Descendant edits below Member_* MUST remain strictly rejected.
    let child_transform = ViewportCommand::SetTransform {
        prim_path: format!("{member_path}/Source/Body"),
        translation: [1.0, 0.0, 0.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
        scale: [1.0, 1.0, 1.0],
    };
    assert!(
        validate_command(&composed, &child_transform).is_err(),
        "descendant transform edit under Member_* must be rejected"
    );
    let child_attr = ViewportCommand::SetAttribute {
        prim_path: format!("{member_path}/Source/Body"),
        name: "customProp".to_owned(),
        type_name: "string".to_owned(),
        value: serde_json::json!("bad"),
    };
    assert!(
        validate_command(&composed, &child_attr).is_err(),
        "descendant attribute edit under Member_* must be rejected"
    );

    // Standalone opened ModelRoot stage MUST remain strictly rejected.
    let standalone_model =
        Stage::open(model_path.to_string_lossy().as_ref()).expect("open standalone model");
    let standalone_transform = ViewportCommand::SetTransform {
        prim_path: "/ModelRoot".to_owned(),
        translation: [1.0, 0.0, 0.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
        scale: [1.0, 1.0, 1.0],
    };
    assert!(
        validate_command(&standalone_model, &standalone_transform).is_err(),
        "standalone ModelRoot transform edit must be rejected"
    );
}
