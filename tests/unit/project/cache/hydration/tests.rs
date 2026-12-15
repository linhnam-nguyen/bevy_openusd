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
