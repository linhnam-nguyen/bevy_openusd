#[cfg(test)]
mod tests {
    use bevy::prelude::*;
    use viewport_protocol::*;

    use crate::api::bridge::query::dispatch_scene_query_commands;
    use crate::api::bridge::state::SceneSearchRequests;
    use crate::api::query::SceneQueryService;
    use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
    use crate::bim::test_fixtures;
    use crate::semantic::viewport::SemanticSyncState;
    use crate::viewport::rendering::scene::SelectedTargets;
    use crate::viewport::rendering::scene::{
        ActiveHierarchyProvider, CurrentHierarchyProjection, SceneAnchorIndex,
    };

    fn properties_test_app() -> App {
        let mut app = App::new();
        app.init_resource::<ViewportCommandInbox>()
            .init_resource::<ViewportEventOutbox>()
            .init_resource::<SceneAnchorIndex>()
            .init_resource::<CurrentHierarchyProjection>()
            .init_resource::<ActiveHierarchyProvider>()
            .init_resource::<SceneQueryService>()
            .init_resource::<SceneSearchRequests>()
            .init_resource::<SelectedTargets>()
            .insert_resource(SemanticSyncState::from_test_snapshot(
                test_fixtures::snapshot(),
            ))
            .add_systems(Update, dispatch_scene_query_commands);
        app
    }

    #[test]
    fn request_returns_authoritative_single_selection_rows() {
        let mut app = properties_test_app();
        let target = SceneAnchor::active_session("/World/WallA");
        let mut selection = SelectedTargets::default();
        selection
            .replace(SelectionReadModel {
                targets: vec![target.clone()],
                primary: Some(target.clone()),
            })
            .expect("selection is valid");
        let revision = selection.revision();
        app.world_mut().insert_resource(selection);

        let request_id = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::RequestBimProperties);
        app.update();

        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("property read event");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        let ViewportEvent::BimPropertiesRead { properties, diff } = event.event else {
            panic!("expected BIM property read event");
        };
        assert!(diff.is_none());
        assert_eq!(properties.targets, vec![target]);
        assert_eq!(properties.selection_revision, revision);
        assert!(
            properties
                .groups
                .iter()
                .flat_map(|group| group.properties.iter())
                .any(|property| {
                    property.key == "Width"
                        && property.editable
                        && property.units.iter().any(|unit| {
                            unit.unit.as_str() == "mm"
                                && (unit.scale_to_canonical - 0.001).abs() < f64::EPSILON
                                && unit.offset_to_canonical.abs() < f64::EPSILON
                        })
                })
        );
    }

    #[test]
    fn live_scene_anchor_without_semantic_entry_returns_empty_properties_read() {
        let mut app = properties_test_app();
        let semantic_wall = SceneAnchor::active_session("/World/WallA");
        let proxy_mesh =
            SceneAnchor::active_session("/SceneRoot/Source/Instances/Doors/tn__150892_/Mesh_1319");
        app.world_mut()
            .insert_resource(SceneAnchorIndex::from_test_nodes(vec![
                PrimNodeReadModel {
                    anchor: semantic_wall.clone(),
                    parent: None,
                    label: "WallA".to_owned(),
                    display_name: None,
                    visible: true,
                    has_children: false,
                    movable_import_root: false,
                },
                PrimNodeReadModel {
                    anchor: proxy_mesh.clone(),
                    parent: None,
                    label: "Mesh_1319".to_owned(),
                    display_name: None,
                    visible: true,
                    has_children: false,
                    movable_import_root: false,
                },
            ]));

        for (primary, targets) in [
            (None, vec![proxy_mesh.clone()]),
            (None, vec![semantic_wall.clone(), proxy_mesh.clone()]),
        ] {
            let mut selection = SelectedTargets::default();
            selection
                .replace(SelectionReadModel { targets, primary })
                .expect("selection is valid");
            let expected_targets = selection.0.targets.clone();
            let revision = selection.revision();
            app.world_mut().insert_resource(selection);

            let request_id = app
                .world_mut()
                .resource_mut::<ViewportCommandInbox>()
                .send(ViewportCommand::RequestBimProperties);
            app.update();

            let events = app
                .world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .take_published();
            assert_eq!(events.len(), 1, "expected exactly one BIM properties event");
            let event = &events[0];
            assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
            let ViewportEvent::BimPropertiesRead { properties, diff } = &event.event else {
                panic!("expected BimPropertiesRead, got {:?}", event.event);
            };
            assert!(diff.is_none());
            assert_eq!(properties.targets, expected_targets);
            assert_eq!(properties.selection_revision, revision);
            assert!(properties.groups.is_empty());
        }
    }

    #[test]
    fn unknown_anchor_absent_from_semantic_and_scene_index_remains_rejected() {
        let mut app = properties_test_app();
        let semantic_wall = SceneAnchor::active_session("/World/WallA");
        let missing = SceneAnchor::active_session("/World/DoesNotExist");
        app.world_mut()
            .insert_resource(SceneAnchorIndex::from_test_nodes(vec![PrimNodeReadModel {
                anchor: semantic_wall.clone(),
                parent: None,
                label: "WallA".to_owned(),
                display_name: None,
                visible: true,
                has_children: false,
                movable_import_root: false,
            }]));

        for targets in [vec![missing.clone()], vec![semantic_wall, missing]] {
            let mut selection = SelectedTargets::default();
            selection
                .replace(SelectionReadModel {
                    targets,
                    primary: None,
                })
                .expect("selection is valid");
            app.world_mut().insert_resource(selection);

            let request_id = app
                .world_mut()
                .resource_mut::<ViewportCommandInbox>()
                .send(ViewportCommand::RequestBimProperties);
            app.update();

            let events = app
                .world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .take_published();
            assert_eq!(events.len(), 1, "expected exactly one rejection event");
            let event = &events[0];
            assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
            let ViewportEvent::CommandRejected { reason, .. } = &event.event else {
                panic!("expected CommandRejected, got {:?}", event.event);
            };
            assert!(
                reason.contains("BIM target not found"),
                "unexpected rejection reason: {reason}"
            );
        }
    }

    #[test]
    fn warmed_scene_answers_hierarchy_and_read_only_bim_before_canonical_install()
    -> anyhow::Result<()> {
        use openusd::{usd::Stage, vt::Value};
        use project_protocol::ProjectStageTarget;
        use usd_project::{
            ProjectId, ProjectManifestV1, ProjectRoot, SceneId, SceneManifestEntry, StorageKey,
        };
        use usd_semantic::SemanticConfig;

        use crate::cache::SceneCacheStore;
        use crate::cache::contract::{SceneCacheDescriptorV3, SceneCacheState};
        use crate::cache::hydration::default_project_cache_config_hash;
        use crate::cache::warming::runtime::build_and_publish_managed_scene_cache_generation;
        use crate::project::catalog::manifest_store::ManifestStore;
        use crate::project::scene::authoring::author_scene_atomic;
        use crate::project::service::ProjectStageActivationTarget;
        use crate::viewport::stage::{CandidateReadModel, StageInfo};

        let temporary = tempfile::tempdir()?;
        let root = temporary.path();
        usd_git::Repository::init(root)?;
        let project_id = ProjectId::new_v4();
        let scene_id = SceneId::new_v4();
        let manifest = ProjectManifestV1::new(
            project_id,
            "Metadata fixture",
            ProjectRoot::Scene(scene_id),
            vec![SceneManifestEntry {
                id: scene_id,
                storage_key: StorageKey::new("scene")?,
                display_name: "Metadata fixture".to_owned(),
            }],
            Vec::new(),
        );
        ManifestStore::write_manifest_atomic(root, &manifest)?;
        let path = author_scene_atomic(root, scene_id)?;
        let stage = Stage::open(path.to_str().expect("UTF-8 Scene path"))?;
        let wall = stage
            .define_prim("/SceneRoot/Wall")?
            .set_type_name("Xform")?;
        wall.create_attribute("family", "string")?
            .set(Value::String("Walls".to_owned()))?;
        wall.create_attribute("width", "double")?
            .set_custom(true)?
            .set(Value::Double(4.25))?;
        stage
            .define_prim("/SceneRoot/Wall/Opening")?
            .set_type_name("Xform")?;
        let authored_path = path.with_extension("fixture.usda");
        stage
            .root_layer()
            .export(authored_path.to_str().expect("UTF-8 authored path"))?;
        std::fs::rename(authored_path, &path)?;

        let store = SceneCacheStore::new(root);
        let config = default_project_cache_config_hash();
        let generation = store.advance_generation(scene_id, config)?;
        let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, generation, config);
        descriptor.state = SceneCacheState::Ready;
        assert!(build_and_publish_managed_scene_cache_generation(root, &descriptor)?.is_some());
        // Exercise the metadata admission path even without geometry in the activation.
        let target = ProjectStageActivationTarget {
            project_id,
            target: ProjectStageTarget::Scene(scene_id),
            project_root: root.to_owned(),
            path: path.clone(),
            archive_paths: Vec::new(),
            cache_identity: None,
            scene_cache: None,
            presentation: Default::default(),
        };
        let wall = SceneAnchor::active_session("/SceneRoot/Wall");
        let opening = SceneAnchor::active_session("/SceneRoot/Wall/Opening");
        let mut geometry_target = target.clone();
        geometry_target.scene_cache = store.load_activation(scene_id)?;
        let config = SemanticConfig::for_nvidia_revit_connector();
        let cache = geometry_target
            .scene_cache
            .as_ref()
            .expect("qualified geometry cache");
        assert_eq!(
            cache.descriptor.config_hash,
            default_project_cache_config_hash()
        );
        let stored = store
            .load_bim_snapshot(cache, config.hash())?
            .expect("warmed host BIM sidecar");
        assert_eq!(stored.config_hash, config.hash());
        assert!(
            store
                .load_bim_snapshot(cache, SemanticConfig::default().hash())?
                .is_none()
        );
        for warm in [false, true] {
            let mut app = properties_test_app();
            app.world_mut()
                .insert_resource(SemanticSyncState::with_config(config.clone()));
            if warm {
                app.world_mut()
                    .insert_non_send(usd_bevy::LiveStage::open_document(&path)?);
                app.world_mut().insert_resource(StageInfo {
                    activation_generation: 1,
                    ..Default::default()
                });
            }
            let mut candidate = CandidateReadModel::prepare(&target, 2, config.clone())
                .expect("qualified Scene read model");
            assert!(candidate.index.logical_hierarchy_available());
            assert!(candidate.contains_anchor(&wall));
            assert!(
                candidate
                    .projection
                    .prim_roots_read_model()
                    .is_some_and(|roots| roots.prims.iter().any(|node| {
                        node.anchor == wall || node.anchor.prim_path == "/SceneRoot"
                    }))
            );
            candidate
                .selection
                .replace(SelectionReadModel::from_legacy_target(Some(wall.clone())))?;
            CandidateReadModel::pending(&geometry_target, 2)
                .expect("admitted geometry target")
                .install_pending(app.world_mut());
            assert!(!app.world().resource::<CandidateReadModel>().has_metadata());
            candidate.install_if_pending(app.world_mut());

            let mut inbox = app.world_mut().resource_mut::<ViewportCommandInbox>();
            inbox.send(ViewportCommand::RequestSceneChildren {
                parent: Some(wall.clone()),
                page: 0,
                page_size: 32,
            });
            inbox.send(ViewportCommand::RequestBimProperties);
            app.update();

            let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
            let ViewportEvent::SceneChildren { page } = outbox.pop().expect("hierarchy page").event
            else {
                panic!("candidate must answer hierarchy paging");
            };
            assert!(
                page.nodes.iter().any(|node| node.anchor == opening),
                "{page:?}"
            );
            let ViewportEvent::BimPropertiesRead { properties, diff } =
                outbox.pop().expect("BIM properties").event
            else {
                panic!("candidate must answer BIM properties before canonical installation");
            };
            assert!(diff.is_none());
            assert_eq!(properties.targets, vec![wall.clone()]);
            assert!(
                properties
                    .groups
                    .iter()
                    .flat_map(|group| &group.properties)
                    .any(|property| {
                        property.key == "width"
                            && !property.editable
                            && property.value
                                == CommonValue::Same(usd_model::CanonicalValue::Real(4.25))
                    })
            );
            assert_eq!(
                app.world()
                    .get_resource::<StageInfo>()
                    .map(|info| info.activation_generation),
                warm.then_some(1)
            );
        }
        // The default extractor is incompatible with the warmed host sidecar.
        let different = SemanticConfig::default();
        let mut no_hierarchy = geometry_target.clone();
        no_hierarchy
            .scene_cache
            .as_mut()
            .expect("cache")
            .index
            .entries
            .clear();
        let ready = CandidateReadModel::prepare(&no_hierarchy, 3, config.clone())
            .expect("compatible BIM and timeline candidate");
        let timeline = store
            .load_timeline_domain(&cache.descriptor)?
            .expect("warmed timeline sidecar");
        assert!(!ready.index.logical_hierarchy_available());
        assert!(ready.semantic.snapshot().is_some());
        let timeline_only = CandidateReadModel::prepare(&no_hierarchy, 3, different.clone())
            .expect("incompatible BIM does not invalidate the timeline");
        assert!(!timeline_only.index.logical_hierarchy_available());
        assert!(timeline_only.semantic.snapshot().is_none());
        assert_eq!(timeline_only.timeline_domain(), Some(timeline));
        let hierarchy_only = CandidateReadModel::prepare(&geometry_target, 3, different.clone())
            .expect("incompatible BIM does not invalidate hierarchy");
        assert!(hierarchy_only.index.logical_hierarchy_available());
        assert!(hierarchy_only.semantic.snapshot().is_none());

        let mut app = properties_test_app();
        app.world_mut()
            .insert_resource(SemanticSyncState::with_config(different));
        CandidateReadModel::pending(&geometry_target, 3)
            .expect("pending read plane")
            .install_pending(app.world_mut());
        ready.install_if_pending(app.world_mut());
        let admitted = CandidateReadModel::take(app.world_mut(), 3)
            .expect("read plane retains the timeline after BIM reconciliation");
        assert!(!admitted.index.logical_hierarchy_available());
        assert!(admitted.semantic.snapshot().is_none());
        assert_eq!(admitted.timeline_domain(), Some(timeline));

        let ready = CandidateReadModel::prepare(&geometry_target, 4, config.clone())
            .expect("prepared under previous configuration");
        CandidateReadModel::pending(&geometry_target, 4)
            .expect("next pending read plane")
            .install_pending(app.world_mut());
        ready.install_if_pending(app.world_mut());
        let admitted = app.world().resource::<CandidateReadModel>();
        assert!(admitted.index.logical_hierarchy_available());
        assert!(admitted.semantic.snapshot().is_none());

        let sidecar = crate::project::storage::ProjectStorageLayout::new(root)
            .scene_cache_index_path(scene_id)
            .with_extension("bim.json");
        std::fs::write(sidecar, b"corrupt cache")?;
        let candidate = CandidateReadModel::prepare(&target, 3, config.clone())
            .expect("logical metadata remains");
        assert!(candidate.index.logical_hierarchy_available());
        assert!(candidate.semantic.snapshot().is_none());
        std::fs::write(path, b"#usda 1.0\ndef Xform \"Changed\" {}\n")?;
        assert!(CandidateReadModel::prepare(&target, 4, config).is_none());
        Ok(())
    }
}
