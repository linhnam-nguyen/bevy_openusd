//! In-process implementation of the public viewport bridge contract.
//!
//! This module is decomposed as follows:
//! - [`state`]     — ECS resources and system-set enum
//! - [`plugin`]    — `ViewportBridgePlugin` registration and lifecycle systems
//! - [`query`]    — scene-query dispatch and semantic-search publishing
//! - [`commands`]  — `apply_viewport_commands` system
//! - [`editor`]    — editor command adaptation, authoring policy, mutations, and save
//! - [`tree`]      — `apply_tree_commands` and subtree-geometry helpers
//! - [`focus_bounds`] — focus bounds independent of visual payload residency
//! - [`helpers`]   — read-model builders and event emitters
//! - [`settings`]  — authoritative protocol settings state
//! - [`convert`]   — `editor_value_to_usd` JSON→USD conversion

mod bim;
mod commands;
pub(crate) mod convert;
mod editor;
mod focus_bounds;
mod helpers;
mod plugin;
mod query;
mod settings;
mod state;
mod tree;

#[cfg(test)]
#[path = "../../../tests/unit/viewport/api/bridge/tests/mod.rs"]
pub(super) mod tests;

pub(crate) use convert::editor_value_to_usd;
pub(crate) use editor::{
    mark_owner_document_saved, owner_document_is_dirty, owner_document_revision,
    save_owner_document,
};
pub(crate) use plugin::ViewportBridgePlugin;
pub(crate) use settings::ViewerSettingsState;
pub(crate) use state::ViewportBridgeSet;

pub(crate) fn reset_document_edit_state(world: &mut bevy::prelude::World) {
    if let Some(mut history) = world.get_resource_mut::<state::EditorHistories>() {
        *history = state::EditorHistories::default();
    }
    if let Some(mut mutations) = world.get_resource_mut::<state::RuntimeMutationCoordinator>() {
        mutations.reset();
    }
    if let Some(mut reposition) = world
        .get_resource_mut::<crate::viewport::navigation::import_reposition::ImportRepositionState>()
    {
        let _ = reposition.take_session();
    }
    if let Some(mut interaction) =
        world.get_resource_mut::<crate::viewport::navigation::interaction::InteractionState>()
    {
        interaction.end_import_reposition(None);
    }
}

pub(crate) use plugin::product_stage_lifecycle_hooks;
