use super::{DocumentRecovery, DocumentRecoveryStatus, DocumentRevision};
use bevy::prelude::World;

#[test]
fn native_recovery_rejects_qualified_unstarted_work_in_delivery_order() {
    use crate::api::{
        CommandOrigin, RenderServerInterface, ViewportCommandInbox, ViewportEventOutbox,
        ViewportTreeCommand, ViewportTreeCommandInbox, ViewportTreeWork,
    };
    use viewport_protocol::{
        SceneAnchor, SessionId, ViewportCommand, ViewportCommandEnvelope, ViewportEvent,
        ViewportEventEnvelope,
    };

    let a = SessionId::new("retired-native");
    let b = SessionId::new("replacement-native");
    let mut world = World::new();
    world.init_resource::<RenderServerInterface>();
    world.init_resource::<ViewportCommandInbox>();
    world.init_resource::<ViewportTreeCommandInbox>();
    world.init_resource::<ViewportEventOutbox>();
    let bus = world.resource::<RenderServerInterface>().shared();
    let authenticated = |id| {
        let mut envelope = ViewportCommandEnvelope::new(id, ViewportCommand::ClearSelection);
        envelope.source_session = Some(a.clone());
        envelope
    };
    world
        .resource_mut::<ViewportEventOutbox>()
        .push(ViewportEventEnvelope::new(
            Some("already-produced".to_owned()),
            ViewportEvent::Ready {
                protocol_version: viewport_protocol::PROTOCOL_VERSION,
            },
        ));
    world
        .resource_mut::<ViewportCommandInbox>()
        .push_authenticated(authenticated("ecs-command"))
        .unwrap();
    world
        .resource_mut::<ViewportTreeCommandInbox>()
        .push_qualified(ViewportTreeWork {
            command: ViewportTreeCommand::SetSubtreeVisibility {
                request_id: "ecs-tree".to_owned(),
                target: SceneAnchor::active_session("/World/Target"),
                visible: false,
            },
            origin: CommandOrigin::Controller(a.clone()),
            stage_generation: Some(0),
        });
    bus.submit_authenticated_viewport_command(authenticated("bus-command"))
        .unwrap();

    super::reject_unstarted(&mut world).unwrap();
    assert_eq!(
        bus.pop_viewport_event().unwrap().request_id.as_deref(),
        Some("already-produced")
    );
    assert!(bus.pop_viewport_event().is_none());
    super::reject_unstarted(&mut world).unwrap();
    for expected in ["ecs-command", "ecs-tree", "bus-command"] {
        let event = bus.pop_viewport_event().unwrap();
        assert!(event.admits_delivery_to(&a));
        assert!(!event.admits_delivery_to(&b));
        assert!(
            matches!(event.event, ViewportEvent::CommandRejected { request_id, .. } if request_id == expected)
        );
    }
    assert!(bus.pop_viewport_event().is_none());
    assert!(world.resource::<ViewportCommandInbox>().is_empty());
    assert!(world.resource::<ViewportTreeCommandInbox>().is_empty());
}

#[test]
fn empty_world_requires_no_document_decision_but_unsettled_operations_do() {
    let owner = DocumentRecovery::default();
    let world = World::new();
    assert_eq!(
        owner.status(&world, false),
        DocumentRecoveryStatus::WaitingForOperations
    );
    assert_eq!(owner.status(&world, true), DocumentRecoveryStatus::Resolved);
}

#[test]
fn document_authorization_includes_stage_identity_not_only_revision() {
    let original = DocumentRevision {
        stage: (1, 2),
        revision: 0,
        history_dirty: false,
        history_revision: 0,
    };
    let replacement = DocumentRevision {
        stage: (1, 3),
        revision: 0,
        history_dirty: false,
        history_revision: 0,
    };
    assert_ne!(original, replacement);
}

#[test]
fn dirty_history_status_participates_in_the_decision_stamp() {
    let clean = DocumentRevision {
        stage: (1, 2),
        revision: 3,
        history_dirty: false,
        history_revision: 0,
    };
    let dirty = DocumentRevision {
        history_dirty: true,
        ..clean
    };
    assert_ne!(clean, dirty);
}

#[test]
fn original_owner_save_error_preserves_context_and_source() {
    use super::{NativeError, NativeErrorKind};
    use std::error::Error;
    let original = anyhow::Error::new(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "fixture denied",
    ))
    .context("canonical layer save");
    let error = NativeError::boxed_cause(
        NativeErrorKind::Retirement,
        "Original-owner Save failed",
        original.into_boxed_dyn_error(),
    );
    assert_eq!(error.kind(), NativeErrorKind::Retirement);
    let source = error.source().expect("save context retained");
    assert!(source.to_string().contains("canonical layer save"));
    assert!(
        source
            .source()
            .expect("original I/O cause retained")
            .to_string()
            .contains("fixture denied")
    );
}

fn dirty_document() -> World {
    let mut world = World::new();
    let stage = openusd::usd::Stage::builder()
        .in_memory("native_recovery_fixture.usda")
        .expect("fixture stage");
    world.insert_non_send(usd_bevy::LiveStage::new(stage));
    world
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("original stage")
        .stage
        .define_prim("/RecoveryFixture")
        .expect("author fixture prim")
        .set_type_name("Xform")
        .expect("author fixture type");
    world
}

fn decision_revision(owner: &DocumentRecovery, world: &World) -> DocumentRevision {
    match owner.status(world, true) {
        DocumentRecoveryStatus::DecisionRequired { revision }
        | DocumentRecoveryStatus::Cancelled { revision } => revision,
        other => panic!("expected a dirty original document, got {other:?}"),
    }
}

#[test]
fn original_owner_failed_save_retains_stage_then_retry_persists() {
    use super::{DocumentDecision, NativeErrorKind};
    use std::error::Error;
    let mut owner = DocumentRecovery::default();
    let mut world = dirty_document();
    let revision = decision_revision(&owner, &world);
    // No StageHandle: the existing canonical persistence entry point fails.
    let error = owner
        .resolve(&mut world, true, DocumentDecision::Save, Some(revision))
        .expect_err("no verified save path");
    assert_eq!(error.kind(), NativeErrorKind::Retirement);
    assert!(error.source().is_some());
    assert_eq!(
        owner.status(&world, true),
        DocumentRecoveryStatus::DecisionRequired { revision }
    );
    assert!(
        !world
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("owner retained")
            .is_authoring_frozen()
    );
    let dir = tempfile::tempdir().expect("temporary save fixture");
    let path = dir.path().join("recovered.usda");
    world.insert_resource(crate::viewport::stage::StageHandle {
        path: path.clone(),
        error: None,
    });
    owner
        .resolve(&mut world, true, DocumentDecision::Save, Some(revision))
        .expect("save on original owner");
    assert!(path.is_file());
    assert_eq!(owner.status(&world, true), DocumentRecoveryStatus::Resolved);
    assert!(world.get_non_send::<usd_bevy::LiveStage>().is_some());
}

#[test]
fn cancel_and_discard_do_not_destroy_the_original_stage_and_stale_decision_fails() {
    use super::DocumentDecision;
    let mut owner = DocumentRecovery::default();
    let mut world = dirty_document();
    let revision = decision_revision(&owner, &world);
    let stale = DocumentRevision {
        revision: revision.revision.wrapping_add(1),
        ..revision
    };
    assert!(
        owner
            .resolve(&mut world, true, DocumentDecision::Discard, Some(stale))
            .is_err()
    );
    owner
        .resolve(&mut world, true, DocumentDecision::Cancel, Some(revision))
        .expect("explicit cancel");
    assert_eq!(
        owner.status(&world, true),
        DocumentRecoveryStatus::Cancelled { revision }
    );
    assert!(world.get_non_send::<usd_bevy::LiveStage>().is_some());
    owner
        .resolve(&mut world, true, DocumentDecision::Discard, Some(revision))
        .expect("revision-bound discard");
    assert_eq!(owner.status(&world, true), DocumentRecoveryStatus::Resolved);
    // Discard grants permission to retire, not permission to drop GPU resources.
    assert!(world.get_non_send::<usd_bevy::LiveStage>().is_some());
    owner.clear_decision();
    assert_eq!(
        owner.status(&world, true),
        DocumentRecoveryStatus::DecisionRequired { revision }
    );
}

#[test]
fn history_mutation_invalidates_even_a_still_dirty_decision_stamp() {
    let captured = DocumentRevision {
        stage: (1, 2),
        revision: 3,
        history_dirty: true,
        history_revision: 10,
    };
    let modified = DocumentRevision {
        history_revision: 11,
        ..captured
    };
    assert_ne!(captured, modified);
}

#[test]
fn original_owner_recovery_save_rejects_external_canonical_modification() {
    use super::{DocumentDecision, NativeErrorKind};
    use std::error::Error;

    let dir = tempfile::tempdir().expect("temporary recovery fixture");
    let path = dir.path().join("canonical_recovery.usda");
    let initial = openusd::usd::Stage::builder()
        .in_memory("canonical_recovery_seed.usda")
        .expect("seed stage");
    initial
        .define_prim("/Seed")
        .expect("seed prim")
        .set_type_name("Xform")
        .expect("seed type");
    initial
        .root_layer()
        .export(path.to_str().expect("utf8 path"))
        .expect("export seed file");

    let live = usd_bevy::LiveStage::open_document(&path).expect("open canonical recovery doc");
    live.stage
        .define_prim("/UnsavedRecoveryEdit")
        .expect("author edit")
        .set_type_name("Xform")
        .expect("author edit type");

    let mut world = World::new();
    world.insert_non_send(live);
    world.insert_resource(crate::viewport::stage::StageHandle {
        path: path.clone(),
        error: None,
    });

    let mut owner = DocumentRecovery::default();
    let revision = decision_revision(&owner, &world);

    // External modification lands on the canonical file before recovery save.
    let external = openusd::usd::Stage::open(path.to_str().expect("utf8 path")).expect("open");
    external
        .define_prim("/ExternalRecoveryConflict")
        .expect("author external prim")
        .set_type_name("Xform")
        .expect("author external type");
    external
        .root_layer()
        .export(path.to_str().expect("utf8 path"))
        .expect("write external file");
    let external_bytes = std::fs::read(&path).expect("read external bytes");

    let error = owner
        .resolve(&mut world, true, DocumentDecision::Save, Some(revision))
        .expect_err("externally modified canonical file must reject recovery save");
    assert_eq!(error.kind(), NativeErrorKind::Retirement);
    let source = error.source().expect("conflict cause retained");
    assert!(
        source.to_string().contains("canonical layer conflict"),
        "recovery save error must surface canonical conflict cause, got: {source}"
    );
    assert_eq!(std::fs::read(&path).expect("read disk"), external_bytes);
    assert_eq!(
        owner.status(&world, true),
        DocumentRecoveryStatus::DecisionRequired { revision }
    );
    let retained_live = world
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("owner stage retained after conflict");
    assert!(!retained_live.is_authoring_frozen());
    assert!(!retained_live.snapshot_persisted_changes().is_empty());
}
