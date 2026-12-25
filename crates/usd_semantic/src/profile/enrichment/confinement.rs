//! Owned-root filesystem confinement and layer opening helpers for enrichment.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use openusd::sdf::Layer;

use crate::profile::enrichment::EnrichmentError;

pub(super) struct OwnedLayerTarget {
    pub(super) path: PathBuf,
    pub(super) path_str: String,
    pub(super) rel_posix: String,
}

pub(super) fn validate_owned_layers(
    owned_root: &Path,
    owned_layers: &[PathBuf],
) -> Result<Vec<OwnedLayerTarget>, EnrichmentError> {
    let root_meta =
        fs::symlink_metadata(owned_root).map_err(|_| EnrichmentError::NonOwnedLayer {
            path: owned_root.to_path_buf(),
        })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(EnrichmentError::NonOwnedLayer {
            path: owned_root.to_path_buf(),
        });
    }
    let canonical_root = fs::canonicalize(owned_root).map_err(|err| EnrichmentError::LayerIo {
        path: owned_root.to_path_buf(),
        message: err.to_string(),
    })?;

    if owned_layers.is_empty() {
        return Err(EnrichmentError::NonOwnedLayer {
            path: owned_root.to_path_buf(),
        });
    }

    let mut validated: Vec<(PathBuf, OwnedLayerTarget)> = Vec::with_capacity(owned_layers.len());
    for layer_path in owned_layers {
        let meta =
            fs::symlink_metadata(layer_path).map_err(|_| EnrichmentError::NonOwnedLayer {
                path: layer_path.clone(),
            })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(EnrichmentError::NonOwnedLayer {
                path: layer_path.clone(),
            });
        }
        let canonical_layer =
            fs::canonicalize(layer_path).map_err(|_| EnrichmentError::NonOwnedLayer {
                path: layer_path.clone(),
            })?;
        let Ok(rel_path) = canonical_layer.strip_prefix(&canonical_root) else {
            return Err(EnrichmentError::NonOwnedLayer {
                path: layer_path.clone(),
            });
        };
        reject_symlink_ancestors(&canonical_root, layer_path)?;

        let is_usda = canonical_layer
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"));
        if !is_usda {
            return Err(EnrichmentError::UnsupportedLayerFormat {
                path: layer_path.clone(),
            });
        }

        let path_str = layer_path
            .to_str()
            .ok_or_else(|| EnrichmentError::LayerIo {
                path: layer_path.clone(),
                message: "layer path is not valid UTF-8".to_owned(),
            })?
            .to_owned();
        let rel_posix = to_posix_relative(rel_path);
        validated.push((
            canonical_layer,
            OwnedLayerTarget {
                path: layer_path.clone(),
                path_str,
                rel_posix,
            },
        ));
    }

    let mut deduped: Vec<OwnedLayerTarget> = Vec::with_capacity(validated.len());
    let mut seen_canonical: BTreeSet<PathBuf> = BTreeSet::new();
    let mut iter = validated.into_iter();
    if let Some((root_canonical, root_target)) = iter.next() {
        seen_canonical.insert(root_canonical);
        deduped.push(root_target);
    }

    let mut remaining: Vec<OwnedLayerTarget> = Vec::new();
    for (canonical_layer, target) in iter {
        if seen_canonical.insert(canonical_layer) {
            remaining.push(target);
        }
    }
    remaining.sort_by(|left, right| left.rel_posix.cmp(&right.rel_posix));
    deduped.extend(remaining);
    Ok(deduped)
}

pub(super) fn open_owned_layer(target: &OwnedLayerTarget) -> Result<Layer, EnrichmentError> {
    Layer::open(&target.path_str).map_err(|err| EnrichmentError::LayerIo {
        path: target.path.clone(),
        message: err.to_string(),
    })
}

fn reject_symlink_ancestors(
    canonical_root: &Path,
    layer_path: &Path,
) -> Result<(), EnrichmentError> {
    if layer_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(EnrichmentError::NonOwnedLayer {
            path: layer_path.to_path_buf(),
        });
    }
    let mut cursor = Some(layer_path);
    while let Some(current) = cursor {
        let meta = fs::symlink_metadata(current).map_err(|_| EnrichmentError::NonOwnedLayer {
            path: layer_path.to_path_buf(),
        })?;
        if meta.file_type().is_symlink() {
            return Err(EnrichmentError::NonOwnedLayer {
                path: layer_path.to_path_buf(),
            });
        }
        let canonical = fs::canonicalize(current).map_err(|_| EnrichmentError::NonOwnedLayer {
            path: layer_path.to_path_buf(),
        })?;
        if canonical == canonical_root {
            return Ok(());
        }
        if !canonical.starts_with(canonical_root) {
            return Err(EnrichmentError::NonOwnedLayer {
                path: layer_path.to_path_buf(),
            });
        }
        cursor = match current.parent() {
            Some(parent) if parent.as_os_str().is_empty() && current != Path::new(".") => {
                Some(Path::new("."))
            }
            Some(parent) if !parent.as_os_str().is_empty() => Some(parent),
            _ => None,
        };
    }
    Err(EnrichmentError::NonOwnedLayer {
        path: layer_path.to_path_buf(),
    })
}

fn to_posix_relative(rel_path: &Path) -> String {
    let parts: Vec<String> = rel_path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    parts.join("/")
}
