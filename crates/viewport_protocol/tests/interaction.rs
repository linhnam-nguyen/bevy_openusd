use viewport_protocol::InputModifiers;
use viewport_protocol::viewport::interaction::{InteractionActionId, SelectionOperation};

#[test]
fn modifier_priority_and_empty_candidate_transactions() {
    assert_eq!(
        SelectionOperation::from_modifiers(InputModifiers::default()),
        SelectionOperation::Replace
    );
    assert_eq!(
        SelectionOperation::from_modifiers(InputModifiers {
            control: true,
            ..Default::default()
        }),
        SelectionOperation::Add
    );
    assert_eq!(
        SelectionOperation::from_modifiers(InputModifiers {
            meta: true,
            ..Default::default()
        }),
        SelectionOperation::Add
    );
    assert_eq!(
        SelectionOperation::from_modifiers(InputModifiers {
            control: true,
            shift: true,
            ..Default::default()
        }),
        SelectionOperation::Remove
    );
    assert!(
        matches!(SelectionOperation::Replace.rectangle(Vec::new()), Some(viewport_protocol::ViewportCommand::ReplaceSelection { targets, primary: None }) if targets.is_empty())
    );
    for operation in [SelectionOperation::Add, SelectionOperation::Remove] {
        assert!(operation.rectangle(Vec::new()).is_none());
    }
}

#[test]
fn stable_ids_are_unique_and_unknown_ids_are_rejected() {
    let mut ids = std::collections::BTreeSet::new();
    for action in InteractionActionId::ALL {
        assert!(ids.insert(action.stable_id()));
        assert_eq!(
            InteractionActionId::from_id(action.stable_id()),
            Some(action)
        );
    }
    assert_eq!(InteractionActionId::from_id("unknown"), None);
}

#[test]
fn interaction_invocation_round_trips_with_revision_stamp() {
    use viewport_protocol::ViewportCommand;
    use viewport_protocol::viewport::interaction::{InteractionRequest, InteractionStamp};
    let stamp = InteractionStamp {
        stage_generation: 1,
        scene_revision: 2,
        hierarchy_revision: 3,
        stream_generation: 4,
        camera_revision: 5,
        selection_revision: 6,
        gesture_revision: 7,
    };
    let command = ViewportCommand::Interaction {
        request: InteractionRequest::Invoke {
            action_id: InteractionActionId::FrameContext.stable_id().into(),
            token: 9,
            stamp,
            context_id: Some(8),
            tool_token: None,
        },
    };
    let encoded = serde_json::to_string(&command).unwrap();
    let decoded: ViewportCommand = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, command);
    assert!(decoded.validate().is_ok());
    let invalid = ViewportCommand::Interaction {
        request: InteractionRequest::Invoke {
            action_id: String::new(),
            token: 0,
            stamp,
            context_id: None,
            tool_token: None,
        },
    };
    assert!(invalid.validate().is_err());
}
