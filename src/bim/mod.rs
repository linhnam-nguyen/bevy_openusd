//! Backend-owned BIM query and read-model service.
//!
//! This module borrows the current semantic snapshot. It does not author the
//! stage, mutate USD hierarchy, or run work on a Bevy render/update system.

mod classification;
mod field_catalogue;
mod index;
mod properties;
mod provenance;
mod search;

pub(crate) use crate::comparison::ghost::{HistoricalGhostState, hydrate_historical_ghosts};
pub(crate) use crate::comparison::visualization::draw_semantic_diff;
pub(crate) use classification::presentation::{
    ClassificationColorDiagnostics, ClassificationColorMaterialCache, ClassificationColorPlan,
    refresh_classification_color_plan, sync_classification_color_overrides,
};
pub(crate) use provenance::BimProvenanceService;

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/test_fixtures.rs"]
pub(crate) mod test_fixtures;

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/classification/tests.rs"]
mod classification_tests;

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/classification/contract_tests.rs"]
mod classification_contract_tests;

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/classification/real_fixture_tests.rs"]
mod classification_real_fixture_tests;

#[cfg(test)]
#[path = "../../tests/performance/viewport/bim/bim_read_performance_tests.rs"]
mod read_performance_tests;

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/classification/color_plan_stale_state_tests.rs"]
mod color_plan_stale_state_tests;

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/index_tests.rs"]
mod index_tests;

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/tests.rs"]
mod tests;

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use usd_model::{EntitySnapshot, SemanticSnapshot, SnapshotId};
use viewport_protocol::{
    BimPropertiesReadModel, BimSearchQuery, BimSearchResult, ClassificationColorEntry,
    ClassificationColorIntent, ClassificationRecipe, HierarchyChildrenPage, HierarchyNodeId,
    HierarchyReadModel, ProtocolValidationError, SceneAnchor, SelectionReadModel,
};

pub(crate) use self::field_catalogue::BimClassificationFieldCatalogueState;
pub(crate) use self::index::BimReadIndex;
use crate::viewport::rendering::scene::{
    CurrentHierarchyProjection, HierarchyPageIndex, HierarchyVisibilityIndex,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BimReadPolicy {
    pub(crate) allow_value_edit: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) enum BimQueryError {
    Invalid(ProtocolValidationError),
    TargetNotFound(String),
    ClassificationNodeNotFound(String),
    EntityNotFound(String),
    InvalidRegex(String),
    TooManyResults { kind: &'static str, limit: usize },
}

impl fmt::Display for BimQueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(formatter),
            Self::TargetNotFound(path) => write!(formatter, "BIM target not found: {path}"),
            Self::ClassificationNodeNotFound(id) => {
                write!(formatter, "BIM classification node not found: {id}")
            }
            Self::EntityNotFound(key) => write!(formatter, "BIM entity not found: {key}"),
            Self::InvalidRegex(error) => write!(formatter, "invalid BIM regex: {error}"),
            Self::TooManyResults { kind, limit } => {
                write!(
                    formatter,
                    "BIM {kind} search exceeds bounded group limit {limit}"
                )
            }
        }
    }
}

impl Error for BimQueryError {}

impl From<ProtocolValidationError> for BimQueryError {
    fn from(error: ProtocolValidationError) -> Self {
        Self::Invalid(error)
    }
}

struct ClassificationCache {
    snapshot_id: SnapshotId,
    recipe: ClassificationRecipe,
    read_model: Arc<HierarchyReadModel>,
    page_index: HierarchyPageIndex,
    visibility_index: HierarchyVisibilityIndex,
    color_groups: Arc<Vec<classification::ClassificationColorGroup>>,
    build_count: u64,
}

pub(crate) struct BimReadService<'snapshot> {
    pub(super) snapshot: &'snapshot SemanticSnapshot,
    pub(super) index: Arc<BimReadIndex>,
    classification_cache: Option<ClassificationCache>,
}

impl<'snapshot> BimReadService<'snapshot> {
    pub(crate) fn new(snapshot: &'snapshot SemanticSnapshot) -> Self {
        Self::with_index(snapshot, Arc::new(BimReadIndex::build(snapshot)))
    }

    pub(crate) fn with_index(
        snapshot: &'snapshot SemanticSnapshot,
        index: Arc<BimReadIndex>,
    ) -> Self {
        debug_assert_eq!(index.snapshot_id, snapshot.snapshot_id);
        Self {
            snapshot,
            index,
            classification_cache: None,
        }
    }

    pub(crate) fn read_properties(
        &self,
        selection: &SelectionReadModel,
        selection_revision: u64,
        policy: BimReadPolicy,
    ) -> Result<BimPropertiesReadModel, BimQueryError> {
        properties::read_properties(self, selection, selection_revision, policy)
    }

    pub(crate) fn parent_bim_entity_hint(
        &self,
        anchor: &SceneAnchor,
    ) -> Option<viewport_protocol::BimParentEntityHint> {
        properties::parent_bim_entity_hint(self, anchor)
    }

    pub(crate) fn property_diff(
        &self,
        baseline: &SemanticSnapshot,
        selection: &[SceneAnchor],
    ) -> Option<viewport_protocol::BimPropertyDiffReadModel> {
        crate::comparison::property_diff(baseline, self.snapshot, selection)
    }

    pub(crate) fn classification_page(
        &mut self,
        recipe: &ClassificationRecipe,
        parent_id: Option<&HierarchyNodeId>,
        page: u32,
        page_size: u32,
    ) -> Result<HierarchyChildrenPage, BimQueryError> {
        self.ensure_classification_cache(recipe)?;
        let cache = self
            .classification_cache
            .as_ref()
            .expect("classification cache is initialized");
        cache
            .page_index
            .children_page(&cache.read_model, parent_id, page, page_size)
            .map_err(|_| {
                BimQueryError::ClassificationNodeNotFound(
                    parent_id.map_or_else(|| "<root>".to_owned(), |id| id.as_str().to_owned()),
                )
            })
    }

    pub(crate) fn classification_snapshot(
        &mut self,
        recipe: &ClassificationRecipe,
    ) -> Result<Arc<HierarchyReadModel>, BimQueryError> {
        self.ensure_classification_cache(recipe)?;
        Ok(Arc::clone(
            &self
                .classification_cache
                .as_ref()
                .expect("classification cache is initialized")
                .read_model,
        ))
    }

    pub(crate) fn classification_projection_with_revision(
        &mut self,
        recipe: &ClassificationRecipe,
        revision: u64,
    ) -> Result<CurrentHierarchyProjection, BimQueryError> {
        self.ensure_classification_cache_with_revision(recipe, Some(revision))?;
        let cache = self
            .classification_cache
            .take()
            .expect("classification cache is initialized");
        Ok(
            CurrentHierarchyProjection::from_shared_parts_with_visibility(
                cache.read_model,
                cache.page_index,
                cache.visibility_index,
            ),
        )
    }

    pub(crate) fn classification_color_entries(
        &mut self,
        recipe: &ClassificationRecipe,
        intent: &ClassificationColorIntent,
    ) -> Result<Vec<ClassificationColorEntry>, BimQueryError> {
        recipe.validate()?;
        if !matches!(
            intent.source,
            viewport_protocol::ClassificationColorSource::None
        ) && !recipe
            .levels
            .iter()
            .any(|level| Some(level.id.as_str()) == intent.active_level.as_deref())
        {
            return Err(BimQueryError::Invalid(
                ProtocolValidationError::InvalidInput {
                    field: "classification_color.active_level",
                },
            ));
        }
        self.ensure_classification_cache(recipe)?;
        let cache = self
            .classification_cache
            .as_ref()
            .expect("classification cache is initialized");
        classification::entries(&cache.color_groups, intent)
    }

    fn ensure_classification_cache(
        &mut self,
        recipe: &ClassificationRecipe,
    ) -> Result<(), BimQueryError> {
        self.ensure_classification_cache_with_revision(recipe, None)
    }

    fn ensure_classification_cache_with_revision(
        &mut self,
        recipe: &ClassificationRecipe,
        revision: Option<u64>,
    ) -> Result<(), BimQueryError> {
        recipe.validate()?;
        let needs_rebuild = self.classification_cache.as_ref().is_none_or(|cache| {
            cache.snapshot_id != self.snapshot.snapshot_id
                || cache.recipe != *recipe
                || revision.is_some_and(|expected| cache.build_count != expected)
        });
        if needs_rebuild {
            let build_count = revision.unwrap_or_else(|| {
                self.classification_cache
                    .as_ref()
                    .map_or(1, |cache| cache.build_count.saturating_add(1))
            });
            let index = self.index.classification(self.snapshot, recipe);
            let color_groups = Arc::new(index.color_groups().to_vec());
            let read_model = Arc::new(index.read_model(self.snapshot, build_count));
            let page_index = HierarchyPageIndex::from_read_model(&read_model);
            let visibility_index = index.visibility_index(self.snapshot);
            self.classification_cache = Some(ClassificationCache {
                snapshot_id: self.snapshot.snapshot_id.clone(),
                recipe: recipe.clone(),
                read_model,
                page_index,
                visibility_index,
                color_groups,
                build_count,
            });
        }
        Ok(())
    }

    pub(crate) fn search(&self, query: &BimSearchQuery) -> Result<BimSearchResult, BimQueryError> {
        search::execute(self, query)
    }

    pub(super) fn entity_for_anchor(
        &self,
        anchor: &SceneAnchor,
    ) -> Result<&'snapshot EntitySnapshot, BimQueryError> {
        anchor.validate()?;
        let key = self
            .index
            .entity_key_for_path(anchor.prim_path.as_str())
            .ok_or_else(|| BimQueryError::TargetNotFound(anchor.prim_path.clone()))?;
        self.snapshot
            .entities
            .get(key)
            .ok_or_else(|| BimQueryError::TargetNotFound(anchor.prim_path.clone()))
    }

    pub(super) fn entities(&self) -> impl Iterator<Item = &'snapshot EntitySnapshot> {
        self.index
            .entity_order()
            .iter()
            .filter_map(|key| self.snapshot.entities.get(key))
    }

    fn property_for_posting(
        &self,
        posting: index::PropertyPosting,
    ) -> Option<&'snapshot usd_model::SemanticProperty> {
        let key = self.index.entity_order().get(posting.entity)?;
        self.snapshot
            .entities
            .get(key)?
            .properties
            .get(posting.property)
    }

    fn entity_property_for_posting(
        &self,
        posting: index::PropertyPosting,
    ) -> Option<(
        &'snapshot EntitySnapshot,
        &'snapshot usd_model::SemanticProperty,
    )> {
        let key = self.index.entity_order().get(posting.entity)?;
        let entity = self.snapshot.entities.get(key)?;
        Some((entity, entity.properties.get(posting.property)?))
    }

    pub(super) fn anchor_for_entity(entity: &EntitySnapshot) -> SceneAnchor {
        SceneAnchor::active_session(entity.prim_path.clone())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/bim/test_support.rs"]
mod test_support;
