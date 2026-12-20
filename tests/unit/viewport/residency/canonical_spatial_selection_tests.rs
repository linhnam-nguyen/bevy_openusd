use super::*;

fn bounds(x: f64, width: f64) -> Bounds3 {
    Bounds3 {
        min: [x, 0.0, 0.0],
        max: [x + width, 1.0, 1.0],
    }
}

fn member(path: &str, x: f64, width: f64) -> CanonicalSpatialMember {
    let source = SceneAnchor::active_session(path);
    let bounds = bounds(x, width);
    CanonicalSpatialMember {
        bounds,
        occurrence: CanonicalOccurrenceParts {
            anchor: source.clone(),
            parts: vec![CanonicalSpatialPart {
                source,
                bounds: Some(bounds),
                purpose: "default".into(),
            }],
        },
    }
}

#[test]
fn rectangle_planes_query_prunes_disjoint_members_without_camera_radius() {
    let mut spatial = CameraCandidateIndex::default();
    spatial.replace_canonical_members(vec![member("/Near", 0.0, 1.0), member("/Far", 100.0, 1.0)]);
    let planes = [
        DVec4::X,
        DVec4::new(-1.0, 0.0, 0.0, 2.0),
        DVec4::Y,
        DVec4::new(0.0, -1.0, 0.0, 2.0),
        DVec4::Z,
        DVec4::new(0.0, 0.0, -1.0, 2.0),
    ];
    let hits: Vec<_> = spatial
        .tree
        .locate_with_selection_function(RectanglePlanes(planes))
        .filter_map(|leaf| match leaf {
            SpatialLeaf::Canonical(m) => Some(m.occurrence.anchor.prim_path.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(hits, vec!["/Near"]);
}

#[test]
fn window_candidate_retains_parts_outside_rectangle_and_camera_retirement() {
    let mut spatial = CameraCandidateIndex::default();
    let mut occurrence = member("/Assembly", 0.0, 1.0);
    occurrence.occurrence.parts.push(CanonicalSpatialPart {
        source: SceneAnchor::active_session("/Assembly/Support"),
        bounds: Some(bounds(100.0, 1.0)),
        purpose: "default".into(),
    });
    occurrence.bounds = union_bounds(
        occurrence.bounds,
        occurrence.occurrence.parts[1].bounds.unwrap(),
    );
    spatial.replace_canonical_members(vec![occurrence]);
    spatial.replace_camera_payloads(Vec::new());
    let planes = [
        DVec4::X,
        DVec4::new(-1.0, 0.0, 0.0, 2.0),
        DVec4::Y,
        DVec4::new(0.0, -1.0, 0.0, 2.0),
        DVec4::Z,
        DVec4::new(0.0, 0.0, -1.0, 2.0),
    ];
    let hits: Vec<_> = spatial
        .tree
        .locate_with_selection_function(RectanglePlanes(planes))
        .collect();
    assert_eq!(hits.len(), 1);
    let SpatialLeaf::Canonical(member) = hits[0] else {
        panic!("wrong role")
    };
    assert_eq!(member.occurrence.parts.len(), 2);
    assert_eq!(member.occurrence.parts[1].bounds.unwrap().min[0], 100.0);
}

#[test]
fn membership_replacement_retires_stale_query_and_unknown_members_are_not_zero_bounds()
-> anyhow::Result<()> {
    let live =
        LiveStage::new(usd_bevy::UsdSnippet::new("#usda 1.0\ndef Xform \"Root\" {}").open_stage()?);
    let source = CanonicalSourceRevision::capture(&live).expect("source");
    let mut authority = ResidencyAuthority::default();
    authority.spatial.canonical.source = Some(source);
    authority.spatial.canonical.ready = true;
    authority.spatial.canonical.membership_revision = 7;
    authority.spatial.canonical.scene_revision = Some(11);
    authority
        .spatial
        .canonical
        .unresolved
        .push(CanonicalUnresolvedMember {
            source: SceneAnchor::active_session("/Unloaded"),
            unknown_descendants: true,
        });
    let stamp = CanonicalSpatialStamp {
        source,
        membership_revision: 7,
        scene_revision: 11,
    };
    let planes = [
        DVec4::X,
        DVec4::new(-1.0, 0.0, 0.0, 2.0),
        DVec4::Y,
        DVec4::new(0.0, -1.0, 0.0, 2.0),
        DVec4::Z,
        DVec4::new(0.0, 0.0, -1.0, 2.0),
    ];
    let (hits, unresolved) = authority
        .canonical_rectangle_candidates(stamp, planes, 16)
        .expect("current");
    assert!(hits.is_empty());
    assert_eq!(unresolved.len(), 1);
    assert!(
        authority
            .canonical_rectangle_candidates(stamp, planes, 0)
            .is_none()
    );
    // A logical scene revision can change without an authored-stage edit.
    authority.spatial.canonical.scene_revision = Some(12);
    assert!(
        authority
            .canonical_rectangle_candidates(stamp, planes, 16)
            .is_none()
    );
    let current = CanonicalSpatialStamp {
        scene_revision: 12,
        ..stamp
    };
    authority
        .spatial
        .replace_canonical_members(vec![member("/A", 0.0, 1.0), member("/B", 0.0, 1.0)]);
    assert!(
        authority
            .canonical_rectangle_candidates(current, planes, 1)
            .is_none()
    );
    assert_eq!(
        authority
            .canonical_rectangle_candidates(current, planes, 2)
            .expect("complete")
            .0
            .len(),
        2
    );
    authority.spatial.retire_canonical_population();
    assert!(
        authority
            .canonical_rectangle_candidates(current, planes, 16)
            .is_none()
    );
    Ok(())
}

#[test]
fn dynamic_occurrence_retains_all_parts_without_a_static_exclusion_envelope() -> anyhow::Result<()>
{
    let live =
        LiveStage::new(usd_bevy::UsdSnippet::new("#usda 1.0\ndef Xform \"Root\" {}").open_stage()?);
    let source = CanonicalSourceRevision::capture(&live).expect("source");
    let mut authority = ResidencyAuthority::default();
    authority.spatial.canonical.source = Some(source);
    authority.spatial.canonical.ready = true;
    authority.spatial.canonical.membership_revision = 7;
    authority.spatial.canonical.scene_revision = Some(11);
    let mut occurrence = member("/Far", 100.0, 1.0).occurrence;
    occurrence.parts.push(CanonicalSpatialPart {
        source: SceneAnchor::active_session("/Far/Animated"),
        bounds: None,
        purpose: "default".into(),
    });
    let (static_members, dynamic) = partition_occurrences([occurrence]);
    assert!(static_members.is_empty());
    authority.spatial.canonical.dynamic = dynamic;
    let stamp = CanonicalSpatialStamp {
        source,
        membership_revision: 7,
        scene_revision: 11,
    };
    let planes = [
        DVec4::X,
        DVec4::new(-1.0, 0.0, 0.0, 2.0),
        DVec4::Y,
        DVec4::new(0.0, -1.0, 0.0, 2.0),
        DVec4::Z,
        DVec4::new(0.0, 0.0, -1.0, 2.0),
    ];
    let (hits, _) = authority
        .canonical_rectangle_candidates(stamp, planes, 16)
        .expect("current");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].parts.len(), 2);
    assert!(hits[0].parts[1].bounds.is_none());
    assert!(
        authority
            .canonical_rectangle_candidates(stamp, planes, 0)
            .is_none()
    );
    authority.spatial.retire_canonical_population();
    assert!(authority.spatial.canonical.dynamic.is_empty());
    Ok(())
}
