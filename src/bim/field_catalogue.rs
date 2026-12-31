use bevy::prelude::Resource;
use viewport_protocol::BimClassificationFieldCatalogue;

/// Current immutable model-wide classification field catalogue.
///
/// It is replaced only when semantic synchronization accepts a new snapshot,
/// and becomes ready once an authoritative catalogue has been published for
/// the active stage. Selection property responses never mutate this resource.
#[derive(Debug, Resource)]
pub(crate) struct BimClassificationFieldCatalogueState {
    catalogue: BimClassificationFieldCatalogue,
    ready: bool,
}

impl Default for BimClassificationFieldCatalogueState {
    fn default() -> Self {
        Self {
            catalogue: BimClassificationFieldCatalogue {
                semantic_revision: 0,
                fields: Vec::new(),
            },
            ready: false,
        }
    }
}

impl BimClassificationFieldCatalogueState {
    pub(crate) fn is_ready(&self) -> bool {
        self.ready
    }

    pub(crate) fn current(&self) -> &BimClassificationFieldCatalogue {
        &self.catalogue
    }

    pub(crate) fn replace(&mut self, catalogue: BimClassificationFieldCatalogue) -> bool {
        if self.ready && self.catalogue == catalogue {
            return false;
        }
        self.catalogue = catalogue;
        self.ready = true;
        true
    }

    pub(crate) fn clear(&mut self) -> bool {
        let changed = self.ready
            || !self.catalogue.fields.is_empty()
            || self.catalogue.semantic_revision != 0;
        self.catalogue = Self::default().catalogue;
        self.ready = false;
        changed
    }
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/field_catalogue_tests.rs"]
mod tests;
