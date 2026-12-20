//! Material component types registered by the real PBR material plugins.
//! No scene entities, visibility state or material values are duplicated here.
use bevy_ecs::{component::ComponentId, prelude::Resource, world::EntityRef};

#[derive(Resource, Default)]
pub struct MaterialRouteRegistry {
    standard: Option<ComponentId>,
    custom: Vec<ComponentId>,
}

impl MaterialRouteRegistry {
    pub(super) fn register(&mut self, component: ComponentId, standard: bool) {
        if standard {
            self.standard = Some(component);
        } else if !self.custom.contains(&component) {
            self.custom.push(component);
        }
    }

    /// Require exactly the ordinary registered standard-material route.
    /// Reject entities carrying a competing registered custom material even
    /// when they also carry a standard material.
    pub fn is_standard_only(&self, entity: &EntityRef<'_>) -> bool {
        self.standard
            .is_some_and(|component| entity.contains_id(component))
            && !self
                .custom
                .iter()
                .any(|component| entity.contains_id(*component))
    }
}
