use viewport_protocol::{
    CameraSource, ServerEvent, ServerEventEnvelope, SessionEvent, SessionId, ViewportEvent,
    ViewportReadModel,
};

use crate::application::RenderServerInterface;
use crate::data_channel::chunks::queue_runtime_blob;
use crate::data_channel::constants::{
    MAX_APPLICATION_MESSAGE_BYTES, MAX_COMPACT_STAGE_DISPLAY_NAME_CHARS,
};
use crate::data_channel::dispatch::encoded_size;
use crate::data_channel::events::queue_server_event_for_request;
use crate::data_channel::session::ApplicationSession;

#[test]
fn large_snapshots_are_chunked_into_bounded_ordered_events() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("stage.usda"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let mut snapshot = ViewportReadModel::unloaded("stage.usda");
    snapshot.stage.loaded = true;
    snapshot.scene.prims = (0..2_745)
        .map(|index| viewport_protocol::PrimNodeReadModel {
            anchor: viewport_protocol::SceneAnchor::active_session(format!("/World/Prim{index}")),
            parent: None,
            label: format!("Prim {index}"),
            display_name: None,
            visible: true,
            has_children: false,
        })
        .collect();

    queue_server_event_for_request(
        &mut state,
        Some("snapshot-request".to_owned()),
        ServerEvent::Session(SessionEvent::Snapshot { state: snapshot }),
    );

    assert!(state.pending_server_events.len() > 1);
    let mut expected_count = None;
    for (sequence_index, envelope) in state.pending_server_events.iter().enumerate() {
        assert_eq!(envelope.sequence, sequence_index as u64 + 1);
        let ServerEvent::Session(SessionEvent::SnapshotChunk {
            snapshot_id,
            chunk_index,
            chunk_count,
            ..
        }) = &envelope.event
        else {
            panic!("large snapshots must be sent as snapshot chunks");
        };
        assert_eq!(snapshot_id, "snapshot-request");
        assert_eq!(*chunk_index, sequence_index as u32);
        expected_count.get_or_insert(*chunk_count);
        assert_eq!(expected_count, Some(*chunk_count));
        assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    }
    assert_eq!(
        expected_count,
        Some(state.pending_server_events.len() as u32)
    );
}

#[test]
fn terminally_oversized_prim_is_omitted_from_bounded_snapshot_chunks() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("stage.usda"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let mut snapshot = ViewportReadModel::unloaded("stage.usda");
    snapshot.stage.loaded = true;
    snapshot.scene.total_prims = 3;
    snapshot.scene.total_roots = 3;
    snapshot.scene.root_page_size = 64;
    snapshot.scene.prims = vec![
        viewport_protocol::PrimNodeReadModel {
            anchor: viewport_protocol::SceneAnchor::active_session("/World/KeptA"),
            parent: None,
            label: "Kept A".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: viewport_protocol::SceneAnchor::active_session(format!(
                "/World/{}",
                "x".repeat(MAX_APPLICATION_MESSAGE_BYTES)
            )),
            parent: None,
            label: "Too large".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: viewport_protocol::SceneAnchor::active_session("/World/KeptB"),
            parent: None,
            label: "Kept B".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
        },
    ];

    queue_server_event_for_request(
        &mut state,
        Some("snapshot-request".to_owned()),
        ServerEvent::Session(SessionEvent::Snapshot { state: snapshot }),
    );

    let mut labels = Vec::new();
    for envelope in &state.pending_server_events {
        assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Session(SessionEvent::SnapshotChunk { state, .. }) = &envelope.event
        else {
            panic!("remaining snapshot nodes must stay in bounded chunks");
        };
        labels.extend(state.scene.prims.iter().map(|prim| prim.label.as_str()));
    }
    assert_eq!(labels, ["Kept A", "Kept B"]);
}

#[test]
fn oversized_snapshot_metadata_is_compacted_to_a_bounded_snapshot() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("stage.usda"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let oversized = "x".repeat(MAX_APPLICATION_MESSAGE_BYTES);
    let mut snapshot = ViewportReadModel::unloaded(oversized.clone());
    snapshot.stage.loaded = true;
    snapshot.scene.total_prims = 2_745;
    snapshot.scene.total_roots = 64;
    snapshot.scene.root_page_size = 64;
    let selected_target = viewport_protocol::SceneAnchor::active_session(oversized.clone());
    snapshot.selection = viewport_protocol::SelectionReadModel {
        targets: vec![selected_target.clone()],
        primary: Some(selected_target),
    };
    snapshot.camera_source = CameraSource::Authored {
        prim_path: oversized,
    };

    queue_server_event_for_request(
        &mut state,
        Some("snapshot-request".to_owned()),
        ServerEvent::Session(SessionEvent::Snapshot { state: snapshot }),
    );

    assert_eq!(state.pending_server_events.len(), 1);
    let envelope = state.pending_server_events.front().unwrap();
    assert_eq!(envelope.sequence, 1);
    assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    let ServerEvent::Session(SessionEvent::Snapshot { state }) = &envelope.event else {
        panic!("oversized metadata must become one bounded snapshot");
    };
    assert!(state.scene.prims.is_empty());
    assert_eq!(state.scene.total_prims, 2_745);
    assert!(state.selection.targets.is_empty());
    assert!(state.selection.primary.is_none());
    assert_eq!(state.camera_source, CameraSource::Arcball);
    assert!(state.stage.display_name.chars().count() <= MAX_COMPACT_STAGE_DISPLAY_NAME_CHARS + 1);
}

#[test]
fn oversized_scene_child_pages_are_split_without_changing_page_identity() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("stage.usda"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let parent =
        viewport_protocol::SceneAnchor::active_session("/World/Very/Deep/Animated/Geometry/geom");
    let nodes = (0..128)
        .map(|index| viewport_protocol::PrimNodeReadModel {
            anchor: viewport_protocol::SceneAnchor::active_session(format!(
                "/World/Very/Deep/Animated/Geometry/geom/child-{index}-with-a-long-name"
            )),
            parent: Some(parent.clone()),
            label: format!("child-{index}"),
            display_name: None,
            visible: true,
            has_children: false,
        })
        .collect();

    queue_server_event_for_request(
        &mut state,
        Some("children-request".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SceneChildren {
            page: viewport_protocol::SceneChildrenPage {
                parent: Some(parent.clone()),
                page: 0,
                page_size: viewport_protocol::DEFAULT_SCENE_PAGE_SIZE,
                total: 128,
                nodes,
            },
        }),
    );

    assert!(state.pending_server_events.len() > 1);
    let mut received_nodes = 0;
    for (sequence_index, envelope) in state.pending_server_events.iter().enumerate() {
        assert_eq!(envelope.sequence, sequence_index as u64 + 1);
        assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Viewport(ViewportEvent::SceneChildren { page }) = &envelope.event else {
            panic!("oversized child pages must remain child-page events");
        };
        assert_eq!(page.parent.as_ref(), Some(&parent));
        assert_eq!(page.page, 0);
        assert_eq!(page.page_size, viewport_protocol::DEFAULT_SCENE_PAGE_SIZE);
        assert_eq!(page.total, 128);
        received_nodes += page.nodes.len();
    }
    assert_eq!(received_nodes, 128);
}

#[test]
fn oversized_hierarchy_child_pages_are_split_without_changing_page_identity() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("stage.usda"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let parent_id = viewport_protocol::HierarchyNodeId::new("prim:/World/geom:single");
    let nodes = (0..128)
        .map(|index| {
            viewport_protocol::HierarchyNodeReadModel::virtual_node(
                viewport_protocol::HierarchyNodeId::new(format!(
                    "prim:/World/geom/child-{index}-with-a-long-name:single"
                )),
                Some(parent_id.clone()),
                format!("child-{index}"),
                format!("/World/geom/child-{index}-with-a-long-name"),
                false,
            )
        })
        .collect();

    queue_server_event_for_request(
        &mut state,
        Some("children-request".to_owned()),
        ServerEvent::Viewport(ViewportEvent::HierarchyChildren {
            source: viewport_protocol::HierarchySource::Prim,
            page: viewport_protocol::HierarchyChildrenPage {
                source: viewport_protocol::HierarchySource::Prim,
                revision: 7,
                parent_id: Some(parent_id.clone()),
                page: 0,
                page_size: viewport_protocol::DEFAULT_SCENE_PAGE_SIZE,
                total: 128,
                has_more: false,
                nodes,
            },
        }),
    );

    assert!(state.pending_server_events.len() > 1);
    let mut received_nodes = 0;
    for (sequence_index, envelope) in state.pending_server_events.iter().enumerate() {
        assert_eq!(envelope.sequence, sequence_index as u64 + 1);
        assert_eq!(envelope.request_id.as_deref(), Some("children-request"));
        assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Viewport(ViewportEvent::HierarchyChildren { page, .. }) = &envelope.event
        else {
            panic!("oversized hierarchy pages must remain hierarchy-child events");
        };
        assert_eq!(page.parent_id.as_ref(), Some(&parent_id));
        assert_eq!(page.page, 0);
        assert_eq!(page.page_size, viewport_protocol::DEFAULT_SCENE_PAGE_SIZE);
        assert_eq!(page.total, 128);
        received_nodes += page.nodes.len();
    }
    assert_eq!(received_nodes, 128);
}

#[test]
fn runtime_blob_chunks_are_bounded_and_keep_ordered_sequences() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("stage.usda"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let blob_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let bytes = (0..10_000)
        .map(|value| (value % 251) as u8)
        .collect::<Vec<_>>();

    queue_runtime_blob(
        &mut state,
        Some("runtime-blob"),
        blob_id.to_owned(),
        bytes.clone(),
    );

    let mut reconstructed: Vec<u8> = Vec::new();
    let expected_chunk_count = state.pending_server_events.len() as u32;
    for (sequence_index, envelope) in state.pending_server_events.iter().enumerate() {
        assert_eq!(envelope.sequence, sequence_index as u64 + 1);
        assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Session(SessionEvent::RuntimeBlobChunk {
            blob_id: event_blob_id,
            chunk_index,
            chunk_count,
            bytes,
        }) = &envelope.event
        else {
            panic!("runtime blob must be sent as blob chunks");
        };
        assert_eq!(event_blob_id, blob_id);
        assert_eq!(*chunk_index, sequence_index as u32);
        assert_eq!(*chunk_count, expected_chunk_count);
        reconstructed.extend(bytes);
    }

    assert_eq!(reconstructed, bytes);
    assert_eq!(
        expected_chunk_count,
        state.pending_server_events.len() as u32
    );
}

#[test]
fn oversized_runtime_manifests_are_split_without_leaking_unbounded_events() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("stage.usda"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let reference = |blob_id: String, kind| viewport_protocol::RuntimeBlobReference {
        blob_id,
        payload_kind: kind,
        payload_version: 1,
        byte_size: 8,
    };
    let manifest = viewport_protocol::AuthorizedRuntimeManifest {
        revision: "working-7".to_owned(),
        profile: viewport_protocol::RuntimeProfile::NativeMedium,
        hierarchy: reference(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            viewport_protocol::RuntimePayloadKind::Hierarchy,
        ),
        meshes: (0..200)
            .map(|index| {
                reference(
                    format!("{index:064x}"),
                    viewport_protocol::RuntimePayloadKind::Mesh,
                )
            })
            .collect(),
        materials: Vec::new(),
        textures: Vec::new(),
        redacted_blob_count: 0,
    };

    queue_server_event_for_request(
        &mut state,
        Some("runtime-manifest".to_owned()),
        ServerEvent::Session(SessionEvent::RuntimeManifest { manifest }),
    );

    assert!(state.pending_server_events.len() > 1);
    let expected_chunk_count = state.pending_server_events.len() as u32;
    for (expected_sequence, envelope) in state.pending_server_events.iter().enumerate() {
        assert_eq!(envelope.sequence, expected_sequence as u64 + 1);
        assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Session(SessionEvent::RuntimeManifestChunk {
            manifest_id,
            chunk_index,
            chunk_count,
            manifest,
        }) = &envelope.event
        else {
            panic!("oversized runtime manifests must be chunked");
        };
        assert_eq!(manifest_id, "runtime-manifest");
        assert_eq!(*chunk_index, expected_sequence as u32);
        assert_eq!(*chunk_count, expected_chunk_count);
        assert!(manifest.hierarchy.blob_id.starts_with('a'));
    }
}

#[test]
fn oversized_hierarchy_search_results_are_split_completely_with_fallback() {
    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("NORIA_900.usdz"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let matches: Vec<viewport_protocol::HierarchySearchMatch> = (0..48)
        .map(|index| viewport_protocol::HierarchySearchMatch {
            node_id: viewport_protocol::HierarchyNodeId::new(format!(
                "prim:/SceneRoot/Source/Instances/Structure/SUP_Platine_U/tn__L800_{index}_e7/Mesh_{index}:single"
            )),
            selectable_group: false,
            name: format!("Mesh_{index}"),
            breadcrumb: format!(
                "/SceneRoot/Source/Instances/Structure/SUP_Platine_U/tn__L800_{index}_e7/Mesh_{index}"
            ),
            anchor: Some(viewport_protocol::SceneAnchor::active_session(format!(
                "/SceneRoot/Source/Instances/Structure/SUP_Platine_U/tn__L800_{index}_e7/Mesh_{index}"
            ))),
            parent_anchor: Some(viewport_protocol::SceneAnchor::active_session(format!(
                "/SceneRoot/Source/Instances/Structure/SUP_Platine_U/tn__L800_{index}_e7"
            ))),
            visible: true,
            visibility: viewport_protocol::HierarchyVisibilityState::Visible,
            has_children: false,
            reveal_pages: (0..4)
                .map(|depth| viewport_protocol::HierarchyPageReference {
                    parent_id: Some(viewport_protocol::HierarchyNodeId::new(format!(
                        "prim:/SceneRoot/Source/Instances/Structure/Level_{depth}/Node_{index}:single"
                    ))),
                    page: depth,
                })
                .collect(),
        })
        .collect();

    queue_server_event_for_request(
        &mut state,
        Some("search-mesh".to_owned()),
        ServerEvent::Viewport(ViewportEvent::HierarchySearchResults {
            source: viewport_protocol::HierarchySource::Prim,
            query: "Mesh_".to_owned(),
            offset: 0,
            total: 48,
            matches: matches.clone(),
            has_more: false,
        }),
    );

    assert!(
        state.pending_server_events.len() > 1,
        "broad hierarchy search exceeding 12 KiB must split into multiple bounded messages"
    );
    let mut reassembled = Vec::new();
    let total_envelopes = state.pending_server_events.len();
    for (index, envelope) in state.pending_server_events.iter().enumerate() {
        assert_eq!(envelope.sequence, index as u64 + 1);
        assert_eq!(envelope.request_id.as_deref(), Some("search-mesh"));
        assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Viewport(ViewportEvent::HierarchySearchResults {
            source,
            query,
            offset,
            total,
            matches: chunk_matches,
            has_more,
        }) = &envelope.event
        else {
            panic!("split hierarchy search must emit HierarchySearchResults");
        };
        assert_eq!(*source, viewport_protocol::HierarchySource::Prim);
        assert_eq!(query, "Mesh_");
        assert_eq!(*offset, reassembled.len() as u32);
        assert_eq!(*total, 48);
        assert_eq!(*has_more, index + 1 < total_envelopes);
        reassembled.extend(chunk_matches.clone());
    }
    assert_eq!(reassembled, matches);

    // Single match exceeding 12 KiB due to large reveal_pages falls back by clearing reveal_pages.
    state.pending_server_events.clear();
    let oversized_single = viewport_protocol::HierarchySearchMatch {
        node_id: viewport_protocol::HierarchyNodeId::new("prim:/SceneRoot/Mesh_Single:single"),
        selectable_group: false,
        name: "Mesh_Single".to_owned(),
        breadcrumb: "/SceneRoot/Mesh_Single".to_owned(),
        anchor: Some(viewport_protocol::SceneAnchor::active_session(
            "/SceneRoot/Mesh_Single",
        )),
        parent_anchor: Some(viewport_protocol::SceneAnchor::active_session("/SceneRoot")),
        visible: true,
        visibility: viewport_protocol::HierarchyVisibilityState::Visible,
        has_children: false,
        reveal_pages: (0..220)
            .map(|page| viewport_protocol::HierarchyPageReference {
                parent_id: Some(viewport_protocol::HierarchyNodeId::new(format!(
                    "prim:/SceneRoot/DeepHierarchy/Segment_{page:04}/Parent:single"
                ))),
                page,
            })
            .collect(),
    };
    queue_server_event_for_request(
        &mut state,
        Some("search-single".to_owned()),
        ServerEvent::Viewport(ViewportEvent::HierarchySearchResults {
            source: viewport_protocol::HierarchySource::BimClassification,
            query: "Mesh_Single".to_owned(),
            offset: 0,
            total: 1,
            matches: vec![oversized_single],
            has_more: false,
        }),
    );
    assert_eq!(state.pending_server_events.len(), 1);
    let envelope = state.pending_server_events.front().unwrap();
    assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    let ServerEvent::Viewport(ViewportEvent::HierarchySearchResults { matches, .. }) =
        &envelope.event
    else {
        panic!("single-item fallback must still emit HierarchySearchResults");
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].name, "Mesh_Single");
    assert!(matches[0].reveal_pages.is_empty());
}

#[test]
fn oversized_interaction_changed_compacts_group_coverage_and_preserves_authority() {
    use std::collections::BTreeMap;
    use viewport_protocol::viewport::interaction::{
        ActiveInteractionTool, InteractionReadModel, InteractionStamp, InteractionToolKind,
    };

    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("NORIA_900.usdz"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();
    let stamp = InteractionStamp {
        stage_generation: 2,
        scene_revision: 5,
        hierarchy_revision: 4,
        stream_generation: 3,
        camera_revision: 9,
        selection_revision: 11,
        gesture_revision: 6,
    };
    let mut groups = BTreeMap::new();
    for index in 0..400 {
        groups.insert(
            viewport_protocol::HierarchyNodeId::new(format!(
                "prim:/SceneRoot/Source/Instances/Structure/Group_{index:04}/Member_{index:04}:single"
            )),
            viewport_protocol::HierarchyGroupCoverage::Full,
        );
    }
    let model = InteractionReadModel {
        session: Some(SessionId::new("session-1")),
        token: 42,
        stamp,
        raw_hit: None,
        resolved_hover: None,
        logical_hover: None,
        group_coverage: Some(viewport_protocol::HierarchyGroupCoverageSnapshot {
            source: viewport_protocol::HierarchySource::Prim,
            hierarchy_revision: 4,
            selection_revision: 11,
            complete: true,
            groups,
        }),
        active_tool: Some(ActiveInteractionTool {
            token: 7,
            kind: InteractionToolKind::SectionManipulation,
        }),
        crop: Default::default(),
        available_actions: vec![
            "clear_selection".to_owned(),
            "hide".to_owned(),
            "isolate".to_owned(),
            "frame_selection".to_owned(),
        ],
        context: None,
    };

    queue_server_event_for_request(
        &mut state,
        Some("interaction-oversized".to_owned()),
        ServerEvent::Viewport(ViewportEvent::InteractionChanged {
            state: model.clone(),
        }),
    );

    assert_eq!(state.pending_server_events.len(), 1);
    let envelope = state.pending_server_events.front().unwrap();
    assert!(encoded_size(envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    let ServerEvent::Viewport(ViewportEvent::InteractionChanged { state: compacted }) =
        &envelope.event
    else {
        panic!("compacted interaction event must remain InteractionChanged");
    };
    assert!(compacted.group_coverage.is_none());
    assert_eq!(compacted.session, model.session);
    assert_eq!(compacted.token, model.token);
    assert_eq!(compacted.stamp, model.stamp);
    assert_eq!(compacted.active_tool, model.active_tool);
    assert_eq!(compacted.crop, model.crop);
    assert_eq!(compacted.available_actions, model.available_actions);

    // Small InteractionChanged keeps group_coverage intact.
    state.pending_server_events.clear();
    let mut small = model;
    small.group_coverage = Some(viewport_protocol::HierarchyGroupCoverageSnapshot {
        source: viewport_protocol::HierarchySource::Prim,
        hierarchy_revision: 4,
        selection_revision: 11,
        complete: true,
        groups: BTreeMap::from([(
            viewport_protocol::HierarchyNodeId::new("prim:/SceneRoot:single"),
            viewport_protocol::HierarchyGroupCoverage::Partial,
        )]),
    });
    queue_server_event_for_request(
        &mut state,
        Some("interaction-small".to_owned()),
        ServerEvent::Viewport(ViewportEvent::InteractionChanged {
            state: small.clone(),
        }),
    );
    assert_eq!(state.pending_server_events.len(), 1);
    let ServerEvent::Viewport(ViewportEvent::InteractionChanged { state: preserved }) =
        &state.pending_server_events.front().unwrap().event
    else {
        panic!("small interaction event must remain InteractionChanged");
    };
    assert_eq!(preserved, &small);
}

fn noria_anchors(count: usize) -> Vec<viewport_protocol::SceneAnchor> {
    (0..count)
        .map(|index| {
            viewport_protocol::SceneAnchor::active_session(format!(
                "/SceneRoot/Source/Instances/Structure/SUP_Platine_U/tn__L800_{index:04}_e7/Mesh_{index:04}"
            ))
        })
        .collect()
}

#[test]
fn selection_events_stay_unchunked_below_limit_and_chunk_above_limit() {
    use viewport_protocol::{AssembledSelection, SelectionChunkAssembler};

    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("NORIA_900.usdz"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();

    // Small selection delta fits within 12 KiB -> exact existing unchunked event.
    let small_targets = noria_anchors(20);
    queue_server_event_for_request(
        &mut state,
        Some("sel-small".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
            revision: 1,
            added: small_targets.clone(),
            removed: Vec::new(),
            primary: small_targets.first().cloned(),
            count: small_targets.len() as u32,
        }),
    );
    assert_eq!(state.pending_server_events.len(), 1);
    let envelope = state.pending_server_events.pop_front().unwrap();
    assert!(encoded_size(&envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    assert!(matches!(
        envelope.event,
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
            revision: 1,
            count: 20,
            ..
        })
    ));

    // Small SelectionChanged also stays unchunked.
    queue_server_event_for_request(
        &mut state,
        Some("sel-changed-small".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SelectionChanged {
            selection: viewport_protocol::SelectionReadModel {
                targets: small_targets.clone(),
                primary: small_targets.first().cloned(),
            },
        }),
    );
    assert_eq!(state.pending_server_events.len(), 1);
    let envelope = state.pending_server_events.pop_front().unwrap();
    assert!(encoded_size(&envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    assert!(matches!(
        envelope.event,
        ServerEvent::Viewport(ViewportEvent::SelectionChanged { .. })
    ));

    // Verify exact byte boundary: largest count fitting <= 12,288 B stays unchunked,
    // and +1 target pushing > 12,288 B switches to bounded SelectionChunk frames.
    let mut max_fitting = 0usize;
    for candidate in 1..=200 {
        let targets = noria_anchors(candidate);
        let mut probe = ServerEventEnvelope::for_request(
            SessionId::new("session-1"),
            state.server_sequence,
            "sel-exact-boundary",
            ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
                revision: 2,
                added: targets.clone(),
                removed: Vec::new(),
                primary: targets.first().cloned(),
                count: candidate as u32,
            }),
        );
        probe.causation_id = Some("sel-exact-boundary".to_owned());
        if encoded_size(&probe).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES {
            max_fitting = candidate;
        } else {
            break;
        }
    }
    assert!(max_fitting > 0);
    let at_boundary = noria_anchors(max_fitting);
    queue_server_event_for_request(
        &mut state,
        Some("sel-exact-boundary".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
            revision: 2,
            added: at_boundary.clone(),
            removed: Vec::new(),
            primary: at_boundary.first().cloned(),
            count: max_fitting as u32,
        }),
    );
    assert_eq!(state.pending_server_events.len(), 1);
    let exact_env = state.pending_server_events.pop_front().unwrap();
    assert!(encoded_size(&exact_env).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    assert!(matches!(
        exact_env.event,
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied { .. })
    ));

    let boundary_targets = noria_anchors(max_fitting + 1);
    queue_server_event_for_request(
        &mut state,
        Some("sel-exact-boundary".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
            revision: 2,
            added: boundary_targets.clone(),
            removed: Vec::new(),
            primary: boundary_targets.last().cloned(),
            count: boundary_targets.len() as u32,
        }),
    );
    assert!(state.pending_server_events.len() >= 2);
    let mut assembler = SelectionChunkAssembler::default();
    let mut assembled = None;
    for envelope in state.pending_server_events.drain(..) {
        assert!(encoded_size(&envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }) = envelope.event else {
            panic!("oversized selection delta must emit SelectionChunk");
        };
        if let Some(done) = assembler.push(chunk).unwrap() {
            assembled = Some(done);
        }
    }
    assert_eq!(
        assembled,
        Some(AssembledSelection::Delta {
            revision: 2,
            added: boundary_targets.clone(),
            removed: Vec::new(),
            primary: boundary_targets.last().cloned(),
            count: boundary_targets.len() as u32,
        })
    );
}

#[test]
fn large_selection_957_1101_clear_and_snapshot_deliver_completely_within_limit() {
    use viewport_protocol::{AssembledSelection, SelectionChunkAssembler, SelectionReadModel};

    let session = ApplicationSession::new(
        SessionId::new("session-1"),
        ViewportReadModel::unloaded("NORIA_900.usdz"),
        RenderServerInterface::default(),
    );
    let mut state = session.state.lock().unwrap();

    // 957-target and 1,101-target SelectionDeltaApplied additions.
    for (revision, count) in [(1u64, 957usize), (2u64, 1_101usize)] {
        let targets = noria_anchors(count);
        let primary = targets.first().cloned();
        state.pending_server_events.clear();
        let start_seq = state.server_sequence;
        queue_server_event_for_request(
            &mut state,
            Some(format!("add-{count}")),
            ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
                revision,
                added: targets.clone(),
                removed: Vec::new(),
                primary: primary.clone(),
                count: count as u32,
            }),
        );
        assert!(state.pending_server_events.len() > 1);
        let mut assembler = SelectionChunkAssembler::default();
        let mut assembled = None;
        for (offset, envelope) in state.pending_server_events.drain(..).enumerate() {
            assert_eq!(envelope.sequence, start_seq + offset as u64);
            assert!(encoded_size(&envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
            let ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }) = envelope.event
            else {
                panic!("large selection delta must emit SelectionChunk");
            };
            if let Some(done) = assembler.push(chunk).unwrap() {
                assembled = Some(done);
            }
        }
        assert_eq!(
            assembled,
            Some(AssembledSelection::Delta {
                revision,
                added: targets,
                removed: Vec::new(),
                primary,
                count: count as u32,
            })
        );
    }

    // Partial large removal (500 of 1,101 removed -> 601 surviving) chunks removed as Delta.
    let all_1101 = noria_anchors(1_101);
    let removed_500 = all_1101[..500].to_vec();
    state.pending_server_events.clear();
    queue_server_event_for_request(
        &mut state,
        Some("remove-500".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
            revision: 3,
            added: Vec::new(),
            removed: removed_500.clone(),
            primary: all_1101.get(500).cloned(),
            count: 601,
        }),
    );
    assert!(state.pending_server_events.len() > 1);
    let mut partial_assembler = SelectionChunkAssembler::default();
    let mut partial_assembled = None;
    for envelope in state.pending_server_events.drain(..) {
        assert!(encoded_size(&envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }) = envelope.event else {
            panic!("oversized partial removal must emit SelectionChunk");
        };
        if let Some(done) = partial_assembler.push(chunk).unwrap() {
            partial_assembled = Some(done);
        }
    }
    assert_eq!(
        partial_assembled,
        Some(AssembledSelection::Delta {
            revision: 3,
            added: Vec::new(),
            removed: removed_500,
            primary: all_1101.get(500).cloned(),
            count: 601,
        })
    );

    // 1,101 -> 0 clear compacts cleanly into a single <= 12 KiB SelectionChunk.
    state.pending_server_events.clear();
    queue_server_event_for_request(
        &mut state,
        Some("clear-1101".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
            revision: 4,
            added: Vec::new(),
            removed: all_1101.clone(),
            primary: None,
            count: 0,
        }),
    );
    assert_eq!(state.pending_server_events.len(), 1);
    let clear_env = state.pending_server_events.pop_front().unwrap();
    assert!(encoded_size(&clear_env).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    let ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }) = clear_env.event else {
        panic!("oversized clear must emit compact SelectionChunk");
    };
    let mut assembler = SelectionChunkAssembler::default();
    assert_eq!(
        assembler.push(chunk).unwrap(),
        Some(AssembledSelection::Replace {
            revision: Some(4),
            selection: SelectionReadModel::default(),
        })
    );

    // Large SelectionChanged replacement (1,101 targets).
    queue_server_event_for_request(
        &mut state,
        Some("replace-1101".to_owned()),
        ServerEvent::Viewport(ViewportEvent::SelectionChanged {
            selection: SelectionReadModel {
                targets: all_1101.clone(),
                primary: all_1101.first().cloned(),
            },
        }),
    );
    assert!(state.pending_server_events.len() > 1);
    let mut assembled = None;
    for envelope in state.pending_server_events.drain(..) {
        assert!(encoded_size(&envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }) = envelope.event else {
            panic!("oversized SelectionChanged must emit SelectionChunk");
        };
        if let Some(done) = assembler.push(chunk).unwrap() {
            assembled = Some(done);
        }
    }
    let mut expected_selection = SelectionReadModel {
        targets: all_1101.clone(),
        primary: all_1101.first().cloned(),
    };
    expected_selection.canonicalize().unwrap();
    assert_eq!(
        assembled,
        Some(AssembledSelection::Replace {
            revision: None,
            selection: expected_selection.clone(),
        })
    );

    // Large active selection in Snapshot preserves both scene prims and all 1,101 selected targets.
    let mut snapshot = ViewportReadModel::unloaded("NORIA_900.usdz");
    snapshot.stage.loaded = true;
    snapshot.selection = expected_selection.clone();
    snapshot.selection_revision = 5;
    snapshot.scene.total_prims = 16;
    snapshot.scene.total_roots = 16;
    snapshot.scene.root_page_size = 64;
    snapshot.scene.prims = (0..16)
        .map(|index| viewport_protocol::PrimNodeReadModel {
            anchor: viewport_protocol::SceneAnchor::active_session(format!(
                "/SceneRoot/Root_{index}"
            )),
            parent: None,
            label: format!("Root_{index}"),
            display_name: None,
            visible: true,
            has_children: false,
        })
        .collect();
    queue_server_event_for_request(
        &mut state,
        Some("snapshot-large-sel".to_owned()),
        ServerEvent::Session(SessionEvent::Snapshot { state: snapshot }),
    );
    assert!(state.pending_server_events.len() > 2);
    let first = state.pending_server_events.pop_front().unwrap();
    assert!(encoded_size(&first).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
    let ServerEvent::Session(SessionEvent::Snapshot { state: snap }) = first.event else {
        panic!("detached snapshot must arrive before trailing SelectionChunk frames");
    };
    assert_eq!(snap.scene.prims.len(), 16);
    assert!(snap.selection.targets.is_empty());

    let mut snap_selection = None;
    for envelope in state.pending_server_events.drain(..) {
        assert!(encoded_size(&envelope).unwrap() <= MAX_APPLICATION_MESSAGE_BYTES);
        let ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }) = envelope.event else {
            panic!("trailing snapshot selection must emit SelectionChunk");
        };
        if let Some(done) = assembler.push(chunk).unwrap() {
            snap_selection = Some(done);
        }
    }
    assert_eq!(
        snap_selection,
        Some(AssembledSelection::Replace {
            revision: Some(5),
            selection: expected_selection,
        })
    );
}
