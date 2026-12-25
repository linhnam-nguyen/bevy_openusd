use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use openusd::{
    ar::{DefaultResolver, Resolver},
    usd::InitialLoadSet,
};

mod patterns;
mod rewrite;
mod validation;

use super::discovery::{LocalizedDependencyReport, discover, open_stage_with_resolver};
use super::io::copy_file_synced;

/// Copy one import into a fresh Project-owned directory and return the copied
/// root source filename relative to that directory.
pub(crate) fn materialize_source_closure(source: &Path, destination: &Path) -> Result<String> {
    let root_asset = super::discovery::regular_file(source).context("validate USD source")?;
    let resolver =
        DefaultResolver::with_search_paths([root_asset.parent().unwrap_or(Path::new("."))]);
    materialize_source_closure_with_resolver(source, destination, Arc::new(resolver))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MaterializeMode {
    /// Preserve native USD layer formats; retain missing optional render assets.
    PreserveNative,
    /// Export all discovered USD layers as canonical `.usda`; retain missing optional render assets.
    CanonicalNativeUsd,
    /// Export all discovered USD layers as canonical `.usda`; reject missing optional render assets and validate under `ConfinedResolver`.
    StrictCanonicalCad,
}

impl MaterializeMode {
    const fn canonical_usda_layers(self) -> bool {
        matches!(self, Self::CanonicalNativeUsd | Self::StrictCanonicalCad)
    }

    const fn strict_optional_assets(self) -> bool {
        matches!(self, Self::StrictCanonicalCad)
    }

    const fn confine_validation(self) -> bool {
        matches!(self, Self::StrictCanonicalCad)
    }
}

pub(crate) fn materialize_source_closure_with_resolver(
    source: &Path,
    destination: &Path,
    resolver: Arc<dyn Resolver>,
) -> Result<String> {
    materialize(
        source,
        destination,
        resolver,
        MaterializeMode::PreserveNative,
        &mut || Ok(()),
    )
}

/// CAD output must be canonical ASCII per authored layer, not a flattened stage.
/// Keep the same localization and native asset-path rewrite implementation.
pub(crate) fn materialize_canonical_source_closure(
    source: &Path,
    destination: &Path,
) -> Result<String> {
    materialize_canonical_source_closure_checked(source, destination, &mut || Ok(()))
}

/// Materialize a native USD source closure as canonical ASCII `.usda` layers
/// using the standard parent-directory search resolver.
pub(crate) fn materialize_canonical_source_closure_with_default_resolver(
    source: &Path,
    destination: &Path,
) -> Result<String> {
    let root_asset = super::discovery::regular_file(source).context("validate USD source")?;
    let resolver =
        DefaultResolver::with_search_paths([root_asset.parent().unwrap_or(Path::new("."))]);
    materialize(
        source,
        destination,
        Arc::new(resolver),
        MaterializeMode::CanonicalNativeUsd,
        &mut || Ok(()),
    )
}

/// Collect all owned `.usda` layers inside `directory`, placing `root` first
/// followed by all remaining `.usda` files sorted deterministically by POSIX
/// relative path. Rejects symlinks and non-`.usda` root layers.
pub(crate) fn collect_owned_usda_layers(directory: &Path, root: &Path) -> Result<Vec<PathBuf>> {
    let dir_meta = fs::symlink_metadata(directory)
        .with_context(|| format!("read canonical closure directory {}", directory.display()))?;
    ensure!(
        dir_meta.is_dir() && !dir_meta.file_type().is_symlink(),
        "canonical closure directory must be a regular non-symlink directory: {}",
        directory.display()
    );
    let canonical_dir = fs::canonicalize(directory)
        .with_context(|| format!("canonicalize closure directory {}", directory.display()))?;

    let root_meta = fs::symlink_metadata(root)
        .with_context(|| format!("read canonical root layer {}", root.display()))?;
    ensure!(
        root_meta.is_file() && !root_meta.file_type().is_symlink(),
        "canonical root layer must be a regular non-symlink file: {}",
        root.display()
    );
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("canonicalize root layer {}", root.display()))?;
    ensure!(
        canonical_root.starts_with(&canonical_dir),
        "canonical root layer escapes closure directory: {}",
        root.display()
    );
    ensure!(
        canonical_root
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("usda")),
        "canonical root layer must have .usda extension: {}",
        root.display()
    );

    let mut remaining: Vec<(String, PathBuf)> = Vec::new();
    collect_usda_entries(directory, &canonical_dir, &canonical_root, &mut remaining)?;
    remaining.sort_by(|left, right| left.0.cmp(&right.0));

    let mut layers = Vec::with_capacity(1 + remaining.len());
    layers.push(root.to_path_buf());
    layers.extend(remaining.into_iter().map(|(_, path)| path));
    Ok(layers)
}

fn collect_usda_entries(
    current: &Path,
    canonical_dir: &Path,
    canonical_root: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    for entry in fs::read_dir(current)
        .with_context(|| format!("read canonical closure directory {}", current.display()))?
    {
        let entry = entry.with_context(|| {
            format!(
                "read entry in canonical closure directory {}",
                current.display()
            )
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("read metadata for {}", path.display()))?;
        ensure!(
            !meta.file_type().is_symlink(),
            "canonical closure must not contain symlinks: {}",
            path.display()
        );
        if meta.is_dir() {
            collect_usda_entries(&path, canonical_dir, canonical_root, out)?;
        } else if meta.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"))
        {
            let canonical = fs::canonicalize(&path)
                .with_context(|| format!("canonicalize layer {}", path.display()))?;
            if canonical == canonical_root {
                continue;
            }
            let relative = canonical
                .strip_prefix(canonical_dir)
                .with_context(|| format!("relativize layer {}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((relative, path));
        }
    }
    Ok(())
}

pub(crate) fn materialize_canonical_source_closure_checked(
    source: &Path,
    destination: &Path,
    check: &mut dyn FnMut() -> Result<()>,
) -> Result<String> {
    let root = super::discovery::regular_file(source)?;
    let resolver = super::ConfinedResolver::new(root.parent().context("CAD output parent")?)?;
    materialize(
        source,
        destination,
        Arc::new(resolver),
        MaterializeMode::StrictCanonicalCad,
        check,
    )
}

fn materialize(
    source: &Path,
    destination: &Path,
    resolver: Arc<dyn Resolver>,
    mode: MaterializeMode,
    check: &mut dyn FnMut() -> Result<()>,
) -> Result<String> {
    check()?;
    let report = super::discovery::discover_with_resolver(source, resolver.clone())
        .context("discover USD source dependency closure")?;
    check()?;
    ensure_resolved(&report)?;
    if mode.strict_optional_assets() {
        ensure!(
            report.optional_unresolved.is_empty(),
            "unresolved CAD assets"
        );
    }
    ensure!(
        !destination.exists(),
        "source-closure destination already exists"
    );

    let files = closure_files(&report);
    let layer_set = report
        .layers
        .iter()
        .chain(std::iter::once(&report.root_asset))
        .cloned()
        .collect::<BTreeSet<_>>();
    let mapping = if mode.canonical_usda_layers() {
        canonical_mapping(&report, destination, &layer_set)?
    } else {
        build_mapping(&report, destination)?
    };
    fs::create_dir_all(destination)
        .with_context(|| format!("create source closure {}", destination.display()))?;

    for original in files {
        check()?;
        let target = mapping
            .get(&original)
            .with_context(|| format!("missing localization target for {}", original.display()))?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create source closure {}", parent.display()))?;
        }
        if is_usdz_root(&report.root_asset) && original == report.root_asset {
            // A USDZ package is already an atomic exact closure. Keeping the
            // archive intact preserves package-relative internal layer and
            // asset identifiers without copying neighboring filesystem data.
            copy_file_synced(&original, target)?;
        } else if layer_set.contains(&original) {
            localize_layer(
                &original,
                target,
                &mapping,
                resolver.clone(),
                mode.strict_optional_assets(),
            )?;
        } else {
            copy_file_synced(&original, target)?;
        }
    }

    let localized_root = mapping
        .get(&report.root_asset)
        .context("localized USD root is missing")?;
    let source_name = localized_root
        .file_name()
        .and_then(|name| name.to_str())
        .context("USD source filename must be valid UTF-8")?
        .to_owned();
    ensure!(
        localized_root.is_file(),
        "source closure did not materialize its root source"
    );
    check()?;
    let (validation_root, validation_resolver) = if mode.confine_validation() {
        (
            localized_root
                .canonicalize()
                .context("canonicalize localized USD root")?,
            Arc::new(super::ConfinedResolver::new(destination)?) as Arc<dyn Resolver>,
        )
    } else if mode.canonical_usda_layers() {
        (
            localized_root
                .canonicalize()
                .context("canonicalize localized USD root")?,
            Arc::new(DefaultResolver::with_search_paths([destination])) as Arc<dyn Resolver>,
        )
    } else {
        (localized_root.to_path_buf(), resolver)
    };
    validation::validate_localized_root(&validation_root, validation_resolver)?;
    check()?;
    Ok(source_name)
}

/// Fingerprint only the exact transitive closure used by the source, excluding
/// unrelated neighboring files from the source directory.
pub(crate) fn source_closure_fingerprint(source: &Path) -> Result<String> {
    let (_, entries) = source_closure_files(source)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"USDHub source closure fingerprint v2\0");
    for (path, logical) in entries {
        let bytes = fs::read(&path)
            .with_context(|| format!("read source closure file {}", path.display()))?;
        hasher.update(&(logical.len() as u64).to_le_bytes());
        hasher.update(logical.as_bytes());
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Physical files and canonical logical names for the exact source closure.
/// Callers that retain these files can persist their original encoded bytes.
pub(crate) fn source_closure_files(source: &Path) -> Result<(PathBuf, Vec<(PathBuf, String)>)> {
    let report = discover(source).context("discover USD source dependency closure")?;
    ensure_resolved(&report)?;
    let source_parent = report
        .root_asset
        .parent()
        .context("USD source has no parent directory")?;
    let mut files = logical_mapping(&report, source_parent)?
        .into_iter()
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.1.cmp(&right.1));
    Ok((report.root_asset, files))
}

fn ensure_resolved(report: &LocalizedDependencyReport) -> Result<()> {
    if report.unresolved.is_empty() {
        return Ok(());
    }
    bail!(
        "USD source dependency closure has unresolved required dependencies: {}",
        report.unresolved.join("; ")
    )
}

fn closure_files(report: &LocalizedDependencyReport) -> Vec<PathBuf> {
    report
        .layers
        .iter()
        .chain(std::iter::once(&report.root_asset))
        .chain(report.non_layer_assets.iter())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn canonical_mapping(
    report: &LocalizedDependencyReport,
    destination: &Path,
    layers: &BTreeSet<PathBuf>,
) -> Result<BTreeMap<PathBuf, PathBuf>> {
    let mut mapping = build_mapping(report, destination)?;
    let mut targets = BTreeSet::new();
    for (original, target) in &mut mapping {
        if layers.contains(original) {
            ensure!(
                !is_usdz_root(original),
                "CAD output cannot contain packaged USD layers"
            );
            target.set_extension("usda");
        }
        // Reject even case-only collisions, including a texture with a layer's
        // new filename, rather than invent a different composition identity.
        ensure!(
            targets.insert(target.to_string_lossy().to_lowercase()),
            "canonical CAD layer localization has colliding paths"
        );
    }
    Ok(mapping)
}

fn build_mapping(
    report: &LocalizedDependencyReport,
    destination: &Path,
) -> Result<BTreeMap<PathBuf, PathBuf>> {
    let source_parent = report
        .root_asset
        .parent()
        .context("USD source has no parent directory")?;
    let mut mapping = BTreeMap::new();
    for original in closure_files(report) {
        let target = localized_path(&original, source_parent, destination)?;
        ensure!(
            mapping.insert(original.clone(), target).is_none(),
            "duplicate USD source closure path {}",
            original.display()
        );
    }
    Ok(mapping)
}

fn logical_mapping(
    report: &LocalizedDependencyReport,
    source_parent: &Path,
) -> Result<BTreeMap<PathBuf, String>> {
    let mut mapping = BTreeMap::new();
    for original in closure_files(report) {
        let logical = logical_path(&original, source_parent)?;
        mapping.insert(original, logical);
    }
    Ok(mapping)
}

fn localized_path(original: &Path, source_parent: &Path, destination: &Path) -> Result<PathBuf> {
    if let Ok(relative) = original.strip_prefix(source_parent) {
        return Ok(destination.join(relative));
    }
    let parent = original
        .parent()
        .context("external USD dependency has no parent directory")?;
    let hash = blake3::hash(parent.to_string_lossy().as_bytes())
        .to_hex()
        .to_string();
    let name = original
        .file_name()
        .and_then(|name| name.to_str())
        .context("USD dependency filename must be valid UTF-8")?;
    Ok(destination.join("external").join(&hash[..16]).join(name))
}

fn logical_path(original: &Path, source_parent: &Path) -> Result<String> {
    if let Ok(relative) = original.strip_prefix(source_parent) {
        return Ok(format!(
            "source/{}",
            relative.to_string_lossy().replace('\\', "/")
        ));
    }
    let parent = original
        .parent()
        .context("external USD dependency has no parent directory")?;
    let hash = blake3::hash(parent.to_string_lossy().as_bytes())
        .to_hex()
        .to_string();
    let name = original
        .file_name()
        .and_then(|name| name.to_str())
        .context("USD dependency filename must be valid UTF-8")?;
    Ok(format!("external/{hash}/{name}"))
}

fn localize_layer(
    original: &Path,
    destination: &Path,
    mapping: &BTreeMap<PathBuf, PathBuf>,
    resolver: Arc<dyn Resolver>,
    strict: bool,
) -> Result<()> {
    let stage = open_stage_with_resolver(original, resolver.clone(), InitialLoadSet::LoadNone)
        .with_context(|| format!("open USD layer {} for localization", original.display()))?;
    let root_identifier = stage.root_layer().identifier().to_owned();
    let layer = stage
        .layer(&root_identifier)?
        .with_context(|| format!("find USD layer {} for localization", original.display()))?;

    // First rewrite `clips` dictionaries before running `modify_asset_paths`:
    // clip `templateAssetPath` patterns (e.g. `./clip.#.usda`) require sibling
    // `templateStartTime`/`templateEndTime`/`templateStride` fields in the
    // clip set dictionary to expand, whereas `modify_asset_paths` visits
    // individual asset strings without their enclosing clip set dictionary.
    let clip_records = {
        let borrowed = layer.borrow();
        let data = borrowed.data();
        let mut records = Vec::new();
        for spec_path in data.spec_paths() {
            if let Some(value) = data.try_field(&spec_path, "clips")? {
                records.push((spec_path.clone(), value.into_owned()));
            }
        }
        records
    };
    let mut rewritten_clip_assets = std::collections::HashSet::new();
    if !clip_records.is_empty() {
        let rewritten = clip_records
            .into_iter()
            .map(|(path, value)| {
                let value = rewrite::rewrite_value(
                    &value,
                    original,
                    destination,
                    mapping,
                    "clips",
                    resolver.as_ref(),
                )?;
                collect_clip_asset_strings(&value, &mut rewritten_clip_assets);
                Ok((path, value))
            })
            .collect::<Result<Vec<_>>>()?;
        layer
            .edit(|edit| {
                for (path, value) in rewritten {
                    edit.data_mut().set_field(&path, "clips", value);
                }
                Ok(())
            })
            .with_context(|| format!("rewrite USD clip paths in {}", original.display()))?;
    }

    // Run OpenUSD's native `modify_asset_paths` over all authored asset fields
    // (subLayers, reference/payload listOps, asset attributes, timeSamples,
    // dictionaries, ValueVecs), recording any required-asset resolution failure
    // so we never silently turn a missing required mapping into `""` deletion.
    let mut native_error: Result<()> = Ok(());
    openusd::usd_utils::modify_asset_paths(
        &layer,
        |authored| {
            if native_error.is_err()
                || authored.is_empty()
                || rewritten_clip_assets.contains(authored)
            {
                return authored.to_owned();
            }
            match patterns::rewrite_asset_path(
                authored,
                original,
                destination,
                mapping,
                resolver.as_ref(),
            ) {
                Ok(rewritten) => rewritten,
                Err(error) if !strict && super::discovery::is_optional_render_asset(authored) => {
                    log::debug!(
                        "retaining missing optional renderer asset {authored} in {}: {error:#}",
                        original.display()
                    );
                    authored.to_owned()
                }
                Err(error) => {
                    native_error = Err(error);
                    authored.to_owned()
                }
            }
        },
        true,
    )
    .with_context(|| format!("modify USD asset paths in {}", original.display()))?;
    native_error?;

    layer
        .export(
            destination
                .to_str()
                .context("localized USD layer path must be valid UTF-8")?,
        )
        .with_context(|| format!("export localized USD layer {}", destination.display()))
}

fn collect_clip_asset_strings(
    value: &openusd::vt::Value,
    out: &mut std::collections::HashSet<String>,
) {
    match value {
        openusd::vt::Value::AssetPath(path) => {
            if !path.is_empty() {
                out.insert(path.as_str().to_owned());
            }
        }
        openusd::vt::Value::AssetPathVec(paths) => {
            for path in paths {
                if !path.is_empty() {
                    out.insert(path.as_str().to_owned());
                }
            }
        }
        openusd::vt::Value::String(s) => {
            if !s.is_empty() {
                out.insert(s.clone());
            }
        }
        openusd::vt::Value::Dictionary(dict) => {
            for entry in dict.values() {
                collect_clip_asset_strings(entry, out);
            }
        }
        _ => {}
    }
}

fn is_usdz_root(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("usdz"))
}
