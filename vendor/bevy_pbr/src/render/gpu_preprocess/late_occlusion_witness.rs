//! Optional observation of the native opaque late Hi-Z dispatch encoding.
//! No observation is installed by default; no rendering policy is changed.
use bevy_ecs::prelude::Resource;
use bevy_render::view::RetainedViewEntity;
use std::sync::Mutex;

#[derive(Resource, Default)]
pub struct LateOcclusionDispatchWitness(Mutex<Vec<RetainedViewEntity>>);

impl LateOcclusionDispatchWitness {
    pub fn clear(&self) {
        if let Ok(mut views) = self.0.lock() {
            views.clear();
        }
    }

    pub(super) fn record(&self, view: RetainedViewEntity) {
        if let Ok(mut views) = self.0.lock()
            && !views.contains(&view)
        {
            views.push(view);
        }
    }

    /// Returns `Some(true)` if the view encoded a late opaque Hi-Z dispatch
    /// since the last clear, `Some(false)` if healthy and not encoded, or
    /// `None` if the witness mutex has been poisoned.
    pub fn was_encoded(&self, view: &RetainedViewEntity) -> Option<bool> {
        let views = self.0.lock().ok()?;
        Some(views.contains(view))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/render/gpu_preprocess/late_occlusion_witness_tests.rs"]
mod tests;
