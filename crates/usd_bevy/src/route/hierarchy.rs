//! Semantic hierarchy metadata projected from the authoritative USD Stage.

use bevy::prelude::{Entity, World};
use openusd::usd::PrimPredicate;
use openusd::vt::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::RouteCtx;
use super::UsdDisplayName;
use crate::prim_ref::{
    USDHUB_HIERARCHY_ROLE_METADATA, USDHUB_TRANSPARENT_SOURCE_ROLE, UsdHierarchyTarget,
    UsdTransparentHierarchyNode,
};

const DISPLAY_NAME_FIELD: &str = "ui:displayName";
const STANDARD_DISPLAY_NAME_FIELD: &str = "displayName";
const UI_HINTS_FIELD: &str = "uiHints";
const TARGET_KIND_FIELD: &str = "usdhub:targetKind";
const TARGET_ID_FIELD: &str = "usdhub:targetId";

static NEXT_HIERARCHY_METADATA_REVISION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default, Clone, Eq, PartialEq)]
struct StageMetadataKey {
    root_ptr: usize,
    session_ptr: usize,
    root_identifier: String,
}

/// Stage-owned metadata projected into Bevy is indexed once per composed Stage.
///
/// The composed attribute query remains authoritative for ordinary authored
/// attributes. The index covers the legacy prim-spec metadata representation,
/// whose value is otherwise only available by scanning every layer in the
/// stack. Each prim-stack site is recorded under the composed Stage path, so
/// referenced descendants keep their display names after namespace mapping.
/// Keeping that work at cache-build time makes the per-prim projection read
/// O(1), independent of the number of layers.
#[derive(bevy::ecs::resource::Resource, Debug, Default, Clone)]
pub(crate) struct HierarchyMetadataIndex {
    stage_key: Option<StageMetadataKey>,
    revision: u64,
    display_names: HashMap<String, String>,
}

/// Monotonic revision of the live Stage represented by the cached metadata index.
///
/// Never reuses per-`LiveStage` batch revision numbers across stage lifetimes,
/// preventing cross-session collisions when a second stage opens in the same
/// `World`.
#[derive(bevy::ecs::resource::Resource, Debug, Default, Clone, Copy, Eq, PartialEq)]
pub(crate) struct HierarchyMetadataRevision(pub(crate) u64);

/// Live stage identity `(session_id, stage_generation)` associated with the
/// cached metadata index so stage replacement or teardown never suffers ABA
/// pointer reuse even when OpenUSD layer allocations reuse freed addresses.
#[derive(bevy::ecs::resource::Resource, Debug, Default, Clone, Copy, Eq, PartialEq)]
struct HierarchyMetadataStageIdentity(Option<(u64, u64)>);

#[cfg(test)]
#[path = "../../tests/unit/route/hierarchy_support.rs"]
mod test_support;

pub(super) fn prepare_metadata_index(stage: &openusd::usd::Stage, world: &mut World) {
    let stage_key = stage_cache_key(stage);
    let revision = world
        .get_resource::<HierarchyMetadataRevision>()
        .map_or(0, |revision| revision.0);
    let needs_rebuild = match (
        stage_key.as_ref(),
        world.get_resource::<HierarchyMetadataIndex>(),
    ) {
        (Some(key), Some(index)) => {
            index.stage_key.as_ref() != Some(key) || index.revision != revision
        }
        _ => true,
    };
    if needs_rebuild {
        world.insert_resource(build_metadata_index(stage, stage_key, revision));
    }
}

fn stage_cache_key(stage: &openusd::usd::Stage) -> Option<StageMetadataKey> {
    let root_layer = stage.root_layer();
    let root_guard = root_layer.try_borrow().ok()?;
    let root_ptr = std::ptr::from_ref(&*root_guard) as usize;
    let session_ptr = match stage.session_layer() {
        Some(handle) => {
            let guard = handle.try_borrow().ok()?;
            std::ptr::from_ref(&*guard) as usize
        }
        None => 0,
    };
    Some(StageMetadataKey {
        root_ptr,
        session_ptr,
        root_identifier: root_layer.identifier().to_owned(),
    })
}

pub(super) fn invalidate_metadata_index(world: &mut World) {
    let next = NEXT_HIERARCHY_METADATA_REVISION.fetch_add(1, Ordering::Relaxed);
    world.insert_resource(HierarchyMetadataRevision(next));
}

pub(super) fn clear_metadata_index(world: &mut World) {
    world.remove_resource::<HierarchyMetadataIndex>();
    world.remove_resource::<HierarchyMetadataStageIdentity>();
    invalidate_metadata_index(world);
}

pub(super) fn sync_metadata_stage_identity(world: &mut World, stage_identity: (u64, u64)) {
    let matches = world
        .get_resource::<HierarchyMetadataStageIdentity>()
        .is_some_and(|current| current.0 == Some(stage_identity));
    if !matches {
        clear_metadata_index(world);
        world.insert_resource(HierarchyMetadataStageIdentity(Some(stage_identity)));
    }
}

fn build_metadata_index(
    stage: &openusd::usd::Stage,
    stage_key: Option<StageMetadataKey>,
    revision: u64,
) -> HierarchyMetadataIndex {
    let mut display_names = HashMap::new();
    let _ = stage.traverse(PrimPredicate::ALL, |composed_path| {
        if let Ok(Some(value)) = read_prim_metadata_display_name(stage, &composed_path) {
            display_names.insert(composed_path.as_str().to_owned(), value);
        }
    });
    HierarchyMetadataIndex {
        stage_key,
        revision,
        display_names,
    }
}

/// Project semantic labels and explicit USDHub implementation roles alongside
/// the normal visibility route. These components are disposable projections;
/// the composed Stage remains authoritative for both values.
pub(super) fn apply_metadata(ctx: &RouteCtx, world: &mut World, entity: Entity) {
    prepare_metadata_index(ctx.stage, world);
    let display_name = read_display_name(ctx, world.get_resource::<HierarchyMetadataIndex>());
    let transparent_source = read_transparent_source(ctx).unwrap_or(false);
    let target = read_target(ctx).ok().flatten();

    let Ok(mut entity) = world.get_entity_mut(entity) else {
        return;
    };
    if let Some(display_name) = display_name {
        entity.insert(UsdDisplayName(display_name));
    } else {
        entity.remove::<UsdDisplayName>();
    }
    if transparent_source {
        entity.insert(UsdTransparentHierarchyNode);
    } else {
        entity.remove::<UsdTransparentHierarchyNode>();
    }
    if let Some(target) = target {
        entity.insert(target);
    } else {
        entity.remove::<UsdHierarchyTarget>();
    }
}

/// Read display-name metadata in strict precedence order:
/// 1. `ui:displayName` attribute
/// 2. `ui:displayName` legacy prim-spec metadata
/// 3. standard OpenUSD prim metadata `displayName`
/// 4. `uiHints.displayName`
/// 5. raw prim name fallback (returned as `None`).
///
/// The index is prepared at the Stage→Bevy projection boundary, so per-prim
/// reads remain O(1) without rescanning the layer stack.
fn as_text(value: Value) -> Option<String> {
    crate::read::util::decode_metadata_string(&value)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn decode_ui_hints_display_name(value: Value) -> Option<String> {
    match value {
        Value::Dictionary(entries) => entries
            .get(STANDARD_DISPLAY_NAME_FIELD)
            .cloned()
            .and_then(as_text),
        _ => None,
    }
}

fn read_display_name(ctx: &RouteCtx, index: Option<&HierarchyMetadataIndex>) -> Option<String> {
    read_attribute_display_name(ctx)
        .ok()
        .flatten()
        .or_else(|| index?.display_names.get(ctx.prim_str()).cloned())
}

fn read_attribute_display_name(ctx: &RouteCtx) -> anyhow::Result<Option<String>> {
    Ok(ctx
        .stage
        .prim(ctx.path.clone())?
        .attribute(DISPLAY_NAME_FIELD)
        .get::<Value>()?
        .and_then(as_text))
}

fn read_prim_metadata_display_name(
    stage: &openusd::usd::Stage,
    composed_path: &openusd::sdf::Path,
) -> anyhow::Result<Option<String>> {
    let prim = stage.prim(composed_path.clone())?;
    if let Some(value) = read_prim_stack_field_text(&prim, DISPLAY_NAME_FIELD)? {
        return Ok(Some(value));
    }
    if let Some(value) = prim
        .metadata::<Value>(STANDARD_DISPLAY_NAME_FIELD)?
        .and_then(as_text)
    {
        return Ok(Some(value));
    }
    if let Some(value) = read_prim_stack_field_text(&prim, STANDARD_DISPLAY_NAME_FIELD)? {
        return Ok(Some(value));
    }
    if let Some(value) = prim
        .metadata::<Value>(UI_HINTS_FIELD)?
        .and_then(decode_ui_hints_display_name)
    {
        return Ok(Some(value));
    }
    read_prim_stack_ui_hints_display_name(&prim)
}

fn read_prim_stack_field_text(
    prim: &openusd::usd::Prim,
    field: &str,
) -> anyhow::Result<Option<String>> {
    // Prim::prim_stack is strength ordered; keep the first decodable opinion
    // at the composed path, including references. A failed read is not absence.
    for site in prim.prim_stack()? {
        let Some(spec) = site.layer.prim(site.path.clone())? else {
            continue;
        };
        let Some(value) = spec.field(field)? else {
            continue;
        };
        if let Some(value) = as_text(value) {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn read_prim_stack_ui_hints_display_name(
    prim: &openusd::usd::Prim,
) -> anyhow::Result<Option<String>> {
    for site in prim.prim_stack()? {
        let Some(spec) = site.layer.prim(site.path.clone())? else {
            continue;
        };
        let Some(value) = spec.field(UI_HINTS_FIELD)? else {
            continue;
        };
        if let Some(value) = decode_ui_hints_display_name(value) {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn read_target(ctx: &RouteCtx) -> anyhow::Result<Option<UsdHierarchyTarget>> {
    Ok(ctx
        .stage
        .prim(ctx.path.clone())?
        .metadata::<Value>("customData")?
        .and_then(|value| match value {
            Value::Dictionary(data) => Some(UsdHierarchyTarget::new(
                data.get(TARGET_KIND_FIELD)?.as_str()?,
                data.get(TARGET_ID_FIELD)?.as_str()?,
            )),
            _ => None,
        })
        .filter(|target| !target.kind.is_empty() && !target.id.is_empty()))
}

fn read_transparent_source(ctx: &RouteCtx) -> anyhow::Result<bool> {
    Ok(ctx
        .stage
        .prim(ctx.path.clone())?
        .metadata::<Value>("customData")?
        .and_then(|value| match value {
            Value::Dictionary(data) => data
                .get(USDHUB_HIERARCHY_ROLE_METADATA)
                .and_then(Value::as_str)
                .map(|value| value == USDHUB_TRANSPARENT_SOURCE_ROLE),
            _ => None,
        })
        .unwrap_or(false))
}

pub(super) fn read_authored_hierarchy_metadata(
    stage: &openusd::usd::Stage,
    prim_path: &str,
) -> anyhow::Result<super::AuthoredHierarchyMetadata> {
    let path = openusd::sdf::path(prim_path)?;
    let prim = stage.prim(path.clone())?;
    anyhow::ensure!(
        prim.is_defined()?,
        "cached hierarchy prim {prim_path} is not defined in the composed Stage"
    );
    let ctx = RouteCtx::new(stage, &path);
    let display_name = match read_attribute_display_name(&ctx)? {
        Some(name) => Some(name),
        None => read_prim_metadata_display_name(stage, &path)?,
    };
    let type_name = prim.type_name()?.map(|token| token.as_str().to_owned());
    let authored_visible = !matches!(
        crate::read::geom::read_visibility_at(stage, &path, None)?,
        crate::read::geom::VisibilityState::Invisible
    );
    let transparent = read_transparent_source(&ctx)?;
    let unloaded_payload = !prim.is_loaded()?;
    Ok(super::AuthoredHierarchyMetadata {
        display_name,
        target: read_target(&ctx)?,
        type_name,
        authored_visible,
        transparent,
        unloaded_payload,
    })
}
