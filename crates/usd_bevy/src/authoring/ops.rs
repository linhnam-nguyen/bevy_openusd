use std::io::Write;
use std::path::{Path, PathBuf};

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
pub enum UsdWriteFormat {
    /// Canonical UTF-8 USDA text (`.usda`, `.usd`).
    CanonicalUsda,
    /// Explicit binary USD crate or package (`.usdc`, `.usdz`).
    ExplicitBinary,
}

/// Classifies an explicit USD write destination path by extension.
///
/// Matches the recognized USD extensions (`.usda`, `.usd`, `.usdc`, `.usdz`,
/// ASCII case-insensitive) and rejects missing or unsupported extensions.
pub fn classify_usd_write_destination(path: &Path) -> Result<UsdWriteFormat> {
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

const MAX_TEMP_CREATE_ATTEMPTS: u64 = 64;

#[derive(Debug)]
pub(super) struct OwnedSiblingTemp {
    path: Option<PathBuf>,
}

impl OwnedSiblingTemp {
    pub(super) fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("owned sibling temp path accessed after disarm")
    }

    pub(super) fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for OwnedSiblingTemp {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(super) fn create_exclusive_sibling_temp(
    parent: &Path,
    max_attempts: u64,
    mut make_name: impl FnMut(u64) -> String,
) -> std::io::Result<(std::fs::File, OwnedSiblingTemp)> {
    for attempt in 0..max_attempts {
        let candidate = parent.join(make_name(attempt));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                return Ok((
                    file,
                    OwnedSiblingTemp {
                        path: Some(candidate),
                    },
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "failed to create exclusive sibling temporary file in {} after {max_attempts} attempts",
            parent.display()
        ),
    ))
}

pub(super) fn replace_with_exclusive_sibling(
    parent: &Path,
    destination: &Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let (mut file, mut owned) =
        create_exclusive_sibling_temp(parent, MAX_TEMP_CREATE_ATTEMPTS, |attempt| {
            format!(".nemeton-usda-{pid}-{id}-{attempt}.tmp")
        })?;
    file.write_all(bytes)?;
    file.flush()?;
    drop(file);
    std::fs::rename(owned.path(), destination)?;
    owned.disarm();
    Ok(())
}

/// Write `layer` explicitly as UTF-8 USDA text into `destination` via sibling
/// temporary file replacement.
///
/// Replacing via a sibling temporary file prevents partial or truncated writes
/// and leaves any existing destination or unowned temporary file intact on
/// failure. Refuses explicit binary extensions (`.usdc`, `.usdz`), missing or
/// unsupported extensions, directory destinations, and missing parent
/// directories.
pub fn write_layer_as_usda_atomic(layer: &LayerHandle, destination: &Path) -> Result<()> {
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
    let text = layer.export_to_string()?;
    replace_with_exclusive_sibling(parent, destination, text.as_bytes())?;
    Ok(())
}

/// Write the stage's root layer explicitly as canonical UTF-8 USDA text.
pub fn save_stage_as_usda(stage: &Stage, filename: &str) -> Result<()> {
    write_layer_as_usda_atomic(&stage.root_layer(), Path::new(filename))
}

/// Write the stage's root layer to `filename`.
///
/// Recognized text extensions (`.usda`, `.usd`) write canonical UTF-8 USDA
/// text via sibling temporary file replacement. Explicit binary extensions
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
