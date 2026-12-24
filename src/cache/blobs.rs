//! Content-addressed storage for derived runtime payloads.
//!
//! Large render payloads do not belong in ordinary project metadata rows. The
//! first backend is deliberately local and boring: objects are keyed by their
//! BLAKE3 digest and written atomically under an `objects/<shard>/` directory.
//! A future remote backend can implement [`BlobStore`] without changing the
//! payload references stored in the project model.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology, VertexAttributeValues};
use serde::{Deserialize, Serialize};
use usd_model::BlobId;

use super::mesh_codec;
use crate::project::storage::CACHE_OBJECTS_RELATIVE_PATH;

pub(crate) const OBJECTS_DIRECTORY: &str = CACHE_OBJECTS_RELATIVE_PATH;

#[derive(Debug)]
pub(super) struct BlobDigestMismatch {
    expected: String,
    actual: String,
}

impl std::fmt::Display for BlobDigestMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "blob digest mismatch for {}: stored bytes hash to {}",
            self.expected, self.actual
        )
    }
}
impl std::error::Error for BlobDigestMismatch {}

#[derive(Debug)]
pub(super) struct BlobSizeLimitExceeded {
    blob_id: String,
    max_bytes: usize,
    observed_bytes: u64,
}

impl std::fmt::Display for BlobSizeLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "blob {} exceeds its encoded byte limit ({} > {})",
            self.blob_id, self.observed_bytes, self.max_bytes
        )
    }
}

impl std::error::Error for BlobSizeLimitExceeded {}

/// Storage interface for content-addressed derived payloads.
pub(crate) trait BlobStore {
    fn put(&self, bytes: &[u8]) -> Result<BlobId>;
    fn get(&self, id: &BlobId) -> Result<Option<Vec<u8>>>;
    fn contains(&self, id: &BlobId) -> Result<bool>;

    fn get_bounded(&self, id: &BlobId, max_bytes: usize) -> Result<Option<Vec<u8>>> {
        let bytes = self.get(id)?;
        anyhow::ensure!(
            bytes.as_ref().is_none_or(|bytes| bytes.len() <= max_bytes),
            "blob {} exceeds its encoded byte limit",
            id.0
        );
        Ok(bytes)
    }
}

/// Outcome of verifying an existing CAS blob under an explicit byte ceiling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BoundedBlobVerifyOutcome {
    Valid,
    Missing,
    DigestMismatch,
    SizeLimitExceeded { observed_bytes: u64 },
}

/// Immutable mesh payload prepared on the Bevy owner thread and persisted by
/// the runtime-delivery worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreparedMeshBlob {
    pub(crate) blob_id: BlobId,
    pub(crate) bytes: Vec<u8>,
}

/// Local filesystem implementation of [`BlobStore`].
///
/// The supplied path is the `objects` directory itself. An object with digest
/// `abcdef...` is stored as `<root>/ab/abcdef....blob`.
#[derive(Clone, Debug)]
pub(crate) struct FilesystemBlobStore {
    root: PathBuf,
}

impl FilesystemBlobStore {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if root.as_os_str().is_empty() {
            bail!("blob store root must not be empty");
        }
        super::sync::qualify_cache_directory(&root, false)?;
        Ok(Self { root })
    }

    pub(super) fn object_path(&self, id: &BlobId) -> Result<PathBuf> {
        validate_blob_id(id)?;
        Ok(self.root.join(&id.0[..2]).join(format!("{}.blob", id.0)))
    }

    fn temporary_path(&self, id: &BlobId) -> Result<PathBuf> {
        validate_blob_id(id)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Ok(self.root.join(format!(
            ".{}.{}.{}.tmp.blob",
            id.0,
            std::process::id(),
            nonce
        )))
    }
}

impl BlobStore for FilesystemBlobStore {
    fn put(&self, bytes: &[u8]) -> Result<BlobId> {
        let id = BlobId(blake3::hash(bytes).to_hex().to_string());
        let destination = self.object_path(&id)?;
        if super::sync::qualify_cache_file(&destination, false)? {
            // Only a proved digest mismatch may be repaired. Operational
            // errors and aliases must never be treated as corrupt content.
            match self.get(&id) {
                Ok(Some(_)) => return Ok(id),
                Ok(None) => {}
                Err(error) if error.downcast_ref::<BlobDigestMismatch>().is_some() => {}
                Err(error) => return Err(error),
            }
        }
        super::sync::qualify_cache_file(&destination, true)?;
        let temporary = self.temporary_path(&id)?;
        super::sync::write_bytes_atomic_durable(&temporary, &destination, bytes)
            .with_context(|| format!("publish blob {}", id.0))?;

        Ok(id)
    }

    fn get(&self, id: &BlobId) -> Result<Option<Vec<u8>>> {
        self.read_object(id, None)
    }

    fn get_bounded(&self, id: &BlobId, max_bytes: usize) -> Result<Option<Vec<u8>>> {
        self.read_object(id, Some(max_bytes))
    }

    fn contains(&self, id: &BlobId) -> Result<bool> {
        // Validate the digest as well as existence. This makes corruption
        // observable to callers instead of reporting a bad object as usable.
        Ok(self.get(id)?.is_some())
    }
}

impl FilesystemBlobStore {
    pub(crate) fn verify_bounded(
        &self,
        id: &BlobId,
        max_bytes: usize,
    ) -> Result<BoundedBlobVerifyOutcome> {
        match self.read_object(id, Some(max_bytes)) {
            Ok(Some(_)) => Ok(BoundedBlobVerifyOutcome::Valid),
            Ok(None) => Ok(BoundedBlobVerifyOutcome::Missing),
            Err(error) if error.downcast_ref::<BlobDigestMismatch>().is_some() => {
                Ok(BoundedBlobVerifyOutcome::DigestMismatch)
            }
            Err(error) => {
                if let Some(limit) = error.downcast_ref::<BlobSizeLimitExceeded>() {
                    Ok(BoundedBlobVerifyOutcome::SizeLimitExceeded {
                        observed_bytes: limit.observed_bytes,
                    })
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(crate) fn put_bounded(&self, bytes: &[u8], max_bytes: usize) -> Result<Option<BlobId>> {
        let id = BlobId(blake3::hash(bytes).to_hex().to_string());
        if bytes.len() > max_bytes {
            return Err(BlobSizeLimitExceeded {
                blob_id: id.0,
                max_bytes,
                observed_bytes: bytes.len() as u64,
            }
            .into());
        }
        let destination = self.object_path(&id)?;
        if super::sync::qualify_cache_file(&destination, false)? {
            match self.verify_bounded(&id, max_bytes)? {
                BoundedBlobVerifyOutcome::Valid => return Ok(Some(id)),
                BoundedBlobVerifyOutcome::Missing | BoundedBlobVerifyOutcome::DigestMismatch => {}
                BoundedBlobVerifyOutcome::SizeLimitExceeded { .. } => return Ok(None),
            }
        }
        super::sync::qualify_cache_file(&destination, true)?;
        let temporary = self.temporary_path(&id)?;
        super::sync::write_bytes_atomic_durable(&temporary, &destination, bytes)
            .with_context(|| format!("publish blob {}", id.0))?;
        Ok(Some(id))
    }

    fn read_object(&self, id: &BlobId, max_bytes: Option<usize>) -> Result<Option<Vec<u8>>> {
        let path = self.object_path(id)?;
        if !super::sync::qualify_cache_file(&path, false)? {
            return Ok(None);
        }
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("read blob {}", path.display()));
            }
        };
        let mut bytes = Vec::new();
        if let Some(max_bytes) = max_bytes {
            let file_len = file.metadata()?.len();
            if file_len > max_bytes as u64 {
                return Err(BlobSizeLimitExceeded {
                    blob_id: id.0.clone(),
                    max_bytes,
                    observed_bytes: file_len,
                }
                .into());
            }
            file.take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut bytes)?;
            if bytes.len() > max_bytes {
                return Err(BlobSizeLimitExceeded {
                    blob_id: id.0.clone(),
                    max_bytes,
                    observed_bytes: bytes.len() as u64,
                }
                .into());
            }
        } else {
            file.read_to_end(&mut bytes)?;
        }
        let actual = blake3::hash(&bytes).to_hex().to_string();
        if actual != id.0 {
            return Err(BlobDigestMismatch {
                expected: id.0.clone(),
                actual,
            }
            .into());
        }
        Ok(Some(bytes))
    }
}

fn validate_blob_id(id: &BlobId) -> Result<()> {
    if !super::is_valid_lower_hex_64(&id.0) {
        bail!(
            "invalid blob id {:?}: expected 64 lowercase hexadecimal characters",
            id.0
        );
    }
    Ok(())
}

/// Renderer-neutral triangle-list mesh data. JSON v1 remains readable.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct MeshBlob {
    pub(crate) version: u16,
    pub(crate) positions: Vec<[f32; 3]>,
    pub(crate) normals: Option<Vec<[f32; 3]>>,
    pub(crate) uvs: Option<Vec<[f32; 2]>>,
    pub(crate) colors: Option<Vec<[f32; 4]>>,
    pub(crate) indices: Vec<u32>,
}

impl MeshBlob {
    pub(crate) fn from_bevy_mesh(mesh: &Mesh) -> Result<Self> {
        if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
            bail!(
                "mesh blob serializer supports triangle lists, got {:?}",
                mesh.primitive_topology()
            );
        }

        let positions = match mesh.attribute(Mesh::ATTRIBUTE_POSITION) {
            Some(VertexAttributeValues::Float32x3(values)) => values.clone(),
            Some(other) => bail!("mesh positions use unsupported attribute {:?}", other),
            None => bail!("mesh blob requires position data"),
        };
        let normals = match mesh.attribute(Mesh::ATTRIBUTE_NORMAL) {
            Some(VertexAttributeValues::Float32x3(values)) => Some(values.clone()),
            Some(other) => bail!("mesh normals use unsupported attribute {:?}", other),
            None => None,
        };
        let uvs = match mesh.attribute(Mesh::ATTRIBUTE_UV_0) {
            Some(VertexAttributeValues::Float32x2(values)) => Some(values.clone()),
            Some(other) => bail!("mesh UVs use unsupported attribute {:?}", other),
            None => None,
        };
        let colors = match mesh.attribute(Mesh::ATTRIBUTE_COLOR) {
            Some(VertexAttributeValues::Float32x4(values)) => Some(values.clone()),
            Some(other) => bail!("mesh colors use unsupported attribute {:?}", other),
            None => None,
        };
        let indices = match mesh.indices() {
            Some(Indices::U16(values)) => values.iter().map(|&value| value as u32).collect(),
            Some(Indices::U32(values)) => values.clone(),
            None => bail!("mesh blob requires indexed geometry"),
        };
        let mesh = Self {
            version: mesh_codec::BINARY_VERSION,
            positions,
            normals,
            uvs,
            colors,
            indices,
        };
        mesh.validate()?;
        Ok(mesh)
    }

    pub(super) fn validate(&self) -> Result<()> {
        if !matches!(
            self.version,
            mesh_codec::LEGACY_JSON_VERSION | mesh_codec::BINARY_VERSION
        ) {
            bail!("unsupported mesh blob version {}", self.version);
        }
        if !self.indices.len().is_multiple_of(3) {
            bail!("triangle-list mesh index count must be divisible by three");
        }
        validate_attribute_len("normals", self.normals.as_deref(), self.positions.len())?;
        validate_attribute_len("UVs", self.uvs.as_deref(), self.positions.len())?;
        validate_attribute_len("colors", self.colors.as_deref(), self.positions.len())?;
        if self
            .indices
            .iter()
            .any(|&index| index as usize >= self.positions.len())
        {
            bail!("mesh index exceeds vertex count");
        }
        validate_finite_components("positions", Some(&self.positions))?;
        validate_finite_components("normals", self.normals.as_deref())?;
        validate_finite_components("UVs", self.uvs.as_deref())?;
        validate_finite_components("colors", self.colors.as_deref())?;
        Ok(())
    }

    pub(crate) fn to_bevy_mesh(&self) -> Result<Mesh> {
        self.validate()?;
        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        );
        mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, self.positions.clone());
        if let Some(normals) = &self.normals {
            mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals.clone());
        }
        if let Some(uvs) = &self.uvs {
            mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, uvs.clone());
        }
        if let Some(colors) = &self.colors {
            mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, colors.clone());
        }
        mesh.insert_indices(Indices::U32(self.indices.clone()));
        Ok(mesh)
    }
}

fn validate_finite_components<const N: usize>(
    name: &str,
    values: Option<&[[f32; N]]>,
) -> Result<()> {
    if values.is_some_and(|values| values.iter().flatten().any(|value| !value.is_finite())) {
        bail!("mesh {name} contain a non-finite component");
    }
    Ok(())
}

fn validate_attribute_len<T>(name: &str, values: Option<&[T]>, expected: usize) -> Result<()> {
    if let Some(values) = values
        && values.len() != expected
    {
        bail!(
            "mesh {name} attribute has {} values, expected {expected}",
            values.len()
        );
    }
    Ok(())
}

pub(crate) fn put_mesh(store: &impl BlobStore, mesh: &Mesh) -> Result<BlobId> {
    let prepared = prepare_mesh_payload(mesh)?;
    let stored = store.put(&prepared.bytes)?;
    if stored != prepared.blob_id {
        bail!(
            "BlobStore returned digest {} for prepared mesh {}, refusing mismatched payload",
            stored.0,
            prepared.blob_id.0
        );
    }
    Ok(stored)
}

/// Encode a projected mesh without touching the filesystem or another
/// blocking data-plane resource.
pub(crate) fn prepare_mesh_payload(mesh: &Mesh) -> Result<PreparedMeshBlob> {
    let bytes = if super::mesh_v3::requires_extended(mesh) {
        super::mesh_v3::encode(mesh)?
    } else {
        let blob = MeshBlob::from_bevy_mesh(mesh)?;
        mesh_codec::encode(&blob)?
    };
    let blob_id = BlobId(blake3::hash(&bytes).to_hex().to_string());
    Ok(PreparedMeshBlob { blob_id, bytes })
}

pub(crate) fn get_mesh(store: &impl BlobStore, id: &BlobId) -> Result<Option<Mesh>> {
    let Some(bytes) = read_mesh_payload(store, id)? else {
        return Ok(None);
    };
    Ok(Some(decode_mesh_payload(&bytes)?))
}

pub(crate) fn mesh_payload_version(bytes: &[u8]) -> Result<u16> {
    if bytes.starts_with(b"NMS3") {
        super::mesh_v3::decode(bytes)?;
        Ok(3)
    } else {
        mesh_codec::payload_version(bytes)
    }
}

pub(crate) fn read_mesh_payload(store: &impl BlobStore, id: &BlobId) -> Result<Option<Vec<u8>>> {
    store.get_bounded(id, mesh_codec::MAX_RENDER_BLOB_BYTES)
}

pub(crate) fn decode_mesh_payload(bytes: &[u8]) -> Result<Mesh> {
    if bytes.starts_with(b"NMS3") {
        super::mesh_v3::decode(bytes)
    } else {
        mesh_codec::decode(bytes)?.to_bevy_mesh()
    }
}

pub(crate) fn validate_mesh_payload(bytes: &[u8]) -> Result<u16> {
    if bytes.starts_with(b"NMS3") {
        super::mesh_v3::decode(bytes)?;
        Ok(3)
    } else {
        Ok(mesh_codec::decode(bytes)?.version)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/project/cache/blobs_repair_tests.rs"]
mod repair_tests;
#[cfg(test)]
#[path = "../../tests/unit/project/cache/blobs_tests.rs"]
mod tests;
