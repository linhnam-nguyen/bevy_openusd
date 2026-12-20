use super::{check_group_union_capacity, group_selection_operation};
use crate::viewport::rendering::scene::hierarchy::selection::coverage_of_complete_members;
use std::collections::HashSet;
use viewport_protocol::{
    HierarchyGroupCoverage, MAX_SELECTION_TARGETS, SceneAnchor, ViewportCommand,
};

#[test]
fn group_operations_are_atomic_and_deterministic() {
    let a = SceneAnchor::active_session("/A");
    let b = SceneAnchor::active_session("/B");
    let other = SceneAnchor::active_session("/Other");
    let group = vec![b.clone(), a.clone(), b.clone()];
    let members = vec![a.clone(), b.clone()];
    assert_eq!(
        group_selection_operation(group.clone(), &[other.clone()], false).unwrap(),
        ViewportCommand::ReplaceSelection {
            targets: members.clone(),
            primary: Some(a.clone())
        }
    );
    assert_eq!(
        group_selection_operation(group.clone(), &[a.clone(), other.clone()], true).unwrap(),
        ViewportCommand::AddSelectionTargets {
            targets: members.clone(),
            primary: Some(a.clone())
        }
    );
    assert_eq!(
        group_selection_operation(group, &[a, b, other], true).unwrap(),
        ViewportCommand::RemoveSelectionTargets { targets: members }
    );
    assert!(group_selection_operation(vec![], &[], false).is_err());
    assert!(group_selection_operation(vec![], &[], true).is_err());
}

#[test]
fn coverage_distinguishes_unavailable_empty_partial_and_full() {
    let a = SceneAnchor::active_session("/A");
    let b = SceneAnchor::active_session("/B");
    let members = vec![a.clone(), b.clone()];
    assert_eq!(
        coverage_of_complete_members(&[], &members.iter().collect::<HashSet<_>>()),
        HierarchyGroupCoverage::Unavailable
    );
    assert_eq!(
        coverage_of_complete_members(&members, &HashSet::new()),
        HierarchyGroupCoverage::None
    );
    assert_eq!(
        coverage_of_complete_members(&members, &HashSet::from([&a])),
        HierarchyGroupCoverage::Partial
    );
    assert_eq!(
        coverage_of_complete_members(&members, &members.iter().collect::<HashSet<_>>()),
        HierarchyGroupCoverage::Full
    );
}

#[test]
fn additive_group_checks_unique_final_union() {
    let current: Vec<_> = (0..MAX_SELECTION_TARGETS)
        .map(|i| SceneAnchor::active_session(format!("/Part_{i}")))
        .collect();
    assert!(check_group_union_capacity(&current, &current[..1]).is_ok());
    assert!(check_group_union_capacity(&current, &[SceneAnchor::active_session("/New")]).is_err());
}
