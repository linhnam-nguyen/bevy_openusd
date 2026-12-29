use super::*;

impl<'snapshot> BimReadService<'snapshot> {
    pub(crate) fn classification_build_count(&self) -> u64 {
        self.classification_cache
            .as_ref()
            .map_or(0, |cache| cache.build_count)
    }

    pub(crate) fn classification_projection(
        &mut self,
        recipe: &ClassificationRecipe,
    ) -> Result<CurrentHierarchyProjection, BimQueryError> {
        self.ensure_classification_cache(recipe)?;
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
}
