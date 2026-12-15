use super::*;

#[test]
fn inspection_is_stage_qualified_and_reversible() {
    let mut request = InspectionTransparency::default();
    assert_eq!(request.opacity(5, RenderMode::Shaded), None);
    assert!(request.set(5, Some(0.35)).is_ok());
    assert_eq!(request.opacity(5, RenderMode::Shaded), Some(0.35));
    assert_eq!(request.opacity(6, RenderMode::Shaded), None);
    assert_eq!(request.opacity(5, RenderMode::RayTraced), None);
    assert!(request.set(5, Some(f32::NAN)).is_err());
    assert_eq!(request.opacity(5, RenderMode::Shaded), Some(0.35));
    assert!(request.set(5, None).is_ok());
    assert_eq!(request.opacity(5, RenderMode::Shaded), None);
}

#[test]
fn retired_stage_inspection_cannot_reactivate() {
    let mut inspection = InspectionTransparency::default();
    inspection.set(12, Some(0.5)).unwrap();
    inspection.retire_unless(Some(13));
    assert_eq!(inspection.opacity(12, RenderMode::Shaded), None);
    assert_eq!(inspection.opacity(13, RenderMode::Shaded), None);
}
