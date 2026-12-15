//! Renderer-local inspection request, scoped to an admitted stage generation.

use bevy::prelude::Resource;
use viewport_protocol::RenderMode;

#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct InspectionTransparency {
    request: Option<(u64, f32)>,
}

impl InspectionTransparency {
    /// Only the admitted interaction owner may call this setter after checking
    /// its action token, stage and selection revisions. An absent opacity
    /// disables the effect; invalid requests leave the previous state intact.
    pub(crate) fn set(
        &mut self,
        stage_generation: u64,
        opacity: Option<f32>,
    ) -> Result<(), &'static str> {
        if let Some(opacity) = opacity {
            if stage_generation == 0 || !opacity.is_finite() || !(0.0..1.0).contains(&opacity) {
                return Err("inspection requires a live stage and finite opacity in [0, 1)");
            }
            self.request = Some((stage_generation, opacity));
        } else {
            self.request = None;
        }
        Ok(())
    }

    pub(crate) fn retire_unless(&mut self, generation: Option<u64>) {
        if self
            .request
            .is_some_and(|(stage, _)| Some(stage) != generation)
        {
            self.request = None;
        }
    }

    /// Unsupported presentation modes do not advertise inspection. Requests
    /// from a retired stage can never leak onto a newly admitted stage.
    pub(crate) fn opacity(&self, generation: u64, mode: RenderMode) -> Option<f32> {
        if !matches!(mode, RenderMode::Shaded | RenderMode::UniformColor) {
            return None;
        }
        self.request
            .filter(|(stage, _)| *stage == generation)
            .map(|(_, opacity)| opacity)
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/section_box/inspection_tests.rs"]
mod tests;
