//! SDF layer inspection, closure file inventory, field classification, and
//! deterministic conflict summary helpers for three-way Model reimport.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use openusd::sdf::{AbstractData, ChildrenKey, FieldKey, Layer, Path as SdfPath, SpecType};
use openusd::vt::{Dictionary, Value};
use project_protocol::ReimportConflictKind;
use usd_semantic::NEMETON_CUSTOM_DATA_KEY;

use super::{NemetonKey, PrimIdentity};

pub(super) struct LayerPrimIndex {
    pub(super) by_identity: BTreeMap<PrimIdentity, SdfPath>,
    pub(super) duplicates: Vec<(NemetonKey, String, String)>,
    pub(super) prim_children_order: BTreeMap<String, Vec<String>>,
    pub(super) prop_children_order: BTreeMap<String, Vec<String>>,
    pub(super) variant_specs: BTreeSet<SdfPath>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PropertySnapshot {
    pub(super) spec_type: SpecType,
    pub(super) fields: BTreeMap<String, Value>,
}

pub(super) fn collect_closure_map(root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    collect_closure_map_inner(root, root, &mut files)?;
    Ok(files)
}

fn collect_closure_map_inner(
    root: &Path,
    current: &Path,
    files: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    let mut entries = fs::read_dir(current)
        .with_context(|| format!("read closure directory {}", current.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("inspect closure path {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            bail!(
                "source closure must not contain symlinks: {}",
                path.display()
            );
        }
        if metadata.is_dir() {
            collect_closure_map_inner(root, &path, files)?;
        } else if metadata.is_file() {
            let relative = path
                .strip_prefix(root)
                .with_context(|| format!("relativize closure path {}", path.display()))?
                .to_str()
                .context("closure relative path must be valid UTF-8")?
                .replace('\\', "/");
            files.insert(relative, path);
        } else {
            bail!(
                "unsupported filesystem entry in closure: {}",
                path.display()
            );
        }
    }
    Ok(())
}

pub(super) fn index_layer(data: &dyn AbstractData) -> Result<LayerPrimIndex> {
    let mut all_specs = data.spec_paths();
    all_specs.sort_by(|left, right| left.as_str().cmp(right.as_str()));

    let mut direct_nemeton_by_path: BTreeMap<SdfPath, NemetonKey> = BTreeMap::new();
    let mut first_nemeton: BTreeMap<NemetonKey, SdfPath> = BTreeMap::new();
    let mut duplicates = Vec::new();
    let mut prim_paths = Vec::new();
    let mut variant_specs = BTreeSet::new();
    let mut prim_children_order = BTreeMap::new();
    let mut prop_children_order = BTreeMap::new();

    for path in &all_specs {
        let Some(spec_type) = data.spec_type(path) else {
            continue;
        };
        if path.has_variant_selection()
            || matches!(spec_type, SpecType::Variant | SpecType::VariantSet)
        {
            variant_specs.insert(path.clone());
            continue;
        }
        if matches!(spec_type, SpecType::PseudoRoot | SpecType::Prim) {
            if let Some(children) = read_token_vec(data, path, ChildrenKey::PrimChildren.as_str())?
            {
                prim_children_order.insert(path.as_str().to_owned(), children);
            }
            if spec_type == SpecType::Prim {
                if let Some(props) =
                    read_token_vec(data, path, ChildrenKey::PropertyChildren.as_str())?
                {
                    prop_children_order.insert(path.as_str().to_owned(), props);
                }
                if let Some(key) = read_nemeton_key(data, path)? {
                    if let Some(existing) = first_nemeton.get(&key) {
                        duplicates.push((
                            key.clone(),
                            existing.as_str().to_owned(),
                            path.as_str().to_owned(),
                        ));
                    } else {
                        first_nemeton.insert(key.clone(), path.clone());
                    }
                    direct_nemeton_by_path.insert(path.clone(), key);
                }
                prim_paths.push(path.clone());
            }
        }
    }

    let mut by_identity = BTreeMap::new();
    for path in prim_paths {
        let identity = if let Some(key) = direct_nemeton_by_path.get(&path) {
            PrimIdentity::Nemeton(key.clone())
        } else if let Some((ancestor_key, relative_subpath)) =
            nearest_nemeton_ancestor(&path, &direct_nemeton_by_path)
        {
            PrimIdentity::UnderNemeton {
                ancestor: ancestor_key,
                relative_subpath,
            }
        } else {
            PrimIdentity::Path(path.as_str().to_owned())
        };
        by_identity.entry(identity).or_insert(path);
    }

    Ok(LayerPrimIndex {
        by_identity,
        duplicates,
        prim_children_order,
        prop_children_order,
        variant_specs,
    })
}

fn nearest_nemeton_ancestor(
    path: &SdfPath,
    direct_nemeton: &BTreeMap<SdfPath, NemetonKey>,
) -> Option<(NemetonKey, String)> {
    let mut current = path.parent()?;
    while !current.is_abs_root() {
        if let Some(key) = direct_nemeton.get(&current) {
            let suffix = path.as_str().strip_prefix(current.as_str())?;
            return Some((key.clone(), suffix.to_owned()));
        }
        current = current.parent()?;
    }
    None
}

fn read_nemeton_key(data: &dyn AbstractData, path: &SdfPath) -> Result<Option<NemetonKey>> {
    let Some(custom_data) = data
        .try_field(path, FieldKey::CustomData.as_str())
        .with_context(|| format!("read customData at '{}'", path.as_str()))?
    else {
        return Ok(None);
    };
    let Value::Dictionary(dict) = custom_data.as_ref() else {
        return Ok(None);
    };
    let Some(Value::Dictionary(nemeton)) = dict.get(NEMETON_CUSTOM_DATA_KEY) else {
        return Ok(None);
    };
    let Some(id) = read_dict_text(nemeton, "id") else {
        return Ok(None);
    };
    let Some(role) = read_dict_text(nemeton, "role") else {
        return Ok(None);
    };
    let source = read_dict_text(nemeton, "source").unwrap_or_else(|| "unknown".to_owned());
    Ok(Some(NemetonKey { source, role, id }))
}

fn read_dict_text(dict: &Dictionary, key: &str) -> Option<String> {
    let raw = match dict.get(key)? {
        Value::String(text) => text.as_str(),
        Value::Token(token) => token.as_str(),
        _ => return None,
    };
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(super) fn read_token_vec(
    data: &dyn AbstractData,
    path: &SdfPath,
    field: &str,
) -> Result<Option<Vec<String>>> {
    let Some(value) = data
        .try_field(path, field)
        .with_context(|| format!("read field '{field}' at '{}'", path.as_str()))?
    else {
        return Ok(None);
    };
    match value.as_ref() {
        Value::TokenVec(tokens) => Ok(Some(
            tokens
                .iter()
                .map(|token| token.as_str().to_owned())
                .collect(),
        )),
        _ => Ok(None),
    }
}

pub(super) fn collect_prim_property_specs(
    data: &dyn AbstractData,
    prim_path: &SdfPath,
) -> Result<BTreeMap<String, PropertySnapshot>> {
    let mut out = BTreeMap::new();
    let Some(prop_names) = read_token_vec(data, prim_path, ChildrenKey::PropertyChildren.as_str())?
    else {
        return Ok(out);
    };
    for prop_name in prop_names {
        let prop_path = prim_path
            .append_property(prop_name.as_str())
            .with_context(|| {
                format!("build property path '{}.{}'", prim_path.as_str(), prop_name)
            })?;
        if let Some(snapshot) = snapshot_single_spec(data, &prop_path)? {
            out.insert(prop_name, snapshot);
        }
    }
    Ok(out)
}

pub(super) fn snapshot_single_spec(
    data: &dyn AbstractData,
    path: &SdfPath,
) -> Result<Option<PropertySnapshot>> {
    let Some(spec_type) = data.spec_type(path) else {
        return Ok(None);
    };
    let mut fields = BTreeMap::new();
    if let Some(names) = data.list_fields(path) {
        for name in names {
            if let Some(value) = read_field_owned(data, path, &name)? {
                fields.insert(name, value);
            }
        }
    }
    Ok(Some(PropertySnapshot { spec_type, fields }))
}

pub(super) fn is_strict_descendant(path: &str, ancestor: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn collect_prim_subtree_map(data: &dyn AbstractData, root: &SdfPath) -> BTreeMap<String, SdfPath> {
    let root_str = root.as_str();
    let mut subtree = BTreeMap::new();
    for path in data.spec_paths() {
        let Some(spec_type) = data.spec_type(&path) else {
            continue;
        };
        if spec_type != SpecType::Prim || path.has_variant_selection() {
            continue;
        }
        let path_str = path.as_str();
        if path_str == root_str {
            subtree.insert(String::new(), path);
        } else if is_strict_descendant(path_str, root_str)
            && let Some(suffix) = path_str.strip_prefix(root_str)
        {
            subtree.insert(suffix.to_owned(), path);
        }
    }
    subtree
}

pub(super) fn subtree_prims_and_properties_equal(
    left_data: &dyn AbstractData,
    left_root: &SdfPath,
    right_data: &dyn AbstractData,
    right_root: &SdfPath,
) -> Result<bool> {
    let left_map = collect_prim_subtree_map(left_data, left_root);
    let right_map = collect_prim_subtree_map(right_data, right_root);
    if left_map.len() != right_map.len() {
        return Ok(false);
    }
    for (rel_suffix, left_path) in &left_map {
        let Some(right_path) = right_map.get(rel_suffix) else {
            return Ok(false);
        };
        if !prim_and_properties_equal(left_data, left_path, right_data, right_path)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn prim_and_properties_equal(
    left_data: &dyn AbstractData,
    left_path: &SdfPath,
    right_data: &dyn AbstractData,
    right_path: &SdfPath,
) -> Result<bool> {
    let left_fields = read_non_structural_fields(left_data, left_path)?;
    let right_fields = read_non_structural_fields(right_data, right_path)?;
    if left_fields != right_fields {
        return Ok(false);
    }
    let left_props = collect_prim_property_specs(left_data, left_path)?;
    let right_props = collect_prim_property_specs(right_data, right_path)?;
    Ok(left_props == right_props)
}

fn read_non_structural_fields(
    data: &dyn AbstractData,
    path: &SdfPath,
) -> Result<BTreeMap<String, Value>> {
    let mut fields = BTreeMap::new();
    if let Some(names) = data.list_fields(path) {
        for name in names {
            if is_structural_children_field(&name) {
                continue;
            }
            if let Some(value) = read_field_owned(data, path, &name)? {
                fields.insert(name, value);
            }
        }
    }
    Ok(fields)
}

pub(super) fn read_field_owned(
    data: &dyn AbstractData,
    path: &SdfPath,
    field: &str,
) -> Result<Option<Value>> {
    Ok(data
        .try_field(path, field)
        .with_context(|| format!("read field '{field}' at '{}'", path.as_str()))?
        .map(|cow| cow.into_owned()))
}

pub(super) fn open_usda_layer(path: &Path) -> Result<Layer> {
    let path_str = path
        .to_str()
        .context("USDA layer path must be valid UTF-8")?;
    Layer::open(path_str).with_context(|| format!("open USDA layer '{}'", path.display()))
}

pub(super) fn copy_closure_file(
    source_root: &Path,
    dest_root: &Path,
    rel_path: &str,
) -> Result<()> {
    let src = source_root.join(rel_path);
    let dst = dest_root.join(rel_path);
    ensure!(
        src.is_file(),
        "expected closure file missing at '{}'",
        src.display()
    );
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(&src, &dst).with_context(|| {
        format!(
            "copy closure file '{}' to '{}'",
            src.display(),
            dst.display()
        )
    })?;
    Ok(())
}

pub(in crate::project::models::reimport) fn compute_changed_relative_paths(
    ours_dir: &Path,
    merged_dir: &Path,
) -> Result<Vec<String>> {
    let ours_map = collect_closure_map(ours_dir)?;
    let merged_map = collect_closure_map(merged_dir)?;
    let mut all = BTreeSet::new();
    all.extend(ours_map.keys().cloned());
    all.extend(merged_map.keys().cloned());

    let mut changed = Vec::new();
    for rel in all {
        let ours_bytes = ours_map.get(&rel).map(fs::read).transpose()?;
        let merged_bytes = merged_map.get(&rel).map(fs::read).transpose()?;
        if ours_bytes != merged_bytes {
            changed.push(rel);
        }
    }
    Ok(changed)
}

pub(super) fn is_structural_children_field(name: &str) -> bool {
    name == ChildrenKey::PrimChildren.as_str()
        || name == ChildrenKey::PropertyChildren.as_str()
        || name == ChildrenKey::VariantChildren.as_str()
        || name == ChildrenKey::VariantSetChildren.as_str()
}

pub(super) fn is_mergeable_dictionary_field(name: &str, is_pseudo_root: bool) -> bool {
    name == FieldKey::CustomData.as_str()
        || name == FieldKey::AssetInfo.as_str()
        || (is_pseudo_root && name == FieldKey::CustomLayerData.as_str())
}

pub(super) fn all_none_or_dict(
    base: &Option<Value>,
    ours: &Option<Value>,
    theirs: &Option<Value>,
) -> bool {
    [base, ours, theirs]
        .into_iter()
        .all(|val| matches!(val, None | Some(Value::Dictionary(_))))
}

pub(super) fn as_dict(value: &Option<Value>) -> Option<&Dictionary> {
    match value {
        Some(Value::Dictionary(dict)) => Some(dict),
        _ => None,
    }
}

pub(super) fn is_mesh_geometry_property(prop_name: &str) -> bool {
    matches!(
        prop_name,
        "points"
            | "faceVertexCounts"
            | "faceVertexIndices"
            | "normals"
            | "extent"
            | "doubleSided"
            | "orientation"
            | "subdivisionScheme"
            | "holeIndices"
            | "creaseIndices"
            | "creaseLengths"
            | "creaseSharpnesses"
            | "cornerIndices"
            | "cornerSharpnesses"
    ) || prop_name.starts_with("primvars:")
}

pub(super) fn classify_field_conflict(
    field_name: &str,
    is_relationship: bool,
    ours: Option<&Value>,
    theirs: Option<&Value>,
) -> ReimportConflictKind {
    if is_composition_or_ordering_field(field_name)
        || ours.is_some_and(is_list_op_value)
        || theirs.is_some_and(is_list_op_value)
    {
        return ReimportConflictKind::CompositionOrOrderingConflict;
    }
    if is_relationship
        || matches!(
            field_name,
            "typeName" | "kind" | "specifier" | "connectionPaths" | "targetPaths"
        )
        || field_name.ends_with(".typeName")
        || field_name.ends_with(".connectionPaths")
        || field_name.ends_with(".targetPaths")
    {
        return ReimportConflictKind::TypeOrRelationshipConflict;
    }
    ReimportConflictKind::FieldBothModified
}

fn is_composition_or_ordering_field(name: &str) -> bool {
    matches!(
        name,
        "references"
            | "payload"
            | "inheritPaths"
            | "specializes"
            | "subLayers"
            | "subLayerOffsets"
            | "variantSetNames"
            | "variantSelection"
            | "relocates"
            | "layerRelocates"
            | "primOrder"
            | "propertyOrder"
            | "apiSchemas"
            | "clips"
            | "clipSets"
    )
}

fn is_list_op_value(value: &Value) -> bool {
    matches!(
        value,
        Value::TokenListOp(_)
            | Value::StringListOp(_)
            | Value::PathListOp(_)
            | Value::ReferenceListOp(_)
            | Value::IntListOp(_)
            | Value::Int64ListOp(_)
            | Value::UIntListOp(_)
            | Value::UInt64ListOp(_)
            | Value::PayloadListOp(_)
            | Value::UnregisteredValueListOp(_)
    )
}

pub(super) fn deterministic_conflict_id(
    layer_path: &str,
    subject: &str,
    field: Option<&str>,
    kind: ReimportConflictKind,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nemeton-reimport-conflict-v1\0");
    hasher.update(layer_path.as_bytes());
    hasher.update(b"\0");
    hasher.update(subject.as_bytes());
    hasher.update(b"\0");
    if let Some(field) = field {
        hasher.update(field.as_bytes());
    }
    hasher.update(b"\0");
    hasher.update(format!("{kind:?}").as_bytes());
    let hex = hasher.finalize().to_hex();
    format!("conflict:{}", &hex.as_str()[..16])
}

pub(super) fn summarize_value(value: &Value) -> String {
    let raw = format!("{value:?}");
    if raw.chars().count() > 96 {
        let prefix: String = raw.chars().take(93).collect();
        format!("{prefix}...")
    } else {
        raw
    }
}

pub(super) fn summarize_property_snapshot(snapshot: &PropertySnapshot) -> String {
    if let Some(default_val) = snapshot.fields.get(FieldKey::Default.as_str()) {
        summarize_value(default_val)
    } else {
        format!(
            "{:?} ({} fields)",
            snapshot.spec_type,
            snapshot.fields.len()
        )
    }
}

pub(super) fn copy_whole_prim_and_props(
    source_data: &dyn AbstractData,
    src_prim: &SdfPath,
    out: &mut dyn AbstractData,
    dst_prim: &SdfPath,
    surviving_prims: &mut BTreeSet<SdfPath>,
    surviving_props: &mut BTreeMap<SdfPath, BTreeSet<String>>,
) -> Result<()> {
    let spec_type = source_data
        .spec_type(src_prim)
        .with_context(|| format!("missing prim spec '{}'", src_prim.as_str()))?;
    out.create_spec(dst_prim.clone(), spec_type);
    surviving_prims.insert(dst_prim.clone());
    if let Some(fields) = source_data.list_fields(src_prim) {
        for field in fields {
            if is_structural_children_field(&field) {
                continue;
            }
            if let Some(value) = read_field_owned(source_data, src_prim, &field)? {
                out.set_field(dst_prim, &field, value);
            }
        }
    }
    if let Some(props) = read_token_vec(
        source_data,
        src_prim,
        ChildrenKey::PropertyChildren.as_str(),
    )? {
        for prop_name in props {
            copy_property_spec(
                source_data,
                src_prim,
                out,
                dst_prim,
                &prop_name,
                surviving_props,
            )?;
        }
    }
    Ok(())
}

pub(super) fn copy_property_spec(
    source_data: &dyn AbstractData,
    src_prim: &SdfPath,
    out: &mut dyn AbstractData,
    dst_prim: &SdfPath,
    prop_name: &str,
    surviving_props: &mut BTreeMap<SdfPath, BTreeSet<String>>,
) -> Result<()> {
    let src_prop = src_prim.append_property(prop_name)?;
    let Some(spec_type) = source_data.spec_type(&src_prop) else {
        return Ok(());
    };
    let dst_prop = dst_prim.append_property(prop_name)?;
    out.create_spec(dst_prop.clone(), spec_type);
    if let Some(fields) = source_data.list_fields(&src_prop) {
        for field in fields {
            if let Some(value) = read_field_owned(source_data, &src_prop, &field)? {
                out.set_field(&dst_prop, &field, value);
            }
        }
    }
    surviving_props
        .entry(dst_prim.clone())
        .or_default()
        .insert(prop_name.to_owned());
    Ok(())
}

pub(super) fn copy_single_spec(
    source_data: &dyn AbstractData,
    out: &mut dyn AbstractData,
    path_str: &str,
) -> Result<()> {
    let path = SdfPath::new(path_str)?;
    let Some(spec_type) = source_data.spec_type(&path) else {
        return Ok(());
    };
    out.create_spec(path.clone(), spec_type);
    if let Some(fields) = source_data.list_fields(&path) {
        for field in fields {
            if let Some(value) = read_field_owned(source_data, &path, &field)? {
                out.set_field(&path, &field, value);
            }
        }
    }
    Ok(())
}

pub(super) fn order_children(
    surviving: &BTreeSet<String>,
    ours_order: Option<&Vec<String>>,
    theirs_order: Option<&Vec<String>>,
) -> Vec<String> {
    let mut ordered = Vec::with_capacity(surviving.len());
    let mut seen = BTreeSet::new();
    for preferred in [ours_order, theirs_order].into_iter().flatten() {
        for name in preferred {
            if surviving.contains(name) && seen.insert(name.clone()) {
                ordered.push(name.clone());
            }
        }
    }
    for name in surviving {
        if seen.insert(name.clone()) {
            ordered.push(name.clone());
        }
    }
    ordered
}
