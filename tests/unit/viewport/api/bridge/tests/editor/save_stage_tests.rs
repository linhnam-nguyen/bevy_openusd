#[cfg(test)]
mod tests {
    use openusd::usd::Stage;
    use viewport_protocol::*;

    use crate::api::bridge::state::{EditorHistories, EditorHistoryDomain};
    use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
    use crate::cache::hydration::{ActiveProjectCacheContext, default_project_cache_config_hash};
    use crate::cache::warming::ProjectCacheWarmQueue;
    use crate::cache::{ProjectCacheTarget, SceneCacheStore};
    use crate::viewport::stage::{SceneCacheOwnershipContext, StageHandle};

    use super::super::support::command_test_app;

    fn stage_with_saved_prim() -> Stage {
        let stage = Stage::builder()
            .in_memory("bim_save_stage_test.usda")
            .expect("stage opens");
        stage
            .define_prim("/World/Saved")
            .expect("prim defines")
            .set_type_name("Xform")
            .expect("prim type authors");
        stage
    }

    #[test]
    fn save_stage_uses_current_stage_path_and_round_trips() {
        let temp_dir = tempfile::tempdir().expect("temporary directory creates");
        let path = temp_dir.path().join("saved.usda");
        let mut app = command_test_app();
        app.world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage_with_saved_prim()));
        app.world_mut().insert_resource(StageHandle {
            path: path.clone(),
            error: None,
        });
        app.world_mut()
            .resource_mut::<EditorHistories>()
            .record(EditorHistoryDomain::Authoring);

        assert!(
            app.world()
                .get_non_send::<usd_bevy::LiveStage>()
                .unwrap()
                .try_freeze_authoring()
        );
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();
        assert!(
            !path.exists(),
            "a save must honor an active publication lease"
        );
        assert!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .is_some()
        );
        let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
        assert!(live.is_authoring_frozen());
        live.unfreeze_authoring();

        let request_id = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);

        app.update();

        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("save publishes one event");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        assert!(matches!(
            event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStage,
                changed_paths,
                state,
                ..
            } if changed_paths.is_empty() && state.can_undo && !state.is_dirty
        ));

        let reopened = Stage::open(path.to_str().expect("temporary path is valid UTF-8"))
            .expect("saved stage reopens");
        assert!(
            reopened
                .prim(openusd::sdf::path("/World/Saved").expect("prim path parses"))
                .expect("saved prim exists")
                .type_name()
                .expect("prim type reads")
                .is_some(),
            "saved stage retains authored prim"
        );
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn mapped_project_dependency_survives_canonical_save_and_git_commit() -> anyhow::Result<()> {
        use std::fs;
        use std::process::Command;

        use usd_git::GitRepository;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let repository = usd_git::Repository::init(root)?;
        let git = |args: &[&str]| -> anyhow::Result<String> {
            let output = Command::new("git")
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(args)
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        };
        let scene = root.join("scene.usda");
        let dependency = root.join("model.usdc");
        let original_scene = b"#usda 1.0\n(\n subLayers = [@./model.usdc@]\n)\n";
        fs::write(&scene, original_scene)?;
        let source = Stage::builder().in_memory("mapped-fixture.usda")?;
        source.define_prim("/Captured")?.set_type_name("Xform")?;
        source.root_layer().export(dependency.to_str().unwrap())?;
        let original_dependency = fs::read(&dependency)?;
        git(&["add", "--", "scene.usda", "model.usdc"])?;
        git(&["commit", "-m", "Initial scene"])?;
        let original_head = git(&["rev-parse", "HEAD"])?;
        assert!(!repository.is_dirty()?);

        let live = usd_bevy::LiveStage::open_project_document(&scene, root)?;
        let captured = live.opened_source_files().expect("captured source closure");
        let retained = captured[&dependency.canonicalize()?].clone();
        assert!(retained.is_mapping());
        assert!(!captured[&scene.canonicalize()?].is_mapping());
        assert!(!repository.is_dirty()?);
        live.stage.define_prim("/Saved")?.set_type_name("Xform")?;
        assert_eq!(fs::read(&scene)?, original_scene);
        assert!(git(&["diff", "--cached", "--name-only"])?.is_empty());
        assert_eq!(git(&["rev-parse", "HEAD"])?, original_head);

        let mut app = command_test_app();
        app.world_mut().insert_non_send(live);
        app.world_mut().insert_resource(StageHandle {
            path: scene.clone(),
            error: None,
        });
        let request = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .unwrap();
        assert_eq!(event.request_id.as_deref(), Some(request.as_str()));
        assert!(matches!(
            event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStage,
                ..
            }
        ));
        assert_eq!(git(&["diff", "--name-only"])?, "scene.usda");
        assert!(git(&["diff", "--cached", "--name-only"])?.is_empty());
        assert_eq!(fs::read(&dependency)?, original_dependency);

        git(&["add", "--", "scene.usda"])?;
        assert!(git(&["diff", "--name-only"])?.is_empty());
        assert_eq!(git(&["diff", "--cached", "--name-only"])?, "scene.usda");
        git(&["commit", "-m", "Save canonical edit"])?;
        assert_eq!(
            git(&["diff", "--name-only", &original_head, "HEAD"])?,
            "scene.usda"
        );
        assert!(!repository.is_dirty()?);
        drop(app);
        drop(captured);

        let reopened = usd_bevy::LiveStage::open_project_document(&scene, root)?;
        for path in ["/Saved", "/Captured"] {
            assert!(
                reopened
                    .stage
                    .prim(openusd::sdf::path(path)?)?
                    .type_name()?
                    .is_some()
            );
        }
        assert_eq!(retained.as_ref(), original_dependency);
        Ok(())
    }

    fn project_scene_app() -> (
        tempfile::TempDir,
        bevy::prelude::App,
        usd_project::SceneId,
        usd_project::SceneId,
        std::path::PathBuf,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root_scene = usd_project::SceneId::new_v4();
        let sibling = usd_project::SceneId::new_v4();
        let manifest = usd_project::ProjectManifestV1::new(
            usd_project::ProjectId::new_v4(),
            "Save Project",
            usd_project::ProjectRoot::Scene(root_scene),
            vec![
                usd_project::SceneManifestEntry {
                    id: root_scene,
                    storage_key: usd_project::StorageKey::new("Root").unwrap(),
                    display_name: "Root".to_owned(),
                },
                usd_project::SceneManifestEntry {
                    id: sibling,
                    storage_key: usd_project::StorageKey::new("Sibling").unwrap(),
                    display_name: "Sibling".to_owned(),
                },
            ],
            Vec::new(),
        );
        crate::project::catalog::manifest_store::ManifestStore::write_manifest_atomic(
            directory.path(),
            &manifest,
        )
        .unwrap();
        let path =
            crate::project::scene::authoring::author_scene_atomic(directory.path(), root_scene)
                .unwrap();
        crate::project::scene::authoring::author_scene_atomic(directory.path(), sibling).unwrap();
        let config = default_project_cache_config_hash();
        let store = SceneCacheStore::new(directory.path());
        store.advance_generation(root_scene, config).unwrap();
        store.advance_generation(sibling, config).unwrap();
        let context = ActiveProjectCacheContext::new(
            directory.path().to_path_buf(),
            ProjectCacheTarget::Scene {
                id: root_scene.to_string(),
            },
            viewport_protocol::RuntimeProfile::NativeMedium,
            config,
        )
        .unwrap();
        let live = usd_bevy::LiveStage::open_document(&path).unwrap();
        live.stage
            .define_prim("/SceneRoot/SavedChange")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        let mut app = command_test_app();
        app.world_mut().insert_non_send(live);
        app.world_mut().insert_resource(StageHandle {
            path: path.clone(),
            error: None,
        });
        app.world_mut().insert_resource(context);
        (directory, app, root_scene, sibling, path)
    }

    #[test]
    fn canonical_project_scene_save_advances_only_owning_scene_generation() {
        let (directory, mut app, scene_id, sibling, _) = project_scene_app();
        let store = SceneCacheStore::new(directory.path());
        let before = store.load_descriptor(scene_id).unwrap().unwrap().generation;
        let sibling_before = store.load_descriptor(sibling).unwrap().unwrap().generation;
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();
        assert!(store.load_descriptor(scene_id).unwrap().unwrap().generation > before);
        assert_eq!(
            store.load_descriptor(sibling).unwrap().unwrap().generation,
            sibling_before
        );
    }

    #[test]
    fn canonical_project_scene_save_advances_generation_without_legacy_cache_context() {
        let (directory, mut app, scene_id, _, _) = project_scene_app();
        let store = SceneCacheStore::new(directory.path());
        let before = store.load_descriptor(scene_id).unwrap().unwrap().generation;
        let config_hash = default_project_cache_config_hash();
        app.world_mut()
            .remove_resource::<ActiveProjectCacheContext>();
        app.world_mut().insert_resource(SceneCacheOwnershipContext {
            project_root: directory.path().to_path_buf(),
            scene_id,
            config_hash,
        });

        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();

        assert!(store.load_descriptor(scene_id).unwrap().unwrap().generation > before);
    }

    #[test]
    fn save_stage_as_invalidates_only_when_destination_is_canonical_project_scene() {
        let (directory, mut app, scene_id, _, canonical) = project_scene_app();
        let store = SceneCacheStore::new(directory.path());
        let before = store.load_descriptor(scene_id).unwrap().unwrap().generation;
        let external = directory.path().join("export-copy.usda");
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: external.to_string_lossy().into_owned(),
            });
        app.update();
        assert_eq!(
            store.load_descriptor(scene_id).unwrap().unwrap().generation,
            before
        );

        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: canonical.to_string_lossy().into_owned(),
            });
        app.update();
        assert!(store.load_descriptor(scene_id).unwrap().unwrap().generation > before);
    }

    #[test]
    fn canonical_save_succeeds_and_advances_generation_when_warm_worker_is_unavailable() {
        let (directory, app, scene_id, _, path) = project_scene_app();
        let context = app.world().resource::<ActiveProjectCacheContext>().clone();
        drop(app);
        let store = SceneCacheStore::new(directory.path());
        let before = store.load_descriptor(scene_id).unwrap().unwrap().generation;
        let live = usd_bevy::LiveStage::open_document(&path).unwrap();
        live.stage
            .define_prim("/SceneRoot/BackpressureSave")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        let queue = ProjectCacheWarmQueue::default();
        queue.shutdown_without_waiting();
        let mut outbox = ViewportEventOutbox::default();
        let mut histories = EditorHistories::default();
        crate::api::bridge::editor::save::save_current_stage(
            "save-backpressure".to_owned(),
            &mut outbox,
            &mut histories,
            Some(&live),
            Some(&path),
            Some(&context),
            None,
            &queue,
        );
        assert!(store.load_descriptor(scene_id).unwrap().unwrap().generation > before);
        assert!(matches!(
            outbox.pop().unwrap().event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStage,
                ..
            }
        ));
    }

    fn create_directory_alias(link: &std::path::Path, target: &std::path::Path) {
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    link.to_str().expect("utf-8 link"),
                    target.to_str().expect("utf-8 target"),
                ])
                .status()
                .expect("run mklink /J");
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).expect("create directory symlink");
        }
    }

    #[test]
    fn save_stage_as_rejects_directory_alias_escape_and_allows_genuine_external_export() {
        let (directory, mut app, scene_id, _, canonical) = project_scene_app();
        let outside = tempfile::tempdir().expect("outside tempdir");
        let existing_outside = outside.path().join("existing.usda");
        let sentinel = b"#usda 1.0\n# untouched external file\n";
        std::fs::write(&existing_outside, sentinel).expect("write sentinel");

        let alias_dir = directory.path().join("exports");
        create_directory_alias(&alias_dir, outside.path());

        let store = SceneCacheStore::new(directory.path());
        let before_gen = store.load_descriptor(scene_id).unwrap().unwrap().generation;

        app.world_mut()
            .resource_mut::<EditorHistories>()
            .record(EditorHistoryDomain::Authoring);

        // 1. Existing file reached via directory alias inside Project -> rejected.
        let escaped_existing = alias_dir.join("existing.usda");
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: escaped_existing.to_string_lossy().into_owned(),
            });
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("escape rejection event");
        assert!(matches!(event.event, ViewportEvent::CommandRejected { .. }));
        assert_eq!(std::fs::read(&existing_outside).unwrap(), sentinel);
        assert!(
            app.world().resource::<EditorHistories>().is_dirty,
            "dirty state must be preserved on rejected alias save"
        );

        // 2. New file reached via directory alias inside Project -> rejected.
        let escaped_new = alias_dir.join("new_via_alias.usda");
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: escaped_new.to_string_lossy().into_owned(),
            });
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("new alias rejection event");
        assert!(matches!(event.event, ViewportEvent::CommandRejected { .. }));
        assert!(!outside.path().join("new_via_alias.usda").exists());
        assert!(app.world().resource::<EditorHistories>().is_dirty);

        // 3. Genuine external SaveStageAs -> succeeds without mutating Project cache.
        let genuine_external = outside.path().join("genuine_export.usda");
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: genuine_external.to_string_lossy().into_owned(),
            });
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("external export completion event");
        assert!(matches!(
            event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStageAs,
                ..
            }
        ));
        assert!(genuine_external.is_file());
        assert_eq!(
            store.load_descriptor(scene_id).unwrap().unwrap().generation,
            before_gen
        );

        // 4. Subsequent managed SaveStage to canonical Scene -> succeeds cleanly.
        app.world_mut()
            .resource_mut::<EditorHistories>()
            .record(EditorHistoryDomain::Authoring);
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: canonical.to_string_lossy().into_owned(),
            });
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("managed save completion event");
        assert!(matches!(
            event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStageAs,
                ..
            }
        ));
        assert!(store.load_descriptor(scene_id).unwrap().unwrap().generation > before_gen);
        assert!(!app.world().resource::<EditorHistories>().is_dirty);
    }

    #[test]
    fn save_stage_as_protects_unicode_equivalent_root_spelling_and_allows_sibling_prefix() {
        let base = tempfile::tempdir().expect("base tempdir");
        let lower_root = base.path().join("Pröject");
        let upper_root = base.path().join("PrÖject");
        let sibling_external = base.path().join("Pröject_external");
        let outside = base.path().join("OutsideTarget");
        std::fs::create_dir_all(&lower_root).expect("create lower_root");
        std::fs::create_dir_all(&sibling_external).expect("create sibling_external");
        std::fs::create_dir_all(&outside).expect("create outside");

        let root_scene = usd_project::SceneId::new_v4();
        let manifest = usd_project::ProjectManifestV1::new(
            usd_project::ProjectId::new_v4(),
            "Unicode Project",
            usd_project::ProjectRoot::Scene(root_scene),
            vec![usd_project::SceneManifestEntry {
                id: root_scene,
                storage_key: usd_project::StorageKey::new("Root").unwrap(),
                display_name: "Root".to_owned(),
            }],
            Vec::new(),
        );
        crate::project::catalog::manifest_store::ManifestStore::write_manifest_atomic(
            &lower_root,
            &manifest,
        )
        .unwrap();
        let canonical =
            crate::project::scene::authoring::author_scene_atomic(&lower_root, root_scene).unwrap();
        let config = default_project_cache_config_hash();
        let store = SceneCacheStore::new(&lower_root);
        store.advance_generation(root_scene, config).unwrap();
        let before_gen = store
            .load_descriptor(root_scene)
            .unwrap()
            .unwrap()
            .generation;

        let context = ActiveProjectCacheContext::new(
            lower_root.clone(),
            ProjectCacheTarget::Scene {
                id: root_scene.to_string(),
            },
            viewport_protocol::RuntimeProfile::NativeMedium,
            config,
        )
        .unwrap();
        let live = usd_bevy::LiveStage::open_document(&canonical).unwrap();
        live.stage
            .define_prim("/SceneRoot/UnicodeChange")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        let mut app = command_test_app();
        app.world_mut().insert_non_send(live);
        app.world_mut().insert_resource(StageHandle {
            path: canonical.clone(),
            error: None,
        });
        app.world_mut().insert_resource(context);

        let existing_outside = outside.join("sentinel.usda");
        let sentinel = b"#usda 1.0\n# untouched unicode sentinel\n";
        std::fs::write(&existing_outside, sentinel).expect("write sentinel");
        create_directory_alias(&lower_root.join("exports"), &outside);

        // 1. Sibling prefix boundary (`Pröject_external`) is genuinely external -> succeeds.
        let sibling_export = sibling_external.join("out.usda");
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: sibling_export.to_string_lossy().into_owned(),
            });
        app.update();
        assert!(matches!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .unwrap()
                .event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStageAs,
                ..
            }
        ));
        assert!(sibling_export.is_file());
        assert_eq!(
            store
                .load_descriptor(root_scene)
                .unwrap()
                .unwrap()
                .generation,
            before_gen
        );

        // 2. On filesystems where `PrÖject` and `Pröject` resolve to the same directory
        //    (e.g. Windows NTFS), verify both existing & new alias escapes are rejected
        //    and equivalent-spelling managed save succeeds.
        let unicode_equivalent = std::fs::canonicalize(&upper_root)
            .ok()
            .zip(std::fs::canonicalize(&lower_root).ok())
            .is_some_and(|(a, b)| a == b);
        #[cfg(windows)]
        assert!(
            unicode_equivalent,
            "Windows fixture expects PrÖject and Pröject to resolve to the same directory"
        );
        if unicode_equivalent {
            app.world_mut()
                .resource_mut::<EditorHistories>()
                .record(EditorHistoryDomain::Authoring);

            // Existing file via alternate-case Unicode root + alias -> rejected.
            let escaped_existing = upper_root.join("exports").join("sentinel.usda");
            app.world_mut().resource_mut::<ViewportCommandInbox>().send(
                ViewportCommand::SaveStageAs {
                    filename: escaped_existing.to_string_lossy().into_owned(),
                },
            );
            app.update();
            assert!(matches!(
                app.world_mut()
                    .resource_mut::<ViewportEventOutbox>()
                    .pop()
                    .unwrap()
                    .event,
                ViewportEvent::CommandRejected { .. }
            ));
            assert_eq!(std::fs::read(&existing_outside).unwrap(), sentinel);
            assert!(app.world().resource::<EditorHistories>().is_dirty);

            // New file via alternate-case Unicode root + alias -> rejected.
            let escaped_new = upper_root.join("exports").join("new_escape.usda");
            app.world_mut().resource_mut::<ViewportCommandInbox>().send(
                ViewportCommand::SaveStageAs {
                    filename: escaped_new.to_string_lossy().into_owned(),
                },
            );
            app.update();
            assert!(matches!(
                app.world_mut()
                    .resource_mut::<ViewportEventOutbox>()
                    .pop()
                    .unwrap()
                    .event,
                ViewportEvent::CommandRejected { .. }
            ));
            assert!(!outside.join("new_escape.usda").exists());
            assert!(app.world().resource::<EditorHistories>().is_dirty);

            // Managed save via alternate-case Unicode root spelling -> succeeds canonically.
            let relative_scene = canonical
                .strip_prefix(&lower_root)
                .expect("scene under root");
            let upper_canonical = upper_root.join(relative_scene);
            app.world_mut().resource_mut::<ViewportCommandInbox>().send(
                ViewportCommand::SaveStageAs {
                    filename: upper_canonical.to_string_lossy().into_owned(),
                },
            );
            app.update();
            assert!(matches!(
                app.world_mut()
                    .resource_mut::<ViewportEventOutbox>()
                    .pop()
                    .unwrap()
                    .event,
                ViewportEvent::EditorCommandCompleted {
                    operation: EditorOperation::SaveStageAs,
                    ..
                }
            ));
            assert!(
                store
                    .load_descriptor(root_scene)
                    .unwrap()
                    .unwrap()
                    .generation
                    > before_gen
            );
            assert!(!app.world().resource::<EditorHistories>().is_dirty);
        }
    }

    #[test]
    fn standalone_save_stage_clears_persisted_changes_while_external_save_as_preserves_them() {
        let temp_dir = tempfile::tempdir().expect("temporary directory creates");
        let working_path = temp_dir.path().join("working.usda");
        let export_path = temp_dir.path().join("external_export.usda");

        let live = usd_bevy::LiveStage::new(stage_with_saved_prim());
        live.stage
            .define_prim("/World/Edited")
            .expect("prim defines")
            .set_type_name("Xform")
            .expect("prim type authors");
        assert!(
            !live.snapshot_persisted_changes().is_empty(),
            "authored edit must record persisted stage changes"
        );

        let mut app = command_test_app();
        app.world_mut().insert_non_send(live);
        app.world_mut().insert_resource(StageHandle {
            path: working_path.clone(),
            error: None,
        });
        app.world_mut()
            .resource_mut::<EditorHistories>()
            .record(EditorHistoryDomain::Authoring);

        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: export_path.to_string_lossy().into_owned(),
            });
        app.update();

        let export_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("external SaveStageAs publishes completion event");
        assert!(matches!(
            export_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStageAs,
                ..
            }
        ));
        assert!(export_path.is_file());
        assert!(
            !app.world()
                .get_non_send::<usd_bevy::LiveStage>()
                .unwrap()
                .snapshot_persisted_changes()
                .is_empty(),
            "external SaveStageAs must leave canonical working-file persisted changes intact"
        );

        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();

        let save_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("standalone SaveStage publishes completion event");
        assert!(matches!(
            save_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStage,
                ..
            }
        ));
        assert!(working_path.is_file());
        let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
        assert!(
            live.snapshot_persisted_changes().is_empty(),
            "standalone SaveStage must clear persisted changes after successful write"
        );
        assert!(
            live.persisted_source_root_bytes().is_none(),
            "standalone SaveStage must invalidate incremental baseline instead of inventing one"
        );
    }

    #[test]
    fn managed_save_and_save_as_reject_external_disk_edit_preserving_dirty_and_cache() {
        let (directory, mut app, scene_id, _, canonical) = project_scene_app();
        let store = SceneCacheStore::new(directory.path());
        let before_gen = store.load_descriptor(scene_id).unwrap().unwrap().generation;

        // Apply a real undoable authoring command so `EditorHistories::authoring`,
        // `EditorHistories::undo_domains`, and `is_dirty` are all populated before save.
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::DefinePrim {
                path: "/SceneRoot/AuthoredUndoableEdit".to_owned(),
                type_name: "Xform".to_owned(),
            });
        app.update();
        let define_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("DefinePrim publishes completion event");
        assert!(matches!(
            define_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::DefinePrim,
                ..
            }
        ));
        {
            let histories = app.world().resource::<EditorHistories>();
            assert!(histories.is_dirty);
            assert!(histories.state().can_undo);
            assert!(histories.authoring.can_undo());
        }
        let initial_changes = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .unwrap()
            .snapshot_persisted_changes();
        assert!(!initial_changes.is_empty());

        // External writer modifies the canonical scene on disk after open.
        let external_stage = Stage::open(canonical.to_string_lossy().as_ref()).unwrap();
        external_stage
            .define_prim("/SceneRoot/ExternalDiskEdit")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        external_stage
            .root_layer()
            .export(canonical.to_string_lossy().as_ref())
            .unwrap();
        let external_bytes = std::fs::read(&canonical).unwrap();

        // 1. Managed SaveStage rejects without overwriting disk or advancing cache generation.
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("SaveStage conflict rejection");
        assert!(matches!(
            event.event,
            ViewportEvent::CommandRejected { ref reason, .. } if reason.contains("canonical layer conflict")
        ));
        assert_eq!(std::fs::read(&canonical).unwrap(), external_bytes);
        assert_eq!(
            store.load_descriptor(scene_id).unwrap().unwrap().generation,
            before_gen,
            "rejected canonical save must not advance cache generation or trigger rebuild"
        );
        {
            let histories = app.world().resource::<EditorHistories>();
            assert!(histories.is_dirty);
            assert!(histories.state().can_undo);
            assert!(histories.authoring.can_undo());
        }
        let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
        assert!(!live.snapshot_persisted_changes().is_empty());
        assert!(
            live.stage
                .prim(openusd::sdf::path("/SceneRoot/SavedChange").unwrap())
                .unwrap()
                .type_name()
                .unwrap()
                .is_some(),
            "unsaved in-memory edit must survive rejected save"
        );
        assert!(
            live.stage
                .prim(openusd::sdf::path("/SceneRoot/AuthoredUndoableEdit").unwrap())
                .unwrap()
                .type_name()
                .unwrap()
                .is_some(),
            "authored undoable prim must survive rejected save"
        );

        // 2. Managed SaveStageAs targeting canonical scene path also rejects cleanly.
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: canonical.to_string_lossy().into_owned(),
            });
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("SaveStageAs canonical conflict rejection");
        assert!(matches!(
            event.event,
            ViewportEvent::CommandRejected { ref reason, .. } if reason.contains("canonical layer conflict")
        ));
        assert_eq!(std::fs::read(&canonical).unwrap(), external_bytes);
        assert_eq!(
            store.load_descriptor(scene_id).unwrap().unwrap().generation,
            before_gen
        );
        {
            let histories = app.world().resource::<EditorHistories>();
            assert!(histories.is_dirty);
            assert!(histories.state().can_undo);
            assert!(histories.authoring.can_undo());
        }
        assert!(
            !app.world()
                .get_non_send::<usd_bevy::LiveStage>()
                .unwrap()
                .snapshot_persisted_changes()
                .is_empty()
        );
    }

    #[test]
    fn managed_save_rejects_external_edit_after_prior_save_with_cleared_cache_delta_baseline() {
        let (directory, mut app, scene_id, _, canonical) = project_scene_app();
        let store = SceneCacheStore::new(directory.path());

        // First canonical save succeeds and updates `canonical_root_baseline`.
        app.world_mut()
            .resource_mut::<EditorHistories>()
            .record(EditorHistoryDomain::Authoring);
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();
        assert!(matches!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .unwrap()
                .event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStage,
                ..
            }
        ));

        // Explicitly clear the optional cache-delta baseline (`complete_persisted_save(None)`).
        // Canonical conflict protection must remain active independently.
        {
            let live = app.world().get_non_send::<usd_bevy::LiveStage>().unwrap();
            live.complete_persisted_save(None);
            assert!(live.persisted_source_root_bytes().is_none());
            assert!(live.canonical_root_baseline().is_some());
            live.stage
                .define_prim("/SceneRoot/SecondEdit")
                .unwrap()
                .set_type_name("Xform")
                .unwrap();
        }
        app.world_mut()
            .resource_mut::<EditorHistories>()
            .record(EditorHistoryDomain::Authoring);

        let before_gen = store.load_descriptor(scene_id).unwrap().unwrap().generation;

        // External edit modifies the canonical file after the first save.
        let external = Stage::open(canonical.to_string_lossy().as_ref()).unwrap();
        external
            .define_prim("/SceneRoot/ExternalAfterFirstSave")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        external
            .root_layer()
            .export(canonical.to_string_lossy().as_ref())
            .unwrap();
        let external_bytes = std::fs::read(&canonical).unwrap();

        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("second save conflict rejection");
        assert!(matches!(
            event.event,
            ViewportEvent::CommandRejected { ref reason, .. } if reason.contains("canonical layer conflict")
        ));
        assert_eq!(std::fs::read(&canonical).unwrap(), external_bytes);
        assert_eq!(
            store.load_descriptor(scene_id).unwrap().unwrap().generation,
            before_gen
        );
        assert!(app.world().resource::<EditorHistories>().is_dirty);
        assert!(
            !app.world()
                .get_non_send::<usd_bevy::LiveStage>()
                .unwrap()
                .snapshot_persisted_changes()
                .is_empty()
        );
    }

    #[test]
    fn standalone_save_and_save_as_reject_external_disk_edit_while_allowing_external_export() {
        let temp_dir = tempfile::tempdir().expect("temporary directory creates");
        let opened_path = temp_dir.path().join("standalone.usda");
        let export_path = temp_dir.path().join("external_copy.usda");
        stage_with_saved_prim()
            .root_layer()
            .export(opened_path.to_str().expect("utf8 path"))
            .expect("export initial standalone file");

        let live = usd_bevy::LiveStage::open_document(&opened_path).expect("open standalone file");
        let original_baseline = live
            .canonical_root_baseline()
            .expect("opened standalone file has canonical baseline");
        live.stage
            .define_prim("/World/LocalEdit")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();

        let mut app = command_test_app();
        app.world_mut().insert_non_send(live);
        app.world_mut().insert_resource(StageHandle {
            path: opened_path.clone(),
            error: None,
        });
        app.world_mut()
            .resource_mut::<EditorHistories>()
            .record(EditorHistoryDomain::Authoring);

        // External edit modifies standalone.usda on disk.
        let external = Stage::open(opened_path.to_str().expect("utf8 path")).unwrap();
        external
            .define_prim("/World/ExternalStandaloneEdit")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        external
            .root_layer()
            .export(opened_path.to_str().expect("utf8 path"))
            .unwrap();
        let external_bytes = std::fs::read(&opened_path).unwrap();

        // 1. Standalone SaveStage rejects external edit.
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        app.update();
        assert!(matches!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .unwrap()
                .event,
            ViewportEvent::CommandRejected { ref reason, .. } if reason.contains("canonical layer conflict")
        ));
        assert_eq!(std::fs::read(&opened_path).unwrap(), external_bytes);
        assert!(app.world().resource::<EditorHistories>().is_dirty);

        // 2. Standalone SaveStageAs targeting the opened canonical path also rejects.
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: opened_path.to_string_lossy().into_owned(),
            });
        app.update();
        assert!(matches!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .unwrap()
                .event,
            ViewportEvent::CommandRejected { ref reason, .. } if reason.contains("canonical layer conflict")
        ));
        assert_eq!(std::fs::read(&opened_path).unwrap(), external_bytes);

        // 3. Genuine external SaveStageAs to a different path still succeeds and
        //    leaves `canonical_root_baseline` untouched.
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStageAs {
                filename: export_path.to_string_lossy().into_owned(),
            });
        app.update();
        assert!(matches!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .unwrap()
                .event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SaveStageAs,
                ..
            }
        ));
        assert!(export_path.is_file());
        assert_eq!(
            app.world()
                .get_non_send::<usd_bevy::LiveStage>()
                .unwrap()
                .canonical_root_baseline(),
            Some(original_baseline)
        );
        assert_eq!(std::fs::read(&opened_path).unwrap(), external_bytes);

        // 4. Fresh in-memory stage rejects SaveStage onto an already-existing file.
        let existing_path = temp_dir.path().join("preexisting.usda");
        let preexisting_bytes = b"#usda 1.0\n# preexisting file\n";
        std::fs::write(&existing_path, preexisting_bytes).unwrap();
        let mut fresh_app = command_test_app();
        fresh_app
            .world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage_with_saved_prim()));
        fresh_app.world_mut().insert_resource(StageHandle {
            path: existing_path.clone(),
            error: None,
        });
        fresh_app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SaveStage);
        fresh_app.update();
        assert!(matches!(
            fresh_app
                .world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .unwrap()
                .event,
            ViewportEvent::CommandRejected { ref reason, .. } if reason.contains("canonical layer conflict")
        ));
        assert_eq!(std::fs::read(&existing_path).unwrap(), preexisting_bytes);
    }
}
