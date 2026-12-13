use bevy::app::{App, Plugin, Update};
use bevy::ecs::{message::MessageWriter, resource::Resource, system::Res};
use bevy::input::{ButtonInput, mouse::MouseButton};

use super::{GizmoDragStarted, GizmoDragging};

/// The host supplies ordered gizmo samples through its own input authority.
#[derive(Resource, Default)]
pub struct ExternalGizmoInput {
    pub(super) sampled: bool,
}

pub struct MouseGizmoInteractionPlugin;
impl Plugin for MouseGizmoInteractionPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, mouse_interact_gizmo);
    }
}

fn mouse_interact_gizmo(
    mouse: Res<ButtonInput<MouseButton>>,
    external: Option<Res<ExternalGizmoInput>>,
    mut drag_started: MessageWriter<GizmoDragStarted>,
    mut dragging: MessageWriter<GizmoDragging>,
) {
    if external.is_some() {
        return;
    }
    if mouse.just_pressed(MouseButton::Left) {
        drag_started.write_default();
    }

    if mouse.pressed(MouseButton::Left) {
        dragging.write_default();
    }
}
