use std::fs;
use std::path::Path;

use super::*;

#[test]
fn filesystem_store_is_content_addressed_and_idempotent() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = FilesystemBlobStore::new(directory.path().join(".usdhub/cache/objects"))?;

    let first = store.put(b"mesh-payload")?;
    let second = store.put(b"mesh-payload")?;
    let other = store.put(b"different-payload")?;

    assert_eq!(first, second);
    assert_ne!(first, other);
    assert_eq!(
        store.get(&first)?.as_deref(),
        Some(b"mesh-payload".as_slice())
    );
    assert!(store.contains(&first)?);

    let object = store.object_path(&first)?;
    assert!(object.is_file());
    assert_eq!(
        object.parent().and_then(Path::file_name),
        Some(std::ffi::OsStr::new(&first.0[..2]))
    );
    Ok(())
}

#[test]
fn corrupt_blob_is_detected() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = FilesystemBlobStore::new(directory.path().join("objects"))?;
    let id = store.put(b"valid-payload")?;
    fs::write(store.object_path(&id)?, b"corrupt")?;

    let error = store
        .get(&id)
        .expect_err("corrupt object should be rejected");
    assert!(error.to_string().contains("digest mismatch"));
    Ok(())
}

#[test]
fn mesh_blob_round_trips() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = FilesystemBlobStore::new(directory.path().join("objects"))?;
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 0.0, 1.0]; 3]);
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_UV_0,
        vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, vec![[1.0, 0.0, 0.0, 1.0]; 3]);
    mesh.insert_indices(Indices::U32(vec![0, 1, 2]));

    let expected = MeshBlob::from_bevy_mesh(&mesh)?;
    let id = put_mesh(&store, &mesh)?;
    let updated_bytes = store.get(&id)?.unwrap();
    assert!(
        updated_bytes.starts_with(b"NMSH"),
        "new mesh writes use a distinct binary format"
    );
    let restored = get_mesh(&store, &id)?.expect("mesh blob should exist");
    assert_eq!(expected, MeshBlob::from_bevy_mesh(&restored)?);

    let mut legacy = expected.clone();
    legacy.version = 1;
    let old_bytes = serde_json::to_vec(&legacy)?;
    let old_id = store.put(&old_bytes)?;
    let old_mesh = get_mesh(&store, &old_id)?.expect("legacy mesh is still readable");
    assert_eq!(expected, MeshBlob::from_bevy_mesh(&old_mesh)?);
    assert_ne!(id, old_id);
    assert_eq!(updated_bytes.len(), 172);
    assert!(updated_bytes.len() < old_bytes.len());
    println!(
        "mesh fixture cache hits: 2/2, v1={} bytes, v2={} bytes",
        old_bytes.len(),
        updated_bytes.len()
    );

    legacy.indices[2] = 99;
    let malformed_index = store.put(&serde_json::to_vec(&legacy)?)?;
    assert!(get_mesh(&store, &malformed_index).is_err());
    let mut oversized = updated_bytes[..16].to_vec();
    oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(get_mesh(&store, &store.put(&oversized)?).is_err());
    let truncated = store.put(&updated_bytes[..updated_bytes.len() - 1])?;
    assert!(get_mesh(&store, &truncated).is_err());
    assert_eq!(store.get(&old_id)?.unwrap(), old_bytes);

    mesh.insert_attribute(Mesh::ATTRIBUTE_TANGENT, vec![[1.0, 0.0, 0.0, 1.0]; 3]);
    mesh.insert_indices(Indices::U16(vec![0, 1, 2]));
    let extended_id = put_mesh(&store, &mesh)?;
    let extended_bytes = store.get(&extended_id)?.unwrap();
    assert_eq!(validate_mesh_payload(&extended_bytes)?, 3);
    // Every emitted attribute/index stream uses raw mode until qualification.
    let mut cursor = 16;
    while cursor < extended_bytes.len() {
        assert_eq!(extended_bytes[cursor], 0);
        let len = u32::from_le_bytes(extended_bytes[cursor + 1..cursor + 5].try_into()?) as usize;
        cursor += 5 + len;
    }
    assert_eq!(cursor, extended_bytes.len());
    // Immutable NMS3 mode-1 fixture: a single point with twelve zero bytes.
    let mut compressed = b"NMS3".to_vec();
    compressed.extend([0, 0]); // point topology, no index stream
    compressed.extend(1u16.to_le_bytes()); // position attribute
    compressed.extend(1u32.to_le_bytes()); // vertex count
    compressed.extend(0u32.to_le_bytes()); // index count
    compressed.push(1); // historical zero-run mode
    compressed.extend(1u32.to_le_bytes());
    compressed.push(0x8b); // zero run of length 12
    assert_eq!(validate_mesh_payload(&compressed)?, 3);
    let compressed_id = store.put(&compressed)?;
    let compressed_mesh = get_mesh(&store, &compressed_id)?.unwrap();
    assert!(
        matches!(compressed_mesh.attribute(Mesh::ATTRIBUTE_POSITION),
        Some(bevy::mesh::VertexAttributeValues::Float32x3(values)) if values == &vec![[0.0; 3]])
    );
    assert_eq!(store.get(&compressed_id)?.unwrap(), compressed);
    let extended = get_mesh(&store, &extended_id)?.unwrap();
    assert!(matches!(extended.indices(), Some(Indices::U16(indices)) if indices == &[0, 1, 2]));
    assert_eq!(
        extended.attribute(Mesh::ATTRIBUTE_TANGENT),
        mesh.attribute(Mesh::ATTRIBUTE_TANGENT)
    );
    assert!(validate_mesh_payload(&extended_bytes[..extended_bytes.len() - 1]).is_err());
    Ok(())
}

#[test]
fn invalid_blob_id_cannot_escape_store_root() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = FilesystemBlobStore::new(directory.path().join("objects"))?;
    let error = store
        .get(&BlobId("../outside".to_owned()))
        .expect_err("invalid id");
    assert!(error.to_string().contains("invalid blob id"));
    Ok(())
}

#[test]
fn streaming_verify_bounded_and_contains_handle_multi_mib_valid_corrupt_and_oversized() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let store = FilesystemBlobStore::new(directory.path().join("objects"))?;

    // Span dozens of 64 KiB streaming chunks plus an unaligned trailing tail.
    let payload_len = 3 * 1024 * 1024 + 123;
    let payload: Vec<u8> = (0..payload_len)
        .map(|index: usize| ((index.wrapping_mul(31)) ^ (index >> 8)) as u8)
        .collect();
    let id = store.put(&payload)?;

    let (valid_outcome, valid_evidence) = store.verify_bounded_with_evidence(&id, payload_len)?;
    assert_eq!(valid_outcome, BoundedBlobVerifyOutcome::Valid);
    assert_eq!(
        valid_evidence.map(|evidence| evidence.len()),
        Some(payload_len as u64)
    );
    assert!(store.contains(&id)?);

    // Ceiling strictly smaller than payload_len (cap + 1 boundary) rejects without reading full payload.
    assert_eq!(
        store.verify_bounded(&id, payload_len - 1)?,
        BoundedBlobVerifyOutcome::SizeLimitExceeded {
            observed_bytes: payload_len as u64,
        }
    );

    // Flip a single byte well past the first 64 KiB chunk.
    let object_path = store.object_path(&id)?;
    let mut flipped = payload.clone();
    flipped[2 * 1024 * 1024 + 17] ^= 0x80;
    fs::write(&object_path, &flipped)?;

    assert_eq!(
        store.verify_bounded(&id, payload_len)?,
        BoundedBlobVerifyOutcome::DigestMismatch
    );
    let contains_err = store
        .contains(&id)
        .expect_err("streaming contains must report digest mismatch");
    assert!(contains_err.to_string().contains("digest mismatch"));
    Ok(())
}

#[test]
fn staged_temp_object_cleans_up_on_drop_and_preserves_oversized_destination_on_publish()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let objects_dir = directory.path().join("objects");
    let store = FilesystemBlobStore::new(&objects_dir)?;

    // Dropping an unpublished staged object removes its temporary file.
    let unpublished_payload = b"unpublished-staged-blob-payload";
    let staged = store.stage_temp_object(unpublished_payload, 1024)?;
    let temp_path = staged.temp_path.clone();
    assert!(temp_path.is_file());
    drop(staged);
    assert!(
        !temp_path.exists(),
        "dropping an unpublished staged blob must remove its temp file"
    );

    // Publishing a valid staged object places it cleanly under its shard path.
    let payload = b"published-staged-blob-payload";
    let mut staged_publish = store.stage_temp_object(payload, 1024)?;
    let published_id = store
        .publish_staged_object_locked(&mut staged_publish, 1024)?
        .expect("staged blob should publish");
    assert_eq!(
        store.get(&published_id)?.as_deref(),
        Some(payload.as_slice())
    );

    // Oversized destination strictly exceeding max_bytes must never be overwritten.
    let cap = payload.len();
    let oversized_destination_bytes = vec![0x5Au8; cap + 1];
    let object_path = store.object_path(&published_id)?;
    fs::write(&object_path, &oversized_destination_bytes)?;

    let mut replacement = store.stage_temp_object(payload, cap)?;
    let replacement_temp = replacement.temp_path.clone();
    assert!(
        store
            .publish_staged_object_locked(&mut replacement, cap)?
            .is_none(),
        "oversized existing blob must not be overwritten by staged publish"
    );
    drop(replacement);
    assert!(
        !replacement_temp.exists(),
        "rejected staged replacement temp file must be cleaned up on drop"
    );
    assert_eq!(fs::read(&object_path)?, oversized_destination_bytes);
    Ok(())
}
