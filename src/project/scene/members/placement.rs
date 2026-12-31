use anyhow::{Context, Result, bail, ensure};
use openusd::{
    gf::Mat4d,
    sdf,
    usd::{Prim, Stage},
    vt::{Dictionary, Value},
};
use usd_project::{ModelId, SceneId, SceneMemberId, ScenePlacementTransform};

/// Root-layer custom attribute storing the initial `matrix4d` placement of a
/// newly authored Project Scene member so repositioning can preview-reset to
/// its verified original placement across moves, saves, and restarts.
pub(crate) const ORIGINAL_PLACEMENT_ATTR: &str = "usdhub:originalPlacement";

const MODEL_ID_METADATA: &str = "usdhub:modelId";
const MEMBER_ID_METADATA: &str = "usdhub:memberId";
const TARGET_KIND_METADATA: &str = "usdhub:targetKind";
const TARGET_ID_METADATA: &str = "usdhub:targetId";

pub(super) fn author_scene_member_transform(
    member_prim: &Prim,
    transform: ScenePlacementTransform,
) -> Result<()> {
    member_prim
        .create_attribute("xformOp:transform", "matrix4d")?
        .set_custom(false)?
        .set(Value::Matrix4d(Mat4d(transform.0)))?;
    member_prim
        .create_attribute("xformOpOrder", "token[]")?
        .set_custom(false)?
        .set(Value::TokenVec(vec!["xformOp:transform".into()]))?;
    Ok(())
}

pub(super) fn author_scene_member_original_placement(
    member_prim: &Prim,
    transform: ScenePlacementTransform,
) -> Result<()> {
    member_prim
        .create_attribute(ORIGINAL_PLACEMENT_ATTR, "matrix4d")?
        .set_custom(true)?
        .set(Value::Matrix4d(Mat4d(transform.0)))?;
    Ok(())
}

/// Read the `customData` dictionary authored directly on `stage`'s root layer
/// for `prim_path`, ignoring opinions composed from referenced layers.
pub(crate) fn root_layer_custom_data(stage: &Stage, prim_path: &str) -> Result<Option<Dictionary>> {
    let spec_path = sdf::path(prim_path)?;
    let root_layer = stage.root_layer();
    let Some(spec) = root_layer.prim(spec_path)? else {
        return Ok(None);
    };
    match spec.field("customData")? {
        Some(Value::Dictionary(data)) => Ok(Some(data)),
        _ => Ok(None),
    }
}

/// Read a finite, affine `usdhub:originalPlacement` baseline authored directly
/// on the stage's root layer. Returns `Ok(None)` for legacy members lacking a
/// verified baseline instead of assuming identity.
pub(crate) fn read_root_layer_original_placement(
    stage: &Stage,
    prim_path: &str,
) -> Result<Option<ScenePlacementTransform>> {
    let attr_path = sdf::path(prim_path)?.append_property(ORIGINAL_PLACEMENT_ATTR)?;
    let root_layer = stage.root_layer();
    let Some(attr_spec) = root_layer.attribute(attr_path)? else {
        return Ok(None);
    };
    let Some(Value::Matrix4d(matrix)) = attr_spec.field(sdf::FieldKey::Default.as_str())? else {
        return Ok(None);
    };
    if !is_valid_affine_placement(&matrix.0) {
        return Ok(None);
    }
    Ok(Some(ScenePlacementTransform(matrix.0)))
}

/// Returns `true` when `prim_path` is a direct Project Scene member prim
/// (`Member_*` under `/SceneRoot` or legacy `/SceneRoot/Members`) owned by the
/// stage's root layer with valid member and target identity metadata.
pub(crate) fn is_eligible_movable_import_root(stage: &Stage, prim_path: &str) -> bool {
    let Some(leaf) = prim_path
        .strip_prefix("/SceneRoot/")
        .and_then(|rest| rest.strip_prefix("Members/").or(Some(rest)))
    else {
        return false;
    };
    if leaf.contains('/') || !leaf.starts_with("Member_") {
        return false;
    }
    let Ok(prim) = stage.prim(prim_path) else {
        return false;
    };
    if !prim.is_defined().unwrap_or(false) {
        return false;
    }
    let Ok(Some(data)) = root_layer_custom_data(stage, prim_path) else {
        return false;
    };
    if data
        .get(MODEL_ID_METADATA)
        .and_then(Value::as_str)
        .and_then(|value| ModelId::parse(value).ok())
        .is_some()
    {
        return false;
    }
    let has_member_id = data
        .get(MEMBER_ID_METADATA)
        .and_then(Value::as_str)
        .and_then(|value| SceneMemberId::parse(value).ok())
        .is_some();
    if !has_member_id {
        return false;
    }
    let Some(target_kind) = data.get(TARGET_KIND_METADATA).and_then(Value::as_str) else {
        return false;
    };
    let Some(target_id) = data.get(TARGET_ID_METADATA).and_then(Value::as_str) else {
        return false;
    };
    match target_kind {
        "model" => ModelId::parse(target_id).is_ok(),
        "scene" => SceneId::parse(target_id).is_ok(),
        _ => false,
    }
}

fn is_valid_affine_placement(raw: &[f64; 16]) -> bool {
    raw.iter().all(|value| value.is_finite())
        && raw[3].abs() <= 1e-6
        && raw[7].abs() <= 1e-6
        && raw[11].abs() <= 1e-6
        && (raw[15] - 1.0).abs() <= 1e-6
}

pub(in crate::project::scene) fn read_scene_member_transform(
    member_prim: &Prim,
) -> Result<ScenePlacementTransform> {
    let Some(value) = member_prim.attribute("xformOp:transform").get::<Value>()? else {
        return Ok(ScenePlacementTransform::IDENTITY);
    };
    let Value::Matrix4d(matrix) = value else {
        bail!("Project Scene placement transform must be matrix4d");
    };
    let order = member_prim
        .attribute("xformOpOrder")
        .get::<Value>()?
        .context("Project Scene placement is missing xformOpOrder")?;
    ensure!(
        order == Value::TokenVec(vec!["xformOp:transform".into()]),
        "Project Scene placement must use only xformOp:transform"
    );
    Ok(ScenePlacementTransform(matrix.0))
}
