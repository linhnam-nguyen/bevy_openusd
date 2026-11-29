//! Native viewer projection scheduling defaults.

use std::time::Duration;

use bevy::prelude::App;
use usd_bevy::{ProjectionBudget, live::InitialProjectionBudget};

use crate::viewport::rendering::residency::ResidencyPlugin;

pub(super) fn configure(app: &mut App) {
    app.insert_resource(ProjectionBudget::time(Duration::from_millis(8)))
        .insert_resource(InitialProjectionBudget(ProjectionBudget::unlimited()));
    if !app.is_plugin_added::<ResidencyPlugin>() {
        app.add_plugins(ResidencyPlugin);
    }
}
