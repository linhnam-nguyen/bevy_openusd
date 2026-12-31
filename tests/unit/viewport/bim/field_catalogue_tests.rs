use super::*;
use viewport_protocol::{BimClassificationFieldDescriptor, BimFieldKey, BimPropertyScope};

#[test]
fn identical_catalogue_revision_is_published_only_once() {
    let mut state = BimClassificationFieldCatalogueState::default();
    let catalogue = BimClassificationFieldCatalogue {
        semantic_revision: 1,
        fields: vec![
            BimClassificationFieldDescriptor::new(
                BimFieldKey::Category,
                "Category",
                BimPropertyScope::Instance,
            ),
            BimClassificationFieldDescriptor::new(
                BimFieldKey::Family,
                "Family",
                BimPropertyScope::Other,
            ),
            BimClassificationFieldDescriptor::new(
                BimFieldKey::Type,
                "Type",
                BimPropertyScope::Type,
            ),
            BimClassificationFieldDescriptor::new(
                BimFieldKey::property("Window Only"),
                "Window Only",
                BimPropertyScope::Other,
            ),
        ],
    };

    assert!(state.replace(catalogue.clone()));
    assert!(!state.replace(catalogue));
    assert_eq!(state.current().semantic_revision, 1);
}

#[test]
fn empty_revision_zero_catalogue_publishes_once_after_default_and_clear() {
    let mut state = BimClassificationFieldCatalogueState::default();
    assert!(
        !state.is_ready(),
        "default catalogue state must start unready"
    );
    let empty_catalogue = BimClassificationFieldCatalogue {
        semantic_revision: 0,
        fields: Vec::new(),
    };

    assert!(
        state.replace(empty_catalogue.clone()),
        "initial authoritative empty catalogue must publish once on a fresh state"
    );
    assert!(state.is_ready(), "replace must mark catalogue state ready");
    assert!(
        !state.replace(empty_catalogue.clone()),
        "duplicate authoritative empty catalogue must not republish"
    );
    assert!(state.is_ready());
    assert!(
        state.clear(),
        "clearing a ready empty catalogue must report a state transition"
    );
    assert!(
        !state.is_ready(),
        "clear must reset catalogue state to unready"
    );
    assert!(
        !state.clear(),
        "clearing an already unready catalogue must report no change"
    );
    assert!(!state.is_ready());
    assert!(
        state.replace(empty_catalogue),
        "re-publishing an authoritative empty catalogue after clear must succeed"
    );
    assert!(state.is_ready());
}
