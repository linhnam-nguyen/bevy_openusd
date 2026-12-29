use super::*;

pub(in crate::viewport::navigation::selection) fn fixture_stamp() -> FrameStamp {
    FrameStamp {
        scene: 1,
        hierarchy: Some(3),
        stage: Some(4),
        selection: 5,
        clipping: Some((7, false)),
        section: None,
        camera: CameraStamp {
            entity: Entity::PLACEHOLDER,
            clip_from_view: Mat4::IDENTITY,
            logical_size: Vec2::splat(100.0),
            physical_size: UVec2::splat(100),
            physical_position: UVec2::ZERO,
        },
        geometry: GeometryProof::Resident(ResidentGeometryProof {
            binding: 2,
            canonical: None,
            progressive: Some(6),
            mesh_assets: Tick::new(1),
            sources: HashMap::new(),
        }),
        nodes: HashMap::new(),
    }
}

fn resident_proof(stamp: &mut FrameStamp) -> &mut ResidentGeometryProof {
    let GeometryProof::Resident(proof) = &mut stamp.geometry else {
        panic!("resident fixture")
    };
    proof
}

fn press(fence: &mut FrameFence, stamp: FrameStamp) -> Option<u64> {
    // Complete two previous presentation boundaries, then admit the press.
    fence.finish_frame(Tick::new(10), None);
    fence.finish_frame(Tick::new(20), None);
    fence.observe(Some(stamp));
    fence.press_revision(Tick::new(30))
}

#[test]
fn same_handle_mesh_mutation_and_resident_rebind_retire_press() {
    let mut fence = FrameFence::default();
    let stamp = fixture_stamp();
    let revision = press(&mut fence, stamp.clone());
    assert!(fence.matches(revision));
    let mut changed = stamp.clone();
    resident_proof(&mut changed).mesh_assets = Tick::new(31);
    fence.observe(Some(changed));
    assert!(!fence.matches(revision));
    fence.observe(Some(stamp.clone()));
    assert!(!fence.matches(revision)); // ABA cannot resurrect the press.
    let current = fence.observe(Some(stamp.clone()));
    let mut rebound = stamp;
    resident_proof(&mut rebound).binding += 1;
    fence.observe(Some(rebound));
    assert!(!fence.matches(current));
}

#[test]
fn propagated_parent_movement_invalidates_post_update_proof() {
    let mut fence = FrameFence::default();
    let mut stamp = fixture_stamp();
    stamp.nodes.insert(
        Entity::PLACEHOLDER,
        NodeStamp {
            parent: None,
            ticks: [Some(Tick::new(1)); 6],
        },
    );
    let revision = press(&mut fence, stamp.clone());
    assert!(fence.matches(revision));
    stamp.nodes.get_mut(&Entity::PLACEHOLDER).unwrap().ticks[2] = Some(Tick::new(31));
    assert!(!fence.finish_frame(Tick::new(40), Some(stamp)));
    assert!(!fence.matches(revision));
}

#[test]
fn stable_frame_proof_and_clipped_stability_boundary() {
    let mut fence = FrameFence::default();
    let mut stamp = fixture_stamp();
    stamp.clipping = Some((7, true));
    resident_proof(&mut stamp).mesh_assets = Tick::new(15);
    // Ordinary last-frame proof would pass, but two-frame clipping gate does not.
    assert!(press(&mut fence, stamp.clone()).is_none());
    assert!(fence.finish_frame(Tick::new(40), Some(stamp.clone())));
    assert!(fence.press_revision(Tick::new(41)).is_some());
    fence.retire();
    assert!(!fence.matches(Some(1)));
}

#[test]
fn source_removal_and_unavailable_source_cannot_match_old_revision() {
    let mut fence = FrameFence::default();
    let mut stamp = fixture_stamp();
    resident_proof(&mut stamp).sources.insert(
        Entity::PLACEHOLDER,
        GeometryStamp {
            ticks: [Some(Tick::new(1)); 9],
        },
    );
    let revision = press(&mut fence, stamp.clone());
    resident_proof(&mut stamp).sources.clear();
    assert!(!fence.finish_frame(Tick::new(40), Some(stamp)));
    assert!(!fence.matches(revision));
    fence.observe(None);
    assert!(fence.press_revision(Tick::new(50)).is_none());
}

#[test]
fn independent_fences_do_not_share_revision_or_aba_state() {
    let mut through = FrameFence::default();
    let mut resident = FrameFence::default();
    let stamp = fixture_stamp();
    let through_revision = press(&mut through, stamp.clone());
    let resident_revision = press(&mut resident, stamp.clone());
    assert!(through.matches(through_revision));
    let mut rebound = stamp.clone();
    resident_proof(&mut rebound).binding += 1;
    resident.observe(Some(rebound));
    assert!(!resident.matches(resident_revision));
    assert!(through.matches(through_revision));
    resident.observe(Some(stamp));
    assert!(!resident.matches(resident_revision));
}

#[test]
fn per_hit_static_surface_alignment_allows_unrelated_deformed_sibling_and_rejects_unsupported_hits()
{
    let mut world = World::new();
    let static_entity = world.spawn_empty().id();
    let skinned_entity = world.spawn_empty().id();
    let morphed_entity = world.spawn_empty().id();
    let packed_entity = world.spawn_empty().id();
    let lod_entity = world.spawn_empty().id();
    let untracked_entity = world.spawn_empty().id();

    let static_ticks = [
        Some(Tick::new(1)),
        None,
        None,
        Some(Tick::new(1)),
        None,
        None,
        None,
        None,
        None,
    ];
    let mut skinned_ticks = static_ticks;
    skinned_ticks[6] = Some(Tick::new(2));
    let mut morphed_ticks = static_ticks;
    morphed_ticks[7] = Some(Tick::new(3));
    let mut packed_ticks = static_ticks;
    packed_ticks[1] = Some(Tick::new(4));
    let mut lod_ticks = static_ticks;
    lod_ticks[2] = Some(Tick::new(5));

    let mut stamp = fixture_stamp();
    resident_proof(&mut stamp).sources.insert(
        static_entity,
        GeometryStamp {
            ticks: static_ticks,
        },
    );
    assert!(
        stamp.static_surface_alignment_ready_for(static_entity),
        "static CPU triangle hit alone must qualify"
    );

    resident_proof(&mut stamp).sources.insert(
        skinned_entity,
        GeometryStamp {
            ticks: skinned_ticks,
        },
    );
    resident_proof(&mut stamp).sources.insert(
        morphed_entity,
        GeometryStamp {
            ticks: morphed_ticks,
        },
    );
    resident_proof(&mut stamp).sources.insert(
        packed_entity,
        GeometryStamp {
            ticks: packed_ticks,
        },
    );
    resident_proof(&mut stamp)
        .sources
        .insert(lod_entity, GeometryStamp { ticks: lod_ticks });

    assert!(
        stamp.static_surface_alignment_ready_for(static_entity),
        "unrelated deformed/packed/LOD siblings must not disqualify a static CPU hit"
    );
    assert!(!stamp.static_surface_alignment_ready_for(skinned_entity));
    assert!(!stamp.static_surface_alignment_ready_for(morphed_entity));
    assert!(!stamp.static_surface_alignment_ready_for(packed_entity));
    assert!(!stamp.static_surface_alignment_ready_for(lod_entity));
    assert!(!stamp.static_surface_alignment_ready_for(untracked_entity));
}
