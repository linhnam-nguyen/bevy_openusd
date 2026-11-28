#![cfg(windows)]

use super::platform::PrivateNamespace;
use anyhow::{Context, Result};
use openusd::usd::Stage;

#[test]
fn private_namespace_does_not_block_unrelated_atomic_export() -> Result<()> {
    // Keep the *actual production guard* alive throughout the unrelated export.
    let namespace = PrivateNamespace::acquire()?;
    let destination = tempfile::Builder::new()
        .prefix("nemeton-unrelated-export-")
        .suffix(".usda")
        .tempfile_in(std::env::temp_dir())?
        .into_temp_path();
    let stage = Stage::builder().in_memory("unrelated-export.usda")?;
    stage.define_prim("/Unrelated")?.set_type_name("Xform")?;
    stage
        .root_layer()
        .export(destination.to_str().context("UTF-8 export path")?)?;
    assert!(std::fs::read_to_string(&destination)?.contains("Unrelated"));

    // The former broad guard also covered the drive root. Rename a different
    // direct child while the private namespace remains guarded.
    let root = namespace.path().parent().context("volume root")?;
    let sibling = tempfile::Builder::new()
        .prefix("nemeton-unrelated-sibling-")
        .tempdir_in(root)?;
    let renamed = sibling.path().with_extension("renamed");
    std::fs::rename(sibling.path(), &renamed)?;
    if let Err(error) = std::fs::rename(&renamed, sibling.path()) {
        let _ = std::fs::remove_dir(&renamed);
        return Err(error.into());
    }
    drop(namespace);
    Ok(())
}
