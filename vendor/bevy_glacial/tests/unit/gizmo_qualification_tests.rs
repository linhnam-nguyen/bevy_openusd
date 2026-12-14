use super::*;

#[test]
fn clipped_constituent_invalidates_whole_handle_for_draw_and_hit_admission() {
    let mut combined = GizmoDrawData::default();
    assert!(!combined.is_qualified());
    combined.indices = vec![0, 1, 2];
    assert!(combined.is_qualified());
    combined += GizmoDrawData::from(DepthMesh::invalid_projection());
    assert!(!combined.is_qualified());
}
