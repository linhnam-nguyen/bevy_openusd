//! Renderer-neutral saved crop pose in canonical world units.
use serde::{Deserialize, Serialize};

pub const MIN_CROP_HALF_EXTENT: f32 = 0.0005;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropBoxPose {
    pub center: [f32; 3],
    pub half_extents: [f32; 3],
    pub rotation_xyzw: [f32; 4],
}

impl CropBoxPose {
    /// Reject malformed viewpoint data before it can enter renderer state.
    pub fn validated(mut self) -> Option<Self> {
        if !self.center.iter().all(|v| v.is_finite())
            || !self
                .half_extents
                .iter()
                .all(|v| v.is_finite() && *v >= MIN_CROP_HALF_EXTENT && (*v * 2.0).is_finite())
            || !self.rotation_xyzw.iter().all(|v| v.is_finite())
        {
            return None;
        }
        let norm = self
            .rotation_xyzw
            .iter()
            .map(|v| f64::from(*v).powi(2))
            .sum::<f64>()
            .sqrt();
        if norm <= 1e-12 || !norm.is_finite() {
            return None;
        }
        for value in &mut self.rotation_xyzw {
            *value = (f64::from(*value) / norm) as f32;
        }
        // Bound the inverse translation and rotated corner arithmetic, too.
        let radius = self
            .half_extents
            .iter()
            .map(|v| f64::from(*v).powi(2))
            .sum::<f64>()
            .sqrt();
        if self
            .center
            .iter()
            .any(|v| f64::from(v.abs()) + radius > f64::from(f32::MAX) * 0.25)
        {
            return None;
        }
        Some(self)
    }
}

/// None means no active crop. This is a viewpoint, not project visibility.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropViewState {
    pub pose: Option<CropBoxPose>,
    /// True only when the renderer has a qualified GPU cap path. Surface clipping alone does not qualify.
    pub section_caps_supported: bool,
    /// Whether either crop or object-section surface clipping is active.
    #[serde(default)]
    pub surface_clipping_active: bool,
    #[serde(default)]
    pub unsupported_surface_count: u32,
    /// Count of intersecting clipped surfaces that could not safely be capped.
    #[serde(default)]
    pub uncapped_surface_count: u32,
}

#[cfg(test)]
#[path = "../../../tests/unit/interaction/crop_view.rs"]
mod tests;
