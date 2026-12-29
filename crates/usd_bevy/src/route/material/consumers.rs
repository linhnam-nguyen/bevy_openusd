use std::collections::{HashMap, HashSet};

use bevy::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConsumerRecord {
    dependencies: Vec<String>,
    entity: Entity,
}

/// Reverse index from actual shading-network and `GeomSubset` prim paths to
/// gprims consuming the corresponding Material bindings.
///
/// The index is maintained while gprims are projected, so a shader, texture,
/// or subset binding edit can target only affected consumers instead of
/// scanning every prim.
#[derive(Resource, Default)]
pub(crate) struct MaterialConsumerIndex {
    by_dependency: HashMap<String, HashSet<String>>,
    by_consumer: HashMap<String, ConsumerRecord>,
}

impl MaterialConsumerIndex {
    pub(super) fn update(&mut self, consumer: &str, mut dependencies: Vec<String>, entity: Entity) {
        dependencies.sort_unstable();
        dependencies.dedup();
        if dependencies.is_empty() {
            self.remove_consumer(consumer);
            return;
        }
        if self
            .by_consumer
            .get(consumer)
            .is_some_and(|current| current.dependencies == dependencies)
        {
            if let Some(current) = self.by_consumer.get_mut(consumer) {
                current.entity = entity;
            }
            return;
        }
        self.remove_consumer(consumer);
        for dependency in &dependencies {
            self.by_dependency
                .entry(dependency.clone())
                .or_default()
                .insert(consumer.to_owned());
        }
        self.by_consumer.insert(
            consumer.to_owned(),
            ConsumerRecord {
                dependencies,
                entity,
            },
        );
    }

    pub(crate) fn remove_consumer(&mut self, consumer: &str) {
        let Some(record) = self.by_consumer.remove(consumer) else {
            return;
        };
        for dependency in &record.dependencies {
            self.remove_from_dependency(dependency, consumer);
        }
    }

    pub(crate) fn consumer_entities_for(&self, changed_path: &str) -> Vec<(String, Entity)> {
        self.by_dependency
            .get(changed_path)
            .into_iter()
            .flat_map(|entries| entries.iter())
            .filter_map(|path| {
                self.by_consumer
                    .get(path)
                    .map(|record| (path.clone(), record.entity))
            })
            .collect()
    }

    fn remove_from_dependency(&mut self, dependency: &str, consumer: &str) {
        let Some(consumers) = self.by_dependency.get_mut(dependency) else {
            return;
        };
        consumers.remove(consumer);
        if consumers.is_empty() {
            self.by_dependency.remove(dependency);
        }
    }
}
