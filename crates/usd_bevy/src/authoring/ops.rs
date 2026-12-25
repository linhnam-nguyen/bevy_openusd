use std::path::Path;

use openusd::sdf::LayerHandle;
use openusd::usd::{NamespaceEditor, Stage};
use openusd::vt::Value;

type Result<T> = anyhow::Result<T>;

// ─── Namespace ops ──────────────────────────────────────────────────

/// Define (create) a prim of `type_name` at `path` in one atomic [`Stage::edit`]
/// transaction.
pub fn define_prim(stage: &Stage, path: &str, type_name: &str) -> Result<()> {
    let prim = openusd::sdf::path(path)?;
    stage.edit(|edit| edit.define_typed_prim(prim, type_name).map(|_| ()))?;
    Ok(())
}

/// Remove the prim (and its subtree) at `path`. Returns whether anything was
/// removed.
pub fn remove_prim(stage: &Stage, path: &str) -> Result<bool> {
    let prim = openusd::sdf::path(path)?;
    Ok(stage.remove_prim(prim)?)
}

/// Rename the prim at `path` to `new_name` (last namespace component only).
pub fn rename_prim(stage: &Stage, path: &str, new_name: &str) -> Result<()> {
    let prim = stage.prim(openusd::sdf::path(path)?)?;
    let mut editor = NamespaceEditor::new(stage);
    editor.rename_prim(&prim, new_name)?;
    editor.apply()?;
    Ok(())
}

/// Reparent the prim at `path` under `new_parent` (keeping its name).
pub fn reparent_prim(stage: &Stage, path: &str, new_parent: &str) -> Result<()> {
    let prim = stage.prim(openusd::sdf::path(path)?)?;
    let parent = stage.prim(openusd::sdf::path(new_parent)?)?;
    let mut editor = NamespaceEditor::new(stage);
    editor.reparent_prim(&prim, &parent)?;
    editor.apply()?;
    Ok(())
}

/// Move the prim at `old` to the absolute path `new` (rename + reparent in one).
pub fn move_prim(stage: &Stage, old: &str, new: &str) -> Result<()> {
    let mut editor = NamespaceEditor::new(stage);
    editor.move_prim(openusd::sdf::path(old)?, openusd::sdf::path(new)?)?;
    editor.apply()?;
    Ok(())
}

// ─── Attribute ops ──────────────────────────────────────────────────

/// Author `value` onto attribute `name` of `prim` (creating it as
/// `type_name` if needed) in one atomic [`Stage::edit`] transaction.
pub fn set_attribute(
    stage: &Stage,
    prim: &str,
    name: &str,
    type_name: &str,
    value: Value,
) -> Result<()> {
    let attr = openusd::sdf::path(prim)?.append_property(name)?;
    stage.edit(|edit| {
        edit.attribute_builder(attr, type_name)
            .set(value)
            .build()
            .map(|_| ())
    })?;
    Ok(())
}

/// Clear an authored attribute opinion (in the current edit target).
pub fn clear_attribute(stage: &Stage, prim: &str, name: &str) -> Result<bool> {
    let attr = openusd::sdf::path(prim)?.append_property(name)?;
    Ok(stage.remove_property(attr)?)
}

// ─── Variant selection (PLAN Phase 2) ───────────────────────────────

/// Select variant `selection` for variant set `set` on `prim` (non-destructive:
/// other sets' selections are preserved). This authors the prim's
/// `variantSelection` metadata — a **composition** change, so the commit fires a
/// `resynced` notice and the live loop reconciles the affected subtree.
pub fn set_variant(stage: &Stage, prim: &str, set: &str, selection: &str) -> Result<()> {
    let set = set.to_string();
    let selection = selection.to_string();
    stage
        .prim(openusd::sdf::path(prim)?)?
        .update_metadata("variantSelection", move |cur| {
            let mut map = match cur {
                Some(Value::VariantSelectionMap(m)) => m,
                _ => std::collections::HashMap::new(),
            };
            map.insert(set, selection);
            Some(Value::VariantSelectionMap(map))
        })?;
    Ok(())
}

/// The prim's currently authored/composed selection for `set`, if any.
pub(super) fn current_variant(stage: &Stage, prim: &str, set: &str) -> Option<String> {
    openusd::sdf::path(prim)
        .ok()
        .and_then(|p| crate::read::variants::variant_selection(stage, &p, set))
}

// ─── Persistence (P6) ───────────────────────────────────────────────

/// Serialize the stage's composed root layer to a `.usda` string.
pub fn export_stage_string(stage: &Stage) -> Result<String> {
    Ok(stage.root_layer().export_to_string()?)
}

/// Target persistence encoding selected from an authorized USD file extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UsdWriteFormat {
    /// Canonical UTF-8 USDA text (`.usda`, `.usd`).
    CanonicalUsda,
    /// Explicit binary USD crate or package (`.usdc`, `.usdz`).
    ExplicitBinary,
}

/// Classifies an explicit USD write destination path by extension.
///
/// Matches the recognized USD extensions (`.usda`, `.usd`, `.usdc`, `.usdz`,
/// ASCII case-insensitive) and rejects missing or unsupported extensions.
pub(super) fn classify_usd_write_destination(path: &Path) -> Result<UsdWriteFormat> {
    let Some(raw_ext) = path.extension() else {
        anyhow::bail!(
            "USD write destination has no file extension: {}",
            path.display()
        );
    };
    let ext = raw_ext.to_string_lossy();
    if ext.eq_ignore_ascii_case("usda") || ext.eq_ignore_ascii_case("usd") {
        Ok(UsdWriteFormat::CanonicalUsda)
    } else if ext.eq_ignore_ascii_case("usdc") || ext.eq_ignore_ascii_case("usdz") {
        Ok(UsdWriteFormat::ExplicitBinary)
    } else {
        anyhow::bail!(
            "unsupported USD write destination extension '.{ext}': {}",
            path.display()
        );
    }
}

/// Write `layer` explicitly as UTF-8 USDA text into `destination` through
/// OpenUSD's `SafeOutputFile` path (fsync, permission/ACL preservation,
/// symlink-target replacement, and atomic rename).
///
/// Refuses explicit binary extensions (`.usdc`, `.usdz`), missing or
/// unsupported extensions, directory destinations, and missing parent
/// directories.
pub(super) fn write_layer_as_usda_atomic(layer: &LayerHandle, destination: &Path) -> Result<()> {
    if matches!(
        classify_usd_write_destination(destination)?,
        UsdWriteFormat::ExplicitBinary
    ) {
        let ext = destination
            .extension()
            .map(|ext| ext.to_string_lossy())
            .unwrap_or_default();
        anyhow::bail!("canonical USDA writer refuses binary extension '{ext}'");
    }
    anyhow::ensure!(
        !destination.is_dir(),
        "canonical USDA destination is a directory: {}",
        destination.display()
    );
    let parent = destination
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    anyhow::ensure!(
        parent.is_dir(),
        "canonical USDA destination parent directory does not exist: {}",
        parent.display()
    );
    let filename = destination.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "canonical USDA destination path is not valid UTF-8: {}",
            destination.display()
        )
    })?;
    if destination
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"))
    {
        layer.export(filename)?;
    } else {
        layer.try_borrow()?.export_as_usda(filename)?;
    }
    Ok(())
}

/// Write the stage's root layer explicitly as canonical UTF-8 USDA text.
pub(super) fn save_stage_as_usda(stage: &Stage, filename: &str) -> Result<()> {
    write_layer_as_usda_atomic(&stage.root_layer(), Path::new(filename))
}

/// Write the stage's root layer to `filename`.
///
/// Recognized text extensions (`.usda`, `.usd`) write canonical UTF-8 USDA
/// text via OpenUSD's `SafeOutputFile` path. Explicit binary extensions
/// (`.usdc`, `.usdz`) use native binary export. Missing or unsupported
/// extensions return an error.
pub fn save_stage_as(stage: &Stage, filename: &str) -> Result<()> {
    match classify_usd_write_destination(Path::new(filename))? {
        UsdWriteFormat::CanonicalUsda => save_stage_as_usda(stage, filename),
        UsdWriteFormat::ExplicitBinary => {
            stage.root_layer().export(filename)?;
            Ok(())
        }
    }
}

/// Whether a prim with an authored type currently resolves on the stage.
pub fn prim_exists(stage: &Stage, path: &str) -> bool {
    openusd::sdf::path(path)
        .ok()
        .and_then(|p| stage.prim(p).ok())
        .map(|prim| prim.type_name().map(|t| t.is_some()).unwrap_or(false))
        .unwrap_or(false)
}
