use std::time::Instant;

use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::{
    asset::{Assets, RenderAssetUsages},
    image::Image,
    mesh::Mesh,
    pbr::StandardMaterial,
};
use tempfile::tempdir;
use usd_model::{Bounds3, HashDigest, TransformSignature};
use viewport_protocol::RuntimeProfile;

use super::*;
use crate::cache::blobs::{BlobStore, PreparedMeshBlob, prepare_mesh_payload};
use crate::cache::{ProjectCacheDescriptor, ProjectCacheTarget};
use crate::document::runtime::delivery::{RuntimeHierarchyEntity, RuntimeHierarchyGeometry};
use crate::document::runtime::payload::{
    RUNTIME_MATERIAL_VERSION, RuntimeMaterialTextures, RuntimeTextureBlob, RuntimeTextureColorSpace,
};
use crate::project::catalog::manifest_store::ManifestStore;

#[test]
fn hydrated_material_preserves_authored_sidedness_and_cutoff() -> Result<()> {
    use bevy::render::render_resource::Face;

    let mut descriptor = RuntimeMaterialBlob {
        version: RUNTIME_MATERIAL_VERSION,
        base_color: [0.2, 0.3, 0.4, 0.8],
        emissive: [0.1, 0.2, 0.3, 1.0],
        perceptual_roughness: 0.4,
        metallic: 0.1,
        ior: 1.5,
        alpha_mode: RuntimeAlphaMode::Mask { cutoff: 0.45 },
        double_sided: true,
        unlit: false,
        uv_transform: [[1.0, 0.0], [0.0, 1.0], [0.0, 0.0]],
        textures: RuntimeMaterialTextures::default(),
    };
    let hydrated = standard_material(&descriptor, &HashMap::new())?;
    assert!(hydrated.double_sided);
    assert_eq!(hydrated.cull_mode, None);
    assert_eq!(hydrated.alpha_mode, AlphaMode::Mask(0.45));
    descriptor.double_sided = false;
    let hydrated = standard_material(&descriptor, &HashMap::new())?;
    assert!(!hydrated.double_sided);
    assert_eq!(hydrated.cull_mode, Some(Face::Back));
    assert_eq!(hydrated.alpha_mode, AlphaMode::Mask(0.45));
    Ok(())
}

#[test]
fn runtime_material_round_trip_rejects_old_versions_and_tracks_texture_content() -> Result<()> {
    use crate::document::runtime::payload::prepare_runtime_payloads_for_paths;
    use bevy::render::render_resource::Face;
    use usd_bevy::{UsdPrimRef, route::material::ProjectedSourceMaterial};

    let directory = tempdir()?;
    let store = FilesystemBlobStore::new(directory.path().join(OBJECTS_DIRECTORY))?;
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<Assets<StandardMaterial>>();
    let encoded = serde_json::to_vec(&RuntimeTextureBlob {
        version: 1,
        color_space: RuntimeTextureColorSpace::Srgb,
        width: 1,
        height: 1,
        rgba8: vec![255, 0, 0, 255],
    })?;
    let image = world
        .resource_mut::<Assets<Image>>()
        .add(RuntimeTexturePayload::decode(&encoded)?.into_image(None)?);
    let authored = StandardMaterial {
        base_color: Color::srgba(0.2, 0.3, 0.4, 0.8),
        emissive: LinearRgba::rgb(0.1, 0.2, 0.3),
        metallic: 0.25,
        perceptual_roughness: 0.45,
        ior: 1.4,
        alpha_mode: AlphaMode::Mask(0.35),
        double_sided: true,
        cull_mode: None,
        uv_transform: Affine2::from_scale_angle_translation(
            Vec2::new(2.0, 3.0),
            0.2,
            Vec2::new(0.4, 0.5),
        ),
        base_color_texture: Some(image.clone()),
        ..Default::default()
    };
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(authored.clone());
    world.spawn((
        UsdPrimRef::new("/Mesh"),
        ProjectedSourceMaterial(source.clone()),
    ));
    let paths = ["/Mesh".to_owned()];
    let first = prepare_runtime_payloads_for_paths(&mut world, &paths);
    assert!(first.complete);
    assert_eq!(first.materials.len(), 1);
    assert_eq!(first.textures.len(), 1);
    let material = &first.materials[0];
    let texture = &first.textures[0];
    assert_eq!(store.put(&material.bytes)?, material.blob_id);
    assert_eq!(store.put(&texture.bytes)?, texture.blob_id);
    let mut reference = RuntimeBlobReference {
        blob_id: material.blob_id.0.clone(),
        payload_kind: RuntimePayloadKind::Material,
        payload_version: RUNTIME_MATERIAL_VERSION,
        byte_size: material.bytes.len() as u64,
    };
    let bytes = read_blob(
        &store,
        &reference,
        RuntimePayloadKind::Material,
        RUNTIME_MATERIAL_VERSION,
    )?;
    let descriptor: RuntimeMaterialBlob = serde_json::from_slice(&bytes)?;
    descriptor.validate()?;
    let texture_reference = RuntimeBlobReference {
        blob_id: texture.blob_id.0.clone(),
        payload_kind: RuntimePayloadKind::Texture,
        payload_version: crate::document::runtime::payload::RUNTIME_TEXTURE_VERSION,
        byte_size: texture.bytes.len() as u64,
    };
    let texture_bytes = read_blob(
        &store,
        &texture_reference,
        RuntimePayloadKind::Texture,
        crate::document::runtime::payload::RUNTIME_TEXTURE_VERSION,
    )?;
    let hydrated_image = world
        .resource_mut::<Assets<Image>>()
        .add(RuntimeTexturePayload::decode(&texture_bytes)?.into_image(None)?);
    let hydrated = standard_material(
        &descriptor,
        &HashMap::from([(texture.blob_id.0.clone(), hydrated_image.clone())]),
    )?;
    assert_eq!(
        hydrated.base_color.to_srgba(),
        authored.base_color.to_srgba()
    );
    assert_eq!(hydrated.emissive, authored.emissive);
    assert_eq!(hydrated.alpha_mode, authored.alpha_mode);
    assert_eq!(hydrated.metallic, authored.metallic);
    assert_eq!(hydrated.perceptual_roughness, authored.perceptual_roughness);
    assert_eq!(hydrated.ior, authored.ior);
    assert_eq!(hydrated.uv_transform, authored.uv_transform);
    assert!(hydrated.double_sided);
    assert_eq!(hydrated.cull_mode, None::<Face>);
    assert_eq!(hydrated.base_color_texture, Some(hydrated_image));
    reference.payload_version = RUNTIME_MATERIAL_VERSION - 1;
    assert!(
        read_blob(
            &store,
            &reference,
            RuntimePayloadKind::Material,
            RUNTIME_MATERIAL_VERSION
        )
        .is_err()
    );
    let mut obsolete = descriptor;
    obsolete.version = RUNTIME_MATERIAL_VERSION - 1;
    assert!(obsolete.validate().is_err());
    reference.payload_version = RUNTIME_MATERIAL_VERSION + 1;
    assert!(
        read_blob(
            &store,
            &reference,
            RuntimePayloadKind::Material,
            RUNTIME_MATERIAL_VERSION
        )
        .is_err()
    );
    obsolete.version = RUNTIME_MATERIAL_VERSION + 1;
    assert!(obsolete.validate().is_err());

    // Same material handle and alpha mode, independently changed authored
    // scalar inputs must each alter the runtime payload identity.
    let changes: [fn(&mut StandardMaterial); 4] = [
        |material| material.base_color = Color::srgba(0.9, 0.3, 0.4, 0.8),
        |material| material.metallic = 0.8,
        |material| material.perceptual_roughness = 0.9,
        |material| material.emissive = LinearRgba::rgb(0.7, 0.2, 0.3),
    ];
    for change in changes {
        {
            let mut assets = world.resource_mut::<Assets<StandardMaterial>>();
            let mut material = assets.get_mut(&source).unwrap();
            *material = authored.clone();
            change(&mut material);
            assert_eq!(material.alpha_mode, authored.alpha_mode);
        }
        let updated = prepare_runtime_payloads_for_paths(&mut world, &paths);
        assert!(updated.complete);
        assert_ne!(updated.material_by_entity, first.material_by_entity);
    }
    *world
        .resource_mut::<Assets<StandardMaterial>>()
        .get_mut(&source)
        .unwrap() = authored.clone();

    // No material or image handle replacement: the content-derived texture
    // and material blob identities must still change on the next capture.
    world
        .resource_mut::<Assets<Image>>()
        .get_mut(&image)
        .unwrap()
        .data = Some(vec![0, 255, 0, 255]);
    let second = prepare_runtime_payloads_for_paths(&mut world, &paths);
    assert!(second.complete);
    assert_ne!(second.textures[0].blob_id, first.textures[0].blob_id);
    assert_ne!(second.material_by_entity, first.material_by_entity);
    assert_eq!(
        world
            .resource::<Assets<StandardMaterial>>()
            .get(&source)
            .unwrap()
            .base_color_texture,
        Some(image)
    );
    Ok(())
}

fn digest(value: u8) -> HashDigest {
    HashDigest::new([value; HashDigest::BYTE_LEN])
}

fn fixture() -> Result<(
    tempfile::TempDir,
    ActiveProjectCacheContext,
    RuntimeManifest,
    BlobId,
    BlobId,
)> {
    fixture_with_black_border(false)
}

fn fixture_with_black_border(
    black: bool,
) -> Result<(
    tempfile::TempDir,
    ActiveProjectCacheContext,
    RuntimeManifest,
    BlobId,
    BlobId,
)> {
    let project = tempdir()?;
    usd_git::Repository::init(project.path())?;
    let project_manifest = usd_project::ProjectManifestV1::new(
        usd_project::ProjectId::new_v4(),
        "Cache Fixture",
        usd_project::ProjectRoot::Empty,
        Vec::new(),
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(project.path(), &project_manifest)?;
    let store = FilesystemBlobStore::new(project.path().join(OBJECTS_DIRECTORY))?;

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
    let PreparedMeshBlob {
        blob_id: mesh_id,
        bytes: mesh_bytes,
    } = prepare_mesh_payload(&mesh)?;
    assert_eq!(store.put(&mesh_bytes)?, mesh_id);

    let (texture_version, texture_bytes) = if black {
        let mut bytes = b"NTEX".to_vec();
        bytes.extend(2u16.to_le_bytes());
        bytes.extend([1, 13]); // sRGB; U edge / V Black (1 + 0 + 4 * 3)
        for value in [1u32, 1, 1, 4] {
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend([255, 0, 0, 255]);
        (2, bytes)
    } else {
        let texture = RuntimeTextureBlob {
            version: 1,
            color_space: RuntimeTextureColorSpace::Srgb,
            width: 1,
            height: 1,
            rgba8: vec![255, 0, 0, 255],
        };
        (1, serde_json::to_vec(&texture)?)
    };
    let texture_id = store.put(&texture_bytes)?;

    let material = RuntimeMaterialBlob {
        version: RUNTIME_MATERIAL_VERSION,
        base_color: [0.2, 0.3, 0.4, 1.0],
        emissive: [0.0, 0.0, 0.0, 1.0],
        perceptual_roughness: 0.4,
        metallic: 0.1,
        ior: 1.5,
        alpha_mode: RuntimeAlphaMode::Opaque,
        double_sided: true,
        unlit: false,
        uv_transform: [[1.0, 0.0], [0.0, 1.0], [0.0, 0.0]],
        textures: RuntimeMaterialTextures {
            base_color: Some(texture_id.0.clone()),
            ..Default::default()
        },
    };
    let material_bytes = serde_json::to_vec(&material)?;
    let material_id = store.put(&material_bytes)?;

    let hierarchy = RuntimeHierarchyBlob {
        version: RUNTIME_HIERARCHY_VERSION,
        revision: "cache-revision".to_owned(),
        entities: vec![RuntimeHierarchyEntity {
            entity_key: "/World/Triangle".to_owned(),
            prim_path: "/World/Triangle".to_owned(),
            display_name: None,
            transform: TransformSignature {
                translation_mm: [0; 3],
                rotation_quantized: [0, 0, 0, 10_000],
                scale_quantized: [10_000; 3],
                hash: digest(1),
            },
            geometry: Some(RuntimeHierarchyGeometry {
                blob_id: mesh_id.0.clone(),
                vertex_count: 3,
                index_count: 3,
                local_bounds: Bounds3 {
                    min: [0.0; 3],
                    max: [1.0; 3],
                },
            }),
            material_blob_id: Some(material_id.0.clone()),
        }],
    };
    let hierarchy_bytes = serde_json::to_vec(&hierarchy)?;
    let hierarchy_id = store.put(&hierarchy_bytes)?;
    let manifest = RuntimeManifest {
        revision: "cache-revision".to_owned(),
        profile: RuntimeProfile::NativeMedium,
        hierarchy: RuntimeBlobReference {
            blob_id: hierarchy_id.0.clone(),
            payload_kind: RuntimePayloadKind::Hierarchy,
            payload_version: RUNTIME_HIERARCHY_VERSION,
            byte_size: hierarchy_bytes.len() as u64,
        },
        meshes: vec![RuntimeBlobReference {
            blob_id: mesh_id.0.clone(),
            payload_kind: RuntimePayloadKind::Mesh,
            payload_version: crate::cache::blobs::mesh_payload_version(&mesh_bytes)?,
            byte_size: mesh_bytes.len() as u64,
        }],
        materials: vec![RuntimeBlobReference {
            blob_id: material_id.0.clone(),
            payload_kind: RuntimePayloadKind::Material,
            payload_version: RUNTIME_MATERIAL_VERSION,
            byte_size: material_bytes.len() as u64,
        }],
        textures: vec![RuntimeBlobReference {
            blob_id: texture_id.0.clone(),
            payload_kind: RuntimePayloadKind::Texture,
            payload_version: texture_version,
            byte_size: texture_bytes.len() as u64,
        }],
    };
    let target = ProjectCacheTarget::ProjectRoot;
    let identity = ProjectCacheIdentity::for_project(
        project.path(),
        target.clone(),
        RuntimeProfile::NativeMedium,
        default_project_cache_config_hash(),
    )?;
    let store = ProjectCacheStore::new(project.path());
    let generation = store.advance_generation(&identity.target, identity.config_hash)?;
    let revision = identity.revision_digest(project.path())?;
    assert!(store.publish_generation(
        &ProjectCacheDescriptor::new(
            identity.clone(),
            ProjectCacheState::Ready,
            Some(manifest.clone()),
        )?,
        generation,
        revision
    )?);
    let project_root = project.path().to_path_buf();
    Ok((
        project,
        ActiveProjectCacheContext::from_identity(project_root, identity),
        manifest,
        mesh_id,
        material_id,
    ))
}

#[test]
fn ready_cache_hydrates_mesh_material_texture_and_seed_maps() -> Result<()> {
    let (project, context, _manifest, _mesh_id, _material_id) = fixture()?;
    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<ProjectionSeed>();

    assert!(hydrate_project_cache(&mut world, &context)?);
    assert_eq!(world.resource::<Assets<Mesh>>().len(), 1);
    assert_eq!(world.resource::<Assets<Image>>().len(), 1);
    assert_eq!(world.resource::<Assets<StandardMaterial>>().len(), 1);
    let material = world
        .resource::<Assets<StandardMaterial>>()
        .iter()
        .next()
        .map(|(_, material)| material)
        .expect("hydrated material");
    assert!(material.base_color_texture.is_some());
    assert_eq!(world.resource::<ProjectionSeed>().pending_meshes(), 1);
    assert_eq!(world.resource::<ProjectionSeed>().pending_materials(), 1);
    drop(project);
    assert_hydrated_v2_black_border_round_trip()
}

fn assert_hydrated_v2_black_border_round_trip() -> Result<()> {
    use usd_bevy::route::material::UsdTextureCache;
    let (_project, context, manifest, _, _) = fixture_with_black_border(true)?;
    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<ProjectionSeed>();
    assert!(hydrate_project_cache(&mut world, &context)?);
    let materials = world.resource::<Assets<StandardMaterial>>();
    let (_, material) = materials.iter().next().unwrap();
    let handle = material.base_color_texture.as_ref().unwrap();
    let axes = world
        .resource::<UsdTextureCache>()
        .authored_black_border(handle);
    assert_eq!(axes, [false, true]);
    let image = world.resource::<Assets<Image>>().get(handle).unwrap();
    let encoded = RuntimeTexturePayload::from_image(image, axes)
        .unwrap()
        .encode()?;
    assert_eq!(encoded[7], 13);
    assert_eq!(
        blake3::hash(&encoded).to_hex().to_string(),
        manifest.textures[0].blob_id
    );
    Ok(())
}

#[test]
fn corrupt_cache_is_rejected_before_seeds_are_published() -> Result<()> {
    let (project, context, manifest, mesh_id, _material_id) = fixture()?;
    let object = project
        .path()
        .join(OBJECTS_DIRECTORY)
        .join(&mesh_id.0[..2])
        .join(format!("{}.blob", mesh_id.0));
    std::fs::write(object, b"corrupt")?;

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<ProjectionSeed>();
    let error = hydrate_project_cache(&mut world, &context).expect_err("corrupt cache");
    assert!(error.to_string().contains("digest mismatch"));
    assert_eq!(world.resource::<ProjectionSeed>().pending_meshes(), 0);
    assert_eq!(world.resource::<ProjectionSeed>().pending_materials(), 0);
    assert_eq!(manifest.revision, "cache-revision");
    Ok(())
}

#[test]
fn missing_ready_descriptor_is_a_normal_cache_miss() -> Result<()> {
    let project = tempdir()?;
    usd_git::Repository::init(project.path())?;
    let manifest = usd_project::ProjectManifestV1::new(
        usd_project::ProjectId::new_v4(),
        "Cache Fixture",
        usd_project::ProjectRoot::Empty,
        Vec::new(),
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(project.path(), &manifest)?;
    let context = ActiveProjectCacheContext::new(
        project.path().to_path_buf(),
        ProjectCacheTarget::ProjectRoot,
        RuntimeProfile::NativeMedium,
        default_project_cache_config_hash(),
    )?;

    let mut world = World::new();
    assert!(!hydrate_project_cache(&mut world, &context)?);
    Ok(())
}

#[test]
fn pre_provenance_cache_misses_and_current_cache_rehydrates() -> Result<()> {
    let (project, context, manifest, _mesh_id, _material_id) = fixture()?;
    let store = ProjectCacheStore::new(project.path());
    let current_descriptor = store.descriptor_path(&context.identity)?;
    std::fs::remove_file(current_descriptor)?;

    let mut old_identity = context.identity.clone();
    old_identity.config_hash = usd_semantic::SemanticConfig::default().hash();
    let generation = store.advance_generation(&old_identity.target, old_identity.config_hash)?;
    let revision = old_identity.revision_digest(project.path())?;
    assert!(store.publish_generation(
        &ProjectCacheDescriptor::new(
            old_identity.clone(),
            ProjectCacheState::Ready,
            Some(manifest.clone()),
        )?,
        generation,
        revision
    )?);
    assert!(store.load(&old_identity)?.is_some());
    assert!(store.load(&context.identity)?.is_none());

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<ProjectionSeed>();
    assert!(!hydrate_project_cache(&mut world, &context)?);
    assert_eq!(world.resource::<ProjectionSeed>().pending_materials(), 0);

    let generation =
        store.advance_generation(&context.identity.target, context.identity.config_hash)?;
    let revision = context.identity.revision_digest(project.path())?;
    assert!(store.publish_generation(
        &ProjectCacheDescriptor::new(
            context.identity.clone(),
            ProjectCacheState::Ready,
            Some(manifest),
        )?,
        generation,
        revision
    )?);
    assert!(hydrate_project_cache(&mut world, &context)?);
    let material = world
        .resource::<Assets<StandardMaterial>>()
        .iter()
        .next()
        .map(|(_, material)| material)
        .expect("current cache material");
    assert_eq!(material.base_color, Color::srgba(0.2, 0.3, 0.4, 1.0));
    assert!(material.base_color_texture.is_some());
    Ok(())
}

#[test]
fn persistent_cache_hydration_diagnostic_records_repeated_runs() -> Result<()> {
    let (project, context, _manifest, _mesh_id, _material_id) = fixture()?;
    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<ProjectionSeed>();

    let cold_start = Instant::now();
    assert!(hydrate_project_cache(&mut world, &context)?);
    let cold_ms = cold_start.elapsed().as_secs_f64() * 1_000.0;

    let repeated_start = Instant::now();
    for _ in 0..3 {
        assert!(hydrate_project_cache(&mut world, &context)?);
    }
    let repeated_ms = repeated_start.elapsed().as_secs_f64() * 1_000.0;
    eprintln!(
        "[owner-review-3-c8] persistent-cache hydration: cold_ms={cold_ms:.3}, repeated_ms={repeated_ms:.3}, meshes={}, materials={}, textures={}",
        world.resource::<Assets<Mesh>>().len(),
        world.resource::<Assets<StandardMaterial>>().len(),
        world.resource::<Assets<Image>>().len(),
    );
    drop(project);
    Ok(())
}

fn interleaved_strips_mesh(quads_per_strip: usize) -> Mesh {
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut indices = Vec::new();
    let verts_per_strip = (quads_per_strip + 1) * 2;
    for strip in 0..2usize {
        let y_offset = (strip as f32) * 10.0;
        let z_offset = (strip as f32) * 0.5;
        for col in 0..=quads_per_strip {
            let x = col as f32;
            positions.push([x, y_offset, z_offset]);
            positions.push([x, y_offset + 1.0, z_offset]);
            normals.push([0.0, 0.0, 1.0]);
            normals.push([0.0, 0.0, 1.0]);
        }
    }
    let strip_b = verts_per_strip as u32;
    for col in 0..quads_per_strip {
        let a = (col * 2) as u32;
        let b = strip_b + a;
        indices.extend_from_slice(&[a, a + 2, a + 3]);
        indices.extend_from_slice(&[b, b + 2, b + 3]);
        indices.extend_from_slice(&[a, a + 3, a + 1]);
        indices.extend_from_slice(&[b, b + 3, b + 1]);
    }
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

fn mesh_triangle_positions(mesh: &Mesh) -> Vec<[[u32; 3]; 3]> {
    let Some(bevy::mesh::VertexAttributeValues::Float32x3(positions)) =
        mesh.attribute(Mesh::ATTRIBUTE_POSITION)
    else {
        panic!("mesh missing Float32x3 positions");
    };
    let indices: Vec<usize> = match mesh.indices().expect("indexed mesh") {
        Indices::U16(values) => values.iter().map(|&i| usize::from(i)).collect(),
        Indices::U32(values) => values.iter().map(|&i| i as usize).collect(),
    };
    indices
        .chunks_exact(3)
        .map(|tri| {
            [
                positions[tri[0]].map(f32::to_bits),
                positions[tri[1]].map(f32::to_bits),
                positions[tri[2]].map(f32::to_bits),
            ]
        })
        .collect()
}

fn same_cyclic_positions(a: [[u32; 3]; 3], b: [[u32; 3]; 3]) -> bool {
    (a[0] == b[0] && a[1] == b[1] && a[2] == b[2])
        || (a[0] == b[1] && a[1] == b[2] && a[2] == b[0])
        || (a[0] == b[2] && a[1] == b[0] && a[2] == b[1])
}

fn runtime_material_blob(alpha_mode: RuntimeAlphaMode, alpha: f32) -> RuntimeMaterialBlob {
    RuntimeMaterialBlob {
        version: RUNTIME_MATERIAL_VERSION,
        base_color: [0.3, 0.5, 0.7, alpha],
        emissive: [0.0, 0.0, 0.0, 1.0],
        perceptual_roughness: 0.4,
        metallic: 0.1,
        ior: 1.5,
        alpha_mode,
        double_sided: false,
        unlit: false,
        uv_transform: [[1.0, 0.0], [0.0, 1.0], [0.0, 0.0]],
        textures: RuntimeMaterialTextures::default(),
    }
}

fn multi_occurrence_cache_fixture(
    mesh: &Mesh,
    occurrences: Vec<(&str, Option<RuntimeMaterialBlob>)>,
) -> Result<(tempfile::TempDir, ActiveProjectCacheContext, BlobId)> {
    let project = tempdir()?;
    usd_git::Repository::init(project.path())?;
    let project_manifest = usd_project::ProjectManifestV1::new(
        usd_project::ProjectId::new_v4(),
        "Derivative Qualification Fixture",
        usd_project::ProjectRoot::Empty,
        Vec::new(),
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(project.path(), &project_manifest)?;
    let store = FilesystemBlobStore::new(project.path().join(OBJECTS_DIRECTORY))?;

    let PreparedMeshBlob {
        blob_id: mesh_id,
        bytes: mesh_bytes,
    } = prepare_mesh_payload(mesh)?;
    assert_eq!(store.put(&mesh_bytes)?, mesh_id);

    let mut material_refs = HashMap::new();
    let mut entities = Vec::with_capacity(occurrences.len());
    let index_count = mesh.indices().map_or(0, Indices::len) as u32;
    let vertex_count = mesh.count_vertices() as u32;

    for (idx, (prim_path, material)) in occurrences.into_iter().enumerate() {
        let material_blob_id = if let Some(mat) = material {
            let bytes = serde_json::to_vec(&mat)?;
            let id = store.put(&bytes)?;
            material_refs
                .entry(id.0.clone())
                .or_insert_with(|| RuntimeBlobReference {
                    blob_id: id.0.clone(),
                    payload_kind: RuntimePayloadKind::Material,
                    payload_version: crate::document::runtime::payload::RUNTIME_MATERIAL_VERSION,
                    byte_size: bytes.len() as u64,
                });
            Some(id.0)
        } else {
            None
        };
        entities.push(RuntimeHierarchyEntity {
            entity_key: prim_path.to_owned(),
            prim_path: prim_path.to_owned(),
            display_name: None,
            transform: TransformSignature {
                translation_mm: [0; 3],
                rotation_quantized: [0, 0, 0, 10_000],
                scale_quantized: [10_000; 3],
                hash: digest((idx + 1) as u8),
            },
            geometry: Some(RuntimeHierarchyGeometry {
                blob_id: mesh_id.0.clone(),
                vertex_count,
                index_count,
                local_bounds: Bounds3 {
                    min: [0.0; 3],
                    max: [10.0; 3],
                },
            }),
            material_blob_id,
        });
    }

    let hierarchy = RuntimeHierarchyBlob {
        version: RUNTIME_HIERARCHY_VERSION,
        revision: "derivative-fixture".to_owned(),
        entities,
    };
    let hierarchy_bytes = serde_json::to_vec(&hierarchy)?;
    let hierarchy_id = store.put(&hierarchy_bytes)?;
    let manifest = RuntimeManifest {
        revision: "derivative-fixture".to_owned(),
        profile: RuntimeProfile::NativeMedium,
        hierarchy: RuntimeBlobReference {
            blob_id: hierarchy_id.0.clone(),
            payload_kind: RuntimePayloadKind::Hierarchy,
            payload_version: RUNTIME_HIERARCHY_VERSION,
            byte_size: hierarchy_bytes.len() as u64,
        },
        meshes: vec![RuntimeBlobReference {
            blob_id: mesh_id.0.clone(),
            payload_kind: RuntimePayloadKind::Mesh,
            payload_version: crate::cache::blobs::mesh_payload_version(&mesh_bytes)?,
            byte_size: mesh_bytes.len() as u64,
        }],
        materials: material_refs.into_values().collect(),
        textures: Vec::new(),
    };
    let target = ProjectCacheTarget::ProjectRoot;
    let identity = ProjectCacheIdentity::for_project(
        project.path(),
        target,
        RuntimeProfile::NativeMedium,
        default_project_cache_config_hash(),
    )?;
    let cache_store = ProjectCacheStore::new(project.path());
    let generation = cache_store.advance_generation(&identity.target, identity.config_hash)?;
    let revision = identity.revision_digest(project.path())?;
    assert!(cache_store.publish_generation(
        &ProjectCacheDescriptor::new(identity.clone(), ProjectCacheState::Ready, Some(manifest),)?,
        generation,
        revision,
    )?);
    let project_root = project.path().to_path_buf();
    Ok((
        project,
        ActiveProjectCacheContext::from_identity(project_root, identity),
        mesh_id,
    ))
}

#[test]
fn hydration_preserves_canonical_triangle_order_for_non_opaque_unclassified_and_shared_mixed_meshes()
-> Result<()> {
    use crate::cache::render_derivative::OverdrawMode;

    let canonical_mesh = interleaved_strips_mesh(6);
    let canonical_tris = mesh_triangle_positions(&canonical_mesh);

    let disqualifying_cases: Vec<(&str, Vec<(&str, Option<RuntimeMaterialBlob>)>)> = vec![
        (
            "blend",
            vec![(
                "/World/Blend",
                Some(runtime_material_blob(RuntimeAlphaMode::Blend, 0.5)),
            )],
        ),
        (
            "premultiplied",
            vec![(
                "/World/Premultiplied",
                Some(runtime_material_blob(RuntimeAlphaMode::Premultiplied, 0.5)),
            )],
        ),
        (
            "add",
            vec![(
                "/World/Add",
                Some(runtime_material_blob(RuntimeAlphaMode::Add, 0.5)),
            )],
        ),
        (
            "multiply",
            vec![(
                "/World/Multiply",
                Some(runtime_material_blob(RuntimeAlphaMode::Multiply, 0.5)),
            )],
        ),
        (
            "mask",
            vec![(
                "/World/Mask",
                Some(runtime_material_blob(
                    RuntimeAlphaMode::Mask { cutoff: 0.5 },
                    1.0,
                )),
            )],
        ),
        (
            "alpha_to_coverage",
            vec![(
                "/World/AlphaToCoverage",
                Some(runtime_material_blob(
                    RuntimeAlphaMode::AlphaToCoverage,
                    1.0,
                )),
            )],
        ),
        (
            "opaque_with_fractional_alpha",
            vec![(
                "/World/FractionalAlpha",
                Some(runtime_material_blob(RuntimeAlphaMode::Opaque, 0.75)),
            )],
        ),
        ("unclassified_material", vec![("/World/Unclassified", None)]),
        (
            "shared_mixed_opaque_and_transparent",
            vec![
                (
                    "/World/OpaqueOccurrence",
                    Some(runtime_material_blob(RuntimeAlphaMode::Opaque, 1.0)),
                ),
                (
                    "/World/TransparentOccurrence",
                    Some(runtime_material_blob(RuntimeAlphaMode::Blend, 0.4)),
                ),
            ],
        ),
    ];

    for overdraw in [OverdrawMode::Disabled, OverdrawMode::OpaqueQualified] {
        let policy = RenderDerivativePolicy::Enabled { overdraw };
        for (label, occurrences) in &disqualifying_cases {
            let (_project, context, _mesh_id) =
                multi_occurrence_cache_fixture(&canonical_mesh, occurrences.clone())?;
            let mut world = World::new();
            world.init_resource::<Assets<Mesh>>();
            world.init_resource::<Assets<Image>>();
            world.init_resource::<Assets<StandardMaterial>>();
            world.init_resource::<ProjectionSeed>();

            assert!(hydrate_project_cache_with_policy(
                &mut world, &context, policy
            )?);
            assert_eq!(
                world.resource::<Assets<Mesh>>().len(),
                1,
                "case {label} must share a single mesh asset with zero duplicate geometry"
            );
            let (mesh_id, hydrated_mesh) = world
                .resource::<Assets<Mesh>>()
                .iter()
                .next()
                .expect("hydrated mesh");
            let hydrated_tris = mesh_triangle_positions(hydrated_mesh);
            assert_eq!(
                hydrated_tris, canonical_tris,
                "case {label} with overdraw={overdraw:?} must preserve exact canonical triangle order"
            );
            let index = world.resource::<RenderDerivativeIndex>();
            assert!(
                !index.has_reordered_triangles(mesh_id),
                "case {label} must not register reordered triangles"
            );
            assert_eq!(index.canonical_blob_id(mesh_id), None);
        }
    }
    Ok(())
}

#[test]
fn opaque_hydration_registers_bijection_and_preserves_canonical_blob_identity_for_capture()
-> Result<()> {
    use crate::cache::historical_geometry::{
        HistoricalGeometryCache, attach_render_blobs, attach_render_blobs_for_entities,
        prepare_render_blobs, prepare_render_blobs_for_entities,
    };
    use crate::cache::render_derivative::OverdrawMode;
    use crate::document::stages::recovery::RecoverySettings;
    use bevy::mesh::Mesh3d;
    use usd_bevy::{PathStore, PrimEntities, UsdPrimRef};
    use usd_model::{
        EntityKey, EntitySnapshot, GeometrySignature, IdentitySource, QuantizedPoint3,
        SemanticInfo, SemanticSnapshot, SnapshotId, SnapshotSource,
    };

    let canonical_mesh = interleaved_strips_mesh(6);
    let canonical_tris = mesh_triangle_positions(&canonical_mesh);
    let (project, context, canonical_blob_id) = multi_occurrence_cache_fixture(
        &canonical_mesh,
        vec![(
            "/World/OpaqueStrips",
            Some(runtime_material_blob(RuntimeAlphaMode::Opaque, 1.0)),
        )],
    )?;

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<ProjectionSeed>();
    world.insert_resource(RecoverySettings {
        project_root: project.path().to_path_buf(),
    });
    world.insert_resource(HistoricalGeometryCache::default());

    assert!(hydrate_project_cache_with_policy(
        &mut world,
        &context,
        RenderDerivativePolicy::Enabled {
            overdraw: OverdrawMode::OpaqueQualified,
        },
    )?);

    let mesh_handle = {
        let mut meshes = world.resource_mut::<Assets<Mesh>>();
        let mesh_id = meshes.ids().next().expect("hydrated mesh id");
        meshes
            .get_strong_handle(mesh_id)
            .expect("hydrated mesh strong handle")
    };
    let mesh_id = mesh_handle.id();
    let derived_mesh = world
        .resource::<Assets<Mesh>>()
        .get(&mesh_handle)
        .expect("hydrated derived mesh");
    let derived_tris = mesh_triangle_positions(derived_mesh);
    assert_ne!(
        derived_tris, canonical_tris,
        "opaque interleaved mesh must be reordered so mapping and blob tests are falsifiable"
    );
    let rehashed_derivative_blob = prepare_mesh_payload(derived_mesh)?.blob_id;
    assert_ne!(
        rehashed_derivative_blob, canonical_blob_id,
        "reordered derivative bytes must differ from canonical blob hash"
    );

    {
        let index = world.resource::<RenderDerivativeIndex>();
        assert_eq!(index.canonical_blob_id(mesh_id), Some(&canonical_blob_id));
        let mut seen = vec![false; canonical_tris.len()];
        for (derived_tri, &tri_positions) in derived_tris.iter().enumerate() {
            let src_tri = index
                .canonical_triangle_index(mesh_id, derived_tri)
                .expect("every derived triangle must map to a canonical triangle")
                as usize;
            assert!(!seen[src_tri], "source triangle bijection must be unique");
            seen[src_tri] = true;
            assert!(same_cyclic_positions(
                tri_positions,
                canonical_tris[src_tri]
            ));
        }
        assert!(seen.into_iter().all(|present| present));
    }

    let mut prim_entities = PrimEntities::default();
    let mut paths = PathStore::default();
    let entity = world
        .spawn((UsdPrimRef::new("/World/OpaqueStrips"), Mesh3d(mesh_handle)))
        .id();
    prim_entities.insert(&mut paths, "/World/OpaqueStrips", entity);
    world.insert_resource(paths);
    world.insert_resource(prim_entities);

    let make_entity = || EntitySnapshot {
        key: EntityKey::from("/World/OpaqueStrips"),
        prim_path: "/World/OpaqueStrips".to_owned(),
        identity_source: IdentitySource::PrimPath,
        semantic: SemanticInfo::default(),
        transform: TransformSignature {
            translation_mm: [0; 3],
            rotation_quantized: [0, 0, 0, 10_000],
            scale_quantized: [10_000; 3],
            hash: digest(1),
        },
        geometry: Some(GeometrySignature {
            vertex_count: canonical_mesh.count_vertices() as u32,
            index_count: canonical_mesh.indices().map_or(0, Indices::len) as u32,
            local_bounds: Bounds3 {
                min: [0.0; 3],
                max: [10.0; 3],
            },
            local_centroid: QuantizedPoint3([0; 3]),
            topology_hash: digest(2),
            shape_hash: digest(3),
            render_blob: None,
        }),
        properties: Vec::new(),
        metadata_hash: digest(4),
        full_hash: digest(5),
    };
    let make_snapshot = || SemanticSnapshot {
        snapshot_id: SnapshotId("derivative-capture".to_owned()),
        source: SnapshotSource::Working {
            session: "test".to_owned(),
            live_revision: 1,
        },
        config_hash: digest(6),
        entities: [(EntityKey::from("/World/OpaqueStrips"), make_entity())]
            .into_iter()
            .collect(),
    };

    // 1. prepare_render_blobs preserves canonical BlobId and does not queue derivative payload.
    let mut snap = make_snapshot();
    let prepared = prepare_render_blobs(&mut world, &mut snap);
    assert!(
        prepared.is_empty(),
        "derivative mesh must not emit a re-hashed PreparedMeshBlob"
    );
    assert_eq!(
        snap.entities[&EntityKey::from("/World/OpaqueStrips")]
            .geometry
            .as_ref()
            .and_then(|g| g.render_blob.as_ref()),
        Some(&canonical_blob_id)
    );

    // 2. prepare_render_blobs_for_entities preserves canonical BlobId.
    let mut upserts = vec![make_entity()];
    let prepared_delta = prepare_render_blobs_for_entities(&mut world, &mut upserts);
    assert!(prepared_delta.is_empty());
    assert_eq!(
        upserts[0]
            .geometry
            .as_ref()
            .and_then(|g| g.render_blob.as_ref()),
        Some(&canonical_blob_id)
    );

    // 3. attach_render_blobs preserves canonical BlobId and never writes derivative blob to disk.
    let mut snap_attach = make_snapshot();
    attach_render_blobs(&mut world, &mut snap_attach);
    assert_eq!(
        snap_attach.entities[&EntityKey::from("/World/OpaqueStrips")]
            .geometry
            .as_ref()
            .and_then(|g| g.render_blob.as_ref()),
        Some(&canonical_blob_id)
    );

    // 4. attach_render_blobs_for_entities preserves canonical BlobId.
    let mut upserts_attach = vec![make_entity()];
    attach_render_blobs_for_entities(&mut world, &mut upserts_attach);
    assert_eq!(
        upserts_attach[0]
            .geometry
            .as_ref()
            .and_then(|g| g.render_blob.as_ref()),
        Some(&canonical_blob_id)
    );

    let store = FilesystemBlobStore::new(project.path().join(OBJECTS_DIRECTORY))?;
    assert!(store.contains(&canonical_blob_id)?);
    assert!(
        !store.contains(&rehashed_derivative_blob)?,
        "re-hashed derivative BlobId must never be written to OBJECTS_DIRECTORY"
    );
    Ok(())
}

#[test]
fn runtime_transparency_transitions_restore_canonical_triangle_order_in_place() -> Result<()> {
    use crate::cache::render_derivative::OverdrawMode;
    use crate::viewport::navigation::section_box::SectionBoxState;
    use crate::viewport::navigation::section_box::clipping::{
        InspectionTransparency, SectionClipDiagnostics, SectionClipMaterial,
        SectionClipProjectionState, register_surface_observers, sync_section_box_clipping,
    };
    use crate::viewport::navigation::selection::{HoveredTarget, SelectedTargets};
    use crate::viewport::presentation::{DisplayToggles, ViewerSettingsState};
    use crate::viewport::rendering::scene::{SceneAnchorIndex, register_scene_index_observers};
    use crate::viewport::stage::StageInfo;
    use bevy::MinimalPlugins;
    use bevy::app::{App, PostUpdate};
    use bevy::asset::{AssetApp, AssetEventSystems, AssetPlugin};
    use bevy::ecs::schedule::IntoScheduleConfigs;
    use bevy::mesh::Mesh3d;
    use bevy::pbr::MeshMaterial3d;
    use bevy::prelude::GlobalTransform;
    use usd_bevy::UsdPrimRef;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    use viewport_protocol::{SceneAnchor, SelectionReadModel};

    let canonical_mesh = interleaved_strips_mesh(6);
    let canonical_tris = mesh_triangle_positions(&canonical_mesh);

    let build_app = |context: &ActiveProjectCacheContext| -> Result<(
        App,
        bevy::ecs::entity::Entity,
        bevy::asset::Handle<Mesh>,
        bevy::asset::Handle<StandardMaterial>,
    )> {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .init_asset::<Image>()
            .init_asset::<StandardMaterial>()
            .init_asset::<SectionClipMaterial>()
            .init_resource::<ProjectionSeed>()
            .init_resource::<SectionBoxState>()
            .init_resource::<ViewerSettingsState>()
            .init_resource::<DisplayToggles>()
            .init_resource::<HoveredTarget>()
            .init_resource::<SelectedTargets>()
            .init_resource::<SceneAnchorIndex>()
            .init_resource::<SectionClipProjectionState>()
            .init_resource::<SectionClipDiagnostics>()
            .init_resource::<InspectionTransparency>()
            .insert_resource(StageInfo {
                activation_generation: 1,
                ..StageInfo::default()
            })
            .add_systems(
                PostUpdate,
                sync_section_box_clipping.after(AssetEventSystems),
            );
        register_scene_index_observers(&mut app);
        register_surface_observers(&mut app);

        assert!(hydrate_project_cache_with_policy(
            app.world_mut(),
            context,
            RenderDerivativePolicy::Enabled {
                overdraw: OverdrawMode::OpaqueQualified,
            },
        )?);
        let mesh_handle = {
            let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
            let mesh_id = meshes.ids().next().expect("hydrated mesh id");
            meshes
                .get_strong_handle(mesh_id)
                .expect("hydrated mesh handle")
        };
        let mat_handle = {
            let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
            let mat_id = materials.ids().next().expect("hydrated material id");
            materials
                .get_strong_handle(mat_id)
                .expect("hydrated material handle")
        };
        let entity = app
            .world_mut()
            .spawn((
                UsdPrimRef::new("/World/OpaqueStrips"),
                Mesh3d(mesh_handle.clone()),
                MeshMaterial3d(mat_handle.clone()),
                ProjectedSourceMaterial(mat_handle.clone()),
                GlobalTransform::IDENTITY,
            ))
            .id();
        Ok((app, entity, mesh_handle, mat_handle))
    };

    // Subcase A: InspectionTransparency restores canonical triangle order in-place on the same frame.
    {
        let (_project, context, canonical_blob_id) = multi_occurrence_cache_fixture(
            &canonical_mesh,
            vec![(
                "/World/OpaqueStrips",
                Some(runtime_material_blob(RuntimeAlphaMode::Opaque, 1.0)),
            )],
        )?;
        let (mut app, entity, mesh_handle, _mat_handle) = build_app(&context)?;
        let mesh_id = mesh_handle.id();
        app.update();
        assert!(
            app.world()
                .resource::<RenderDerivativeIndex>()
                .has_reordered_triangles(mesh_id),
            "opaque mesh must remain reordered before InspectionTransparency is enabled"
        );

        let anchor = SceneAnchor::active_session("/World/OpaqueStrips");
        app.insert_resource(SceneAnchorIndex::from_test_entity(anchor.clone(), entity));
        app.world_mut().resource_mut::<SectionBoxState>().targets = vec![anchor.clone()];
        app.world_mut()
            .resource_mut::<SelectedTargets>()
            .replace(SelectionReadModel {
                targets: vec![anchor.clone()],
                primary: Some(anchor),
            })
            .expect("select target");
        app.world_mut()
            .resource_mut::<InspectionTransparency>()
            .set(1, Some(0.4))
            .expect("enable inspection transparency");
        app.update();

        assert!(
            app.world()
                .entity(entity)
                .contains::<MeshMaterial3d<SectionClipMaterial>>(),
            "InspectionTransparency must wrap the selected entity with SectionClipMaterial"
        );

        assert_eq!(
            app.world().resource::<Assets<Mesh>>().len(),
            1,
            "InspectionTransparency restoration must not create a second Mesh asset"
        );
        let restored = app
            .world()
            .resource::<Assets<Mesh>>()
            .get(&mesh_handle)
            .expect("restored mesh");
        let restored_tris = mesh_triangle_positions(restored);
        assert_eq!(restored_tris.len(), canonical_tris.len());
        for (idx, (actual, expected)) in restored_tris.iter().zip(canonical_tris.iter()).enumerate()
        {
            assert!(
                same_cyclic_positions(*actual, *expected),
                "InspectionTransparency must restore canonical triangle slot {idx}"
            );
        }
        let index = app.world().resource::<RenderDerivativeIndex>();
        assert!(!index.has_reordered_triangles(mesh_id));
        assert_eq!(index.canonical_triangle_index(mesh_id, 0), None);
        assert_eq!(index.canonical_blob_id(mesh_id), Some(&canonical_blob_id));
    }

    // Subcase B: Runtime StandardMaterial component update to AlphaMode::Blend restores on the same frame.
    {
        let (_project, context, canonical_blob_id) = multi_occurrence_cache_fixture(
            &canonical_mesh,
            vec![(
                "/World/OpaqueStrips",
                Some(runtime_material_blob(RuntimeAlphaMode::Opaque, 1.0)),
            )],
        )?;
        let (mut app, entity, mesh_handle, _mat_handle) = build_app(&context)?;
        let mesh_id = mesh_handle.id();
        app.update();
        assert!(
            app.world()
                .resource::<RenderDerivativeIndex>()
                .has_reordered_triangles(mesh_id)
        );

        let blend_mat = app
            .world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial {
                base_color: Color::srgba(0.2, 0.4, 0.8, 0.5),
                alpha_mode: AlphaMode::Blend,
                ..Default::default()
            });
        app.world_mut()
            .entity_mut(entity)
            .insert(MeshMaterial3d(blend_mat));
        app.update();

        assert_eq!(app.world().resource::<Assets<Mesh>>().len(), 1);
        let restored_tris = mesh_triangle_positions(
            app.world()
                .resource::<Assets<Mesh>>()
                .get(&mesh_handle)
                .expect("restored mesh"),
        );
        for (idx, (actual, expected)) in restored_tris.iter().zip(canonical_tris.iter()).enumerate()
        {
            assert!(
                same_cyclic_positions(*actual, *expected),
                "AlphaMode::Blend component swap must restore canonical triangle slot {idx}"
            );
        }
        let index = app.world().resource::<RenderDerivativeIndex>();
        assert!(!index.has_reordered_triangles(mesh_id));
        assert_eq!(index.canonical_blob_id(mesh_id), Some(&canonical_blob_id));
    }

    // Subcase C: Opaque-only asset edits preserve reordered derivative state, while
    // in-place transmissive material edits restore canonical triangle order on the exact same frame.
    {
        let (_project, context, canonical_blob_id) = multi_occurrence_cache_fixture(
            &canonical_mesh,
            vec![(
                "/World/OpaqueStrips",
                Some(runtime_material_blob(RuntimeAlphaMode::Opaque, 1.0)),
            )],
        )?;
        let (mut app, _entity, mesh_handle, mat_handle) = build_app(&context)?;
        let mesh_id = mesh_handle.id();
        app.update();
        assert!(
            app.world()
                .resource::<RenderDerivativeIndex>()
                .has_reordered_triangles(mesh_id)
        );

        // Opaque-only scalar edit must keep the derivative reordered.
        app.world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .get_mut(&mat_handle)
            .expect("hydrated standard material")
            .perceptual_roughness = 0.9;
        app.update();
        assert!(
            app.world()
                .resource::<RenderDerivativeIndex>()
                .has_reordered_triangles(mesh_id),
            "opaque-only roughness mutation must not disturb reordered triangle state"
        );

        // In-place transmissive mutation must restore canonical order within one update
        // because sync_section_box_clipping runs in PostUpdate after AssetEventSystems.
        app.world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .get_mut(&mat_handle)
            .expect("hydrated standard material")
            .specular_transmission = 0.6;
        app.update();

        assert_eq!(app.world().resource::<Assets<Mesh>>().len(), 1);
        let restored_tris = mesh_triangle_positions(
            app.world()
                .resource::<Assets<Mesh>>()
                .get(&mesh_handle)
                .expect("restored mesh"),
        );
        for (idx, (actual, expected)) in restored_tris.iter().zip(canonical_tris.iter()).enumerate()
        {
            assert!(
                same_cyclic_positions(*actual, *expected),
                "in-place transmissive material edit must restore canonical triangle slot {idx} on the same frame"
            );
        }
        let index = app.world().resource::<RenderDerivativeIndex>();
        assert!(!index.has_reordered_triangles(mesh_id));
        assert_eq!(index.canonical_triangle_index(mesh_id, 0), None);
        assert_eq!(index.canonical_blob_id(mesh_id), Some(&canonical_blob_id));
    }
    Ok(())
}

#[test]
fn overlays_plugin_post_update_schedule_runs_without_cycle_and_restores_same_frame() -> Result<()> {
    use crate::cache::render_derivative::OverdrawMode;
    use crate::viewport::navigation::camera::CameraMount;
    use crate::viewport::navigation::input::ViewportNavigationInput;
    use crate::viewport::navigation::section_box::clipping::SectionClipMaterial;
    use crate::viewport::navigation::selection::SelectedTargets;
    use crate::viewport::presentation::{OverlaysPlugin, ViewerSettingsState, ViewportEventOutbox};
    use crate::viewport::rendering::governor::ViewQualityGovernor;
    use crate::viewport::rendering::scene::SceneAnchorIndex;
    use crate::viewport::stage::StageInfo;
    use bevy::MinimalPlugins;
    use bevy::app::App;
    use bevy::asset::{AssetApp, AssetPlugin};
    use bevy::camera::CameraProjectionPlugin;
    use bevy::camera::visibility::VisibilityPlugin;
    use bevy::gizmos::GizmoPlugin;
    use bevy::mesh::Mesh3d;
    use bevy::pbr::MeshMaterial3d;
    use bevy::pbr::wireframe::WireframeConfig;
    use bevy::prelude::{ClearColor, GlobalTransform, Transform};
    use bevy::transform::TransformPlugin;
    use bevy_glacial::prelude::{GizmoOptions, GroundGrid};
    use usd_bevy::route::material::ProjectedSourceMaterial;
    use usd_bevy::{FallbackMaterialColor, UsdPrimRef};

    let canonical_mesh = interleaved_strips_mesh(6);
    let canonical_tris = mesh_triangle_positions(&canonical_mesh);
    let (_project, context, canonical_blob_id) = multi_occurrence_cache_fixture(
        &canonical_mesh,
        vec![(
            "/World/OpaqueStrips",
            Some(runtime_material_blob(RuntimeAlphaMode::Opaque, 1.0)),
        )],
    )?;

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        TransformPlugin,
        VisibilityPlugin,
        CameraProjectionPlugin,
        GizmoPlugin,
        OverlaysPlugin,
    ))
    .init_asset::<Mesh>()
    .init_asset::<Image>()
    .init_asset::<bevy::mesh::skinning::SkinnedMeshInverseBindposes>()
    .init_asset::<StandardMaterial>()
    .init_asset::<SectionClipMaterial>()
    .init_resource::<ProjectionSeed>()
    .init_resource::<ViewportNavigationInput>()
    .init_resource::<ViewerSettingsState>()
    .init_resource::<CameraMount>()
    .init_resource::<StageInfo>()
    .init_resource::<SceneAnchorIndex>()
    .init_resource::<SelectedTargets>()
    .init_resource::<ViewportEventOutbox>()
    .init_resource::<ClearColor>()
    .init_resource::<FallbackMaterialColor>()
    .init_resource::<GizmoOptions>()
    .init_resource::<GroundGrid>()
    .init_resource::<WireframeConfig>()
    .init_resource::<ViewQualityGovernor>();
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;

    assert!(hydrate_project_cache_with_policy(
        app.world_mut(),
        &context,
        RenderDerivativePolicy::Enabled {
            overdraw: OverdrawMode::OpaqueQualified,
        },
    )?);
    let mesh_handle = {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        let mesh_id = meshes.ids().next().expect("hydrated mesh id");
        meshes
            .get_strong_handle(mesh_id)
            .expect("hydrated mesh handle")
    };
    let mat_handle = {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let mat_id = materials.ids().next().expect("hydrated material id");
        materials
            .get_strong_handle(mat_id)
            .expect("hydrated material handle")
    };
    app.world_mut().spawn((
        UsdPrimRef::new("/World/OpaqueStrips"),
        Mesh3d(mesh_handle.clone()),
        MeshMaterial3d(mat_handle.clone()),
        ProjectedSourceMaterial(mat_handle.clone()),
        Transform::IDENTITY,
        GlobalTransform::IDENTITY,
    ));

    // Verifies OverlaysPlugin's PostUpdate schedule initializes and executes cleanly
    // without cycle panics while keeping opaque meshes reordered.
    app.update();
    let mesh_id = mesh_handle.id();
    assert!(
        app.world()
            .resource::<RenderDerivativeIndex>()
            .has_reordered_triangles(mesh_id)
    );

    // In-place material transparency edit must restore canonical triangle order
    // on the exact same frame under OverlaysPlugin's production PostUpdate ordering.
    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .get_mut(&mat_handle)
        .expect("hydrated standard material")
        .alpha_mode = AlphaMode::Blend;
    app.update();

    assert_eq!(app.world().resource::<Assets<Mesh>>().len(), 1);
    let restored_tris = mesh_triangle_positions(
        app.world()
            .resource::<Assets<Mesh>>()
            .get(&mesh_handle)
            .expect("restored mesh"),
    );
    for (idx, (actual, expected)) in restored_tris.iter().zip(canonical_tris.iter()).enumerate() {
        assert!(
            same_cyclic_positions(*actual, *expected),
            "OverlaysPlugin PostUpdate must restore canonical triangle slot {idx} on the same frame"
        );
    }
    let index = app.world().resource::<RenderDerivativeIndex>();
    assert!(!index.has_reordered_triangles(mesh_id));
    assert_eq!(index.canonical_blob_id(mesh_id), Some(&canonical_blob_id));
    Ok(())
}
