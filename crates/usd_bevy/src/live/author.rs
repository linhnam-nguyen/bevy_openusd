use anyhow::{Result, ensure};
use bevy::prelude::*;
use openusd::gf::Mat4d;
use openusd::usd::Stage;
use openusd::vt::Value;

use super::projection::to_bevy_transform;
use crate::read::xform::{read_local_matrix_f64_at, read_transform};

fn transform_to_mat4d(transform: &Transform) -> Mat4d {
    let cols = Mat4::from_scale_rotation_translation(
        transform.scale,
        transform.rotation,
        transform.translation,
    )
    .to_cols_array();
    Mat4d(std::array::from_fn(|i| f64::from(cols[i])))
}

fn validate_mat4d(matrix: &Mat4d, prim_path: &str) -> Result<()> {
    ensure!(
        matrix.0.iter().all(|v| v.is_finite()),
        "non-finite transform matrix on {prim_path}"
    );
    ensure!(
        matrix.0[3].abs() <= 1e-6
            && matrix.0[7].abs() <= 1e-6
            && matrix.0[11].abs() <= 1e-6
            && (matrix.0[15] - 1.0).abs() <= 1e-6,
        "projective transform matrix unsupported on {prim_path}"
    );
    Ok(())
}

/// Author an exact `f64` [`Mat4d`] onto `prim_path` as `xformOp:transform` and
/// `xformOpOrder = ["xformOp:transform"]` in one atomic [`Stage::edit`]
/// transaction without `f32` round-trip loss.
pub fn author_transform_matrix(stage: &Stage, prim_path: &str, matrix: &Mat4d) -> Result<()> {
    validate_mat4d(matrix, prim_path)?;
    let prim = openusd::sdf::path(prim_path)?;
    let xop = prim.append_property("xformOp:transform")?;
    let order = prim.append_property("xformOpOrder")?;
    stage.edit(|edit| {
        edit.attribute_builder(xop, "matrix4d")
            .set(Value::Matrix4d(*matrix))
            .build()?;
        edit.attribute_builder(order, "token[]")
            .set(Value::TokenVec(vec!["xformOp:transform".into()]))
            .build()?;
        Ok::<_, openusd::usd::StageAuthoringError>(())
    })?;
    Ok(())
}

/// Author `transform` onto `prim_path` as `xformOp:transform` and
/// `xformOpOrder = ["xformOp:transform"]` in one atomic [`Stage::edit`]
/// transaction. Errors if the path is malformed or the layer rejects the edit.
pub fn author_transform(stage: &Stage, prim_path: &str, transform: &Transform) -> Result<()> {
    author_transform_matrix(stage, prim_path, &transform_to_mat4d(transform))
}

/// Current authored exact `f64` local transform matrix of a prim, if any.
pub fn current_transform_matrix(stage: &Stage, prim_path: &str) -> Option<Mat4d> {
    openusd::sdf::path(prim_path)
        .ok()
        .and_then(|p| read_local_matrix_f64_at(stage, &p, None).ok().flatten())
}

/// Current authored transform of a prim, if any.
pub fn current_transform(stage: &Stage, prim_path: &str) -> Option<Transform> {
    openusd::sdf::path(prim_path)
        .ok()
        .and_then(|p| read_transform(stage, &p).ok().flatten())
        .map(to_bevy_transform)
}

fn clear_transform(stage: &Stage, prim_path: &str) -> Result<()> {
    let prim = openusd::sdf::path(prim_path)?;
    let _ = stage.remove_property(prim.append_property("xformOp:transform")?);
    let _ = stage.remove_property(prim.append_property("xformOpOrder")?);
    Ok(())
}

struct TransformEdit {
    prim: String,
    before: Option<Mat4d>,
    after: Mat4d,
}

/// Undo/redo stack for exact `f64` transform edits.
#[derive(Default)]
pub struct TransformHistory {
    undo: Vec<TransformEdit>,
    redo: Vec<TransformEdit>,
}

impl TransformHistory {
    /// Author exact `f64` matrix `after` onto `prim`, recording the prior
    /// composed `f64` matrix for undo.
    pub fn author_matrix(&mut self, stage: &Stage, prim: &str, after: Mat4d) -> Result<()> {
        let before = current_transform_matrix(stage, prim);
        author_transform_matrix(stage, prim, &after)?;
        self.undo.push(TransformEdit {
            prim: prim.to_string(),
            before,
            after,
        });
        self.redo.clear();
        Ok(())
    }

    /// Author `after` onto `prim`, recording the prior transform for undo.
    pub fn author(&mut self, stage: &Stage, prim: &str, after: Transform) -> Result<()> {
        self.author_matrix(stage, prim, transform_to_mat4d(&after))
    }

    /// Undo the most recent edit, returning the mutated prim path if any.
    pub fn undo_prim(&mut self, stage: &Stage) -> Result<Option<String>> {
        let Some(edit) = self.undo.pop() else {
            return Ok(None);
        };
        if let Err(err) = match &edit.before {
            Some(matrix) => author_transform_matrix(stage, &edit.prim, matrix),
            None => clear_transform(stage, &edit.prim),
        } {
            self.undo.push(edit);
            return Err(err);
        }
        let prim = edit.prim.clone();
        self.redo.push(edit);
        Ok(Some(prim))
    }

    /// Redo the most recently undone edit, returning the mutated prim path if any.
    pub fn redo_prim(&mut self, stage: &Stage) -> Result<Option<String>> {
        let Some(edit) = self.redo.pop() else {
            return Ok(None);
        };
        if let Err(err) = author_transform_matrix(stage, &edit.prim, &edit.after) {
            self.redo.push(edit);
            return Err(err);
        }
        let prim = edit.prim.clone();
        self.undo.push(edit);
        Ok(Some(prim))
    }

    /// Undo the most recent edit. Returns `false` if nothing to undo.
    pub fn undo(&mut self, stage: &Stage) -> Result<bool> {
        Ok(self.undo_prim(stage)?.is_some())
    }

    /// Redo the most recently undone edit. Returns `false` if nothing to redo.
    pub fn redo(&mut self, stage: &Stage) -> Result<bool> {
        Ok(self.redo_prim(stage)?.is_some())
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
}
