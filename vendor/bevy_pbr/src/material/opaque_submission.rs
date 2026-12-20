//! Optional proof of actual direct opaque draw-command submission.
//!
//! The tail of DrawMaterial runs only after every preceding render command,
//! including DrawMesh, returned Success. No receipt is inferred from queue or
//! visibility membership, and indirect or multi-instance draws cannot certify
//! one physical entity. No observation resource is installed by default.
use std::{any::TypeId, collections::HashSet, sync::Mutex};

use bevy_core_pipeline::core_3d::Opaque3d;
use bevy_ecs::{
    prelude::{Entity, Resource},
    system::{SystemParamItem, lifetimeless::SRes},
};
use bevy_render::render_phase::{
    PhaseItem, PhaseItemExtraIndex, RenderCommand, RenderCommandResult, TrackedRenderPass,
};

struct Observation {
    view: Entity,
    sequence: u64,
    expected: HashSet<Entity>,
    submitted: HashSet<Entity>,
    uncertain: bool,
}

/// Optional, single-render-pass observation of the exact opaque population.
#[derive(Resource, Default)]
pub struct OpaqueDirectDrawWitness(Mutex<Option<Observation>>);

impl OpaqueDirectDrawWitness {
    /// Clear any unfinished observation at the beginning of render preparation.
    pub fn disarm(&self) {
        if let Ok(mut observation) = self.0.lock() {
            *observation = None;
        }
    }

    /// Arm one request for the render-world view and its qualified main entities.
    pub fn arm(&self, view: Entity, sequence: u64, expected: HashSet<Entity>) -> bool {
        let Ok(mut observation) = self.0.lock() else {
            return false;
        };
        *observation = Some(Observation {
            view,
            sequence,
            expected,
            submitted: HashSet::new(),
            uncertain: false,
        });
        true
    }

    fn record(&self, view: Entity, entity: Entity, direct: bool) {
        if let Ok(mut observation) = self.0.lock()
            && let Some(active) = observation.as_mut().filter(|active| active.view == view)
        {
            if !direct || !active.expected.contains(&entity) || !active.submitted.insert(entity) {
                active.uncertain = true;
            }
        }
    }

    /// Consume the proof after the opaque pass. A missing, unexpected, duplicate
    /// or indirect draw rejects the entire observation rather than replaying it.
    pub fn take_complete(&self, view: Entity, sequence: u64) -> bool {
        let Ok(mut observation) = self.0.lock() else {
            return false;
        };
        observation.take().is_some_and(|active| {
            active.view == view
                && active.sequence == sequence
                && !active.uncertain
                && active.submitted == active.expected
        })
    }
}

/// DrawMaterial's optional observation tail; it does not change drawing.
pub struct RecordDirectOpaqueDraw;

impl<P: PhaseItem> RenderCommand<P> for RecordDirectOpaqueDraw {
    type Param = Option<SRes<OpaqueDirectDrawWitness>>;
    type ViewQuery = Entity;
    type ItemQuery = ();

    fn render<'w>(
        item: &P,
        view: Entity,
        _item_query: Option<()>,
        witness: SystemParamItem<'w, '_, Self::Param>,
        _pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        if let Some(witness) = witness
            && TypeId::of::<P>() == TypeId::of::<Opaque3d>()
        {
            let direct = item.batch_range().len() == 1
                && matches!(
                    item.extra_index(),
                    PhaseItemExtraIndex::None | PhaseItemExtraIndex::DynamicOffset(_)
                );
            witness.record(view, item.main_entity().id(), direct);
        }
        RenderCommandResult::Success
    }
}
