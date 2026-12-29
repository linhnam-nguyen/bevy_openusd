use super::*;

#[test]
fn save_state_is_separate_from_undo_history() {
    let mut histories = EditorHistories::default();
    histories.record(EditorHistoryDomain::Authoring);
    assert!(histories.state().is_dirty);
    assert!(histories.state().can_undo);

    histories.mark_saved();

    assert!(!histories.state().is_dirty);
    assert!(histories.state().can_undo);
}

#[test]
fn undo_back_to_initial_clean_depth_clears_dirty_state() {
    let mut histories = EditorHistories::default();
    assert!(!histories.state().is_dirty);
    assert!(!histories.state().can_undo);
    assert!(!histories.state().can_redo);

    histories.record(EditorHistoryDomain::Authoring);
    assert!(histories.state().is_dirty);
    assert!(histories.state().can_undo);

    let domain = histories
        .undo_domains
        .pop()
        .expect("recorded domain is on undo stack");
    histories.record_undo(domain);

    assert_eq!(
        histories.state(),
        EditorStateReadModel {
            can_undo: false,
            can_redo: true,
            is_dirty: false,
        }
    );
}

#[test]
fn undo_and_redo_around_saved_depth_track_clean_point_accurately() {
    let mut histories = EditorHistories::default();
    histories.record(EditorHistoryDomain::Authoring);
    histories.mark_saved();
    assert_eq!(
        histories.state(),
        EditorStateReadModel {
            can_undo: true,
            can_redo: false,
            is_dirty: false,
        }
    );

    let undone = histories.undo_domains.pop().expect("saved domain present");
    histories.record_undo(undone);
    assert_eq!(
        histories.state(),
        EditorStateReadModel {
            can_undo: false,
            can_redo: true,
            is_dirty: true,
        }
    );

    let redone = histories.redo_domains.pop().expect("undone domain present");
    histories.record_redo(redone);
    assert_eq!(
        histories.state(),
        EditorStateReadModel {
            can_undo: true,
            can_redo: false,
            is_dirty: false,
        }
    );
}

#[test]
fn divergent_edit_after_undo_from_saved_depth_invalidates_saved_clean_point() {
    let mut histories = EditorHistories::default();
    histories.record(EditorHistoryDomain::Authoring);
    histories.mark_saved();

    let undone = histories.undo_domains.pop().expect("saved domain present");
    histories.record_undo(undone);
    assert!(histories.state().is_dirty);

    histories.record(EditorHistoryDomain::Transform);
    assert_eq!(
        histories.state(),
        EditorStateReadModel {
            can_undo: true,
            can_redo: false,
            is_dirty: true,
        }
    );

    let undone_branch = histories
        .undo_domains
        .pop()
        .expect("divergent domain present");
    histories.record_undo(undone_branch);
    assert_eq!(
        histories.state(),
        EditorStateReadModel {
            can_undo: false,
            can_redo: true,
            is_dirty: true,
        }
    );
}

#[test]
fn untracked_mark_dirty_discards_saved_clean_point() {
    let mut histories = EditorHistories::default();
    histories.record(EditorHistoryDomain::Authoring);
    histories.mark_saved();
    assert!(!histories.state().is_dirty);

    histories.mark_dirty();
    assert!(histories.state().is_dirty);

    let undone = histories.undo_domains.pop().expect("domain present");
    histories.record_undo(undone);
    assert!(histories.state().is_dirty);

    let redone = histories.redo_domains.pop().expect("domain present");
    histories.record_redo(redone);
    assert!(histories.state().is_dirty);
}
