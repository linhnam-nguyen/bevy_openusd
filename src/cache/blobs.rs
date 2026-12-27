//! Content-addressed storage for derived runtime payloads.
//!
//! Large render payloads do not belong in ordinary project metadata rows. The
//! first backend is deliberately local and boring: objects are keyed by their
//! BLAKE3 digest and written atomically under an `objects/<shard>/` directory.
//! A future remote backend can implement [`BlobStore`] without changing the
//! payload references stored in the project model.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology, VertexAttributeValues};
use serde::{Deserialize, Serialize};
use usd_model::BlobId;

use super::mesh_codec;
use crate::project::storage::CACHE_OBJECTS_RELATIVE_PATH;

pub(crate) const OBJECTS_DIRECTORY: &str = CACHE_OBJECTS_RELATIVE_PATH;
const STREAM_VERIFY_BUFFER_BYTES: usize = 64 * 1024;
static NEXT_TEMP_BLOB_NONCE: AtomicU64 = AtomicU64::new(1);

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

/// Lightweight filesystem metadata snapshot captured alongside an outside-lock
/// verification so locked publication can revalidate in O(1) via `fs::metadata`
/// without re-reading or re-hashing the payload under `project.lock`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BlobFileEvidence {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(windows)]
    creation_time: u64,
    #[cfg(windows)]
    last_write_time: u64,
    #[cfg(windows)]
    file_attributes: u32,
}

impl BlobFileEvidence {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                dev: metadata.dev(),
                ino: metadata.ino(),
                ctime: metadata.ctime(),
                ctime_nsec: metadata.ctime_nsec(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                creation_time: metadata.creation_time(),
                last_write_time: metadata.last_write_time(),
                file_attributes: metadata.file_attributes(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        }
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }
}

/// Outcome of reading a bounded CAS blob together with filesystem evidence
/// captured from the open handle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BoundedBlobReadOutcome {
    Valid { bytes: Vec<u8> },
    Missing,
    DigestMismatch { evidence: Option<BlobFileEvidence> },
    SizeLimitExceeded { observed_bytes: u64 },
}

/// Temporary CAS object written and synced outside `project.lock`.
///
/// Dropping an unpublished instance removes its temporary file automatically.
#[derive(Debug)]
pub(crate) struct StagedBlobObject {
    blob_id: BlobId,
    byte_len: usize,
    temp_path: PathBuf,
    published: bool,
}

impl Drop for StagedBlobObject {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

enum StreamVerifyDetail {
    Valid,
    Missing,
    DigestMismatch { actual: String },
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
        let time_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let sequence = NEXT_TEMP_BLOB_NONCE.fetch_add(1, Ordering::Relaxed);
        Ok(self.root.join(format!(
            ".{}.{}.{}{:06}.tmp.blob",
            id.0,
            std::process::id(),
            time_nanos,
            sequence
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
            match self.contains(&id) {
                Ok(true) => return Ok(id),
                Ok(false) => {}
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
        // Validate the digest as well as existence using bounded streaming I/O.
        // This makes corruption observable without buffering full blobs in RAM.
        match self.stream_verify_object(id, None)? {
            (StreamVerifyDetail::Valid, _) => Ok(true),
            (StreamVerifyDetail::Missing, _) => Ok(false),
            (StreamVerifyDetail::DigestMismatch { actual }, _) => Err(BlobDigestMismatch {
                expected: id.0.clone(),
                actual,
            }
            .into()),
            (StreamVerifyDetail::SizeLimitExceeded { observed_bytes }, _) => {
                bail!("unbounded blob verification hit unexpected size limit ({observed_bytes})")
            }
        }
    }
}

impl FilesystemBlobStore {
    pub(crate) fn verify_bounded(
        &self,
        id: &BlobId,
        max_bytes: usize,
    ) -> Result<BoundedBlobVerifyOutcome> {
        self.verify_bounded_with_evidence(id, max_bytes)
            .map(|(outcome, _)| outcome)
    }

    pub(crate) fn verify_bounded_with_evidence(
        &self,
        id: &BlobId,
        max_bytes: usize,
    ) -> Result<(BoundedBlobVerifyOutcome, Option<BlobFileEvidence>)> {
        let (detail, evidence) = self.stream_verify_object(id, Some(max_bytes))?;
        let outcome = match detail {
            StreamVerifyDetail::Valid => BoundedBlobVerifyOutcome::Valid,
            StreamVerifyDetail::Missing => BoundedBlobVerifyOutcome::Missing,
            StreamVerifyDetail::DigestMismatch { .. } => BoundedBlobVerifyOutcome::DigestMismatch,
            StreamVerifyDetail::SizeLimitExceeded { observed_bytes } => {
                BoundedBlobVerifyOutcome::SizeLimitExceeded { observed_bytes }
            }
        };
        Ok((outcome, evidence))
    }

    /// Perform an O(1) qualified metadata check on an existing CAS object
    /// without opening or hashing its bytes.
    pub(crate) fn stat_object(&self, id: &BlobId) -> Result<Option<BlobFileEvidence>> {
        let path = self.object_path(id)?;
        if !super::sync::qualify_cache_file(&path, false)? {
            return Ok(None);
        }
        match fs::metadata(&path) {
            Ok(metadata) => Ok(Some(BlobFileEvidence::from_metadata(&metadata))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("stat blob {}", path.display())),
        }
    }

    /// Read and digest-verify a bounded CAS object while capturing filesystem
    /// evidence from the open handle so callers can detect concurrent replacement.
    pub(crate) fn read_bounded_with_evidence(
        &self,
        id: &BlobId,
        max_bytes: usize,
    ) -> Result<BoundedBlobReadOutcome> {
        let path = self.object_path(id)?;
        if !super::sync::qualify_cache_file(&path, false)? {
            return Ok(BoundedBlobReadOutcome::Missing);
        }
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BoundedBlobReadOutcome::Missing);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("read blob {}", path.display()));
            }
        };
        let before_meta = file
            .metadata()
            .with_context(|| format!("stat blob {}", path.display()))?;
        let before_evidence = BlobFileEvidence::from_metadata(&before_meta);
        if before_meta.len() > max_bytes as u64 {
            return Ok(BoundedBlobReadOutcome::SizeLimitExceeded {
                observed_bytes: before_meta.len(),
            });
        }
        let mut bytes = Vec::with_capacity(before_meta.len().min(max_bytes as u64) as usize);
        let mut limited = file.take((max_bytes as u64).saturating_add(1));
        limited
            .read_to_end(&mut bytes)
            .with_context(|| format!("read blob {}", path.display()))?;
        let file = limited.into_inner();
        if bytes.len() > max_bytes {
            return Ok(BoundedBlobReadOutcome::SizeLimitExceeded {
                observed_bytes: bytes.len() as u64,
            });
        }
        let after_meta = file
            .metadata()
            .with_context(|| format!("stat blob {}", path.display()))?;
        let after_evidence = BlobFileEvidence::from_metadata(&after_meta);
        let stable_evidence = (before_evidence == after_evidence
            && bytes.len() as u64 == after_evidence.len())
        .then_some(after_evidence);

        let actual = blake3::hash(&bytes).to_hex();
        if actual.as_str() != id.0 {
            return Ok(BoundedBlobReadOutcome::DigestMismatch {
                evidence: stable_evidence,
            });
        }
        Ok(BoundedBlobReadOutcome::Valid { bytes })
    }

    /// Write and `sync_all` a candidate CAS object to a private temporary file
    /// outside `project.lock`. Callers should hold a `CachePinGuard` so GC does
    /// not sweep the temporary file before locked publication.
    pub(crate) fn stage_temp_object(
        &self,
        bytes: &[u8],
        max_bytes: usize,
    ) -> Result<StagedBlobObject> {
        let id = BlobId(blake3::hash(bytes).to_hex().to_string());
        if bytes.len() > max_bytes {
            return Err(BlobSizeLimitExceeded {
                blob_id: id.0,
                max_bytes,
                observed_bytes: bytes.len() as u64,
            }
            .into());
        }
        let temp_path = self.temporary_path(&id)?;
        ensure!(
            !super::sync::qualify_cache_file(&temp_path, true)?,
            "cache temporary blob file already exists"
        );
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .with_context(|| format!("create temporary blob file {}", temp_path.display()))?;
        let staged = StagedBlobObject {
            blob_id: id,
            byte_len: bytes.len(),
            temp_path: temp_path.clone(),
            published: false,
        };
        file.write_all(bytes)
            .with_context(|| format!("write temporary blob file {}", temp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync temporary blob file {}", temp_path.display()))?;
        drop(file);
        Ok(staged)
    }

    /// Publish an outside-lock staged CAS object under `project.lock` using O(1)
    /// qualification, metadata ceiling check, and atomic rename.
    ///
    /// Returns `Ok(None)` without overwriting if an existing object at the
    /// destination strictly exceeds `max_bytes`.
    pub(crate) fn publish_staged_object_locked(
        &self,
        staged: &mut StagedBlobObject,
        max_bytes: usize,
    ) -> Result<Option<BlobId>> {
        if staged.byte_len > max_bytes {
            return Err(BlobSizeLimitExceeded {
                blob_id: staged.blob_id.0.clone(),
                max_bytes,
                observed_bytes: staged.byte_len as u64,
            }
            .into());
        }
        ensure!(
            !staged.published,
            "staged blob object {} was already published",
            staged.blob_id.0
        );
        ensure!(
            super::sync::qualify_cache_file(&staged.temp_path, false)?,
            "staged temporary blob file {} is missing",
            staged.temp_path.display()
        );
        let destination = self.object_path(&staged.blob_id)?;
        if let Some(existing) = self.stat_object(&staged.blob_id)?
            && existing.len() > max_bytes as u64
        {
            return Ok(None);
        }
        super::sync::qualify_cache_file(&destination, true)?;
        fs::rename(&staged.temp_path, &destination).with_context(|| {
            format!(
                "publish staged blob {} as {}",
                staged.temp_path.display(),
                destination.display()
            )
        })?;
        staged.published = true;
        if let Some(parent) = destination.parent()
            && let Ok(directory) = fs::File::open(parent)
        {
            let _ = directory.sync_all();
        }
        Ok(Some(staged.blob_id.clone()))
    }

    fn stream_verify_object(
        &self,
        id: &BlobId,
        max_bytes: Option<usize>,
    ) -> Result<(StreamVerifyDetail, Option<BlobFileEvidence>)> {
        let path = self.object_path(id)?;
        if !super::sync::qualify_cache_file(&path, false)? {
            return Ok((StreamVerifyDetail::Missing, None));
        }
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((StreamVerifyDetail::Missing, None));
            }
            Err(error) => {
                return Err(error).with_context(|| format!("read blob {}", path.display()));
            }
        };
        let before_meta = file
            .metadata()
            .with_context(|| format!("stat blob {}", path.display()))?;
        let before_evidence = BlobFileEvidence::from_metadata(&before_meta);
        if let Some(limit) = max_bytes
            && before_meta.len() > limit as u64
        {
            return Ok((
                StreamVerifyDetail::SizeLimitExceeded {
                    observed_bytes: before_meta.len(),
                },
                Some(before_evidence),
            ));
        }

        let mut hasher = blake3::Hasher::new();
        let mut buffer = [0u8; STREAM_VERIFY_BUFFER_BYTES];
        let mut total_bytes = 0u64;
        loop {
            let max_read = if let Some(limit) = max_bytes {
                let remaining = (limit as u64).saturating_sub(total_bytes);
                remaining.saturating_add(1).min(buffer.len() as u64) as usize
            } else {
                buffer.len()
            };
            let read = match file.read(&mut buffer[..max_read]) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("read blob {}", path.display()));
                }
            };
            total_bytes = total_bytes.saturating_add(read as u64);
            if let Some(limit) = max_bytes
                && total_bytes > limit as u64
            {
                let after_evidence = file
                    .metadata()
                    .ok()
                    .map(|meta| BlobFileEvidence::from_metadata(&meta))
                    .or(Some(before_evidence));
                return Ok((
                    StreamVerifyDetail::SizeLimitExceeded {
                        observed_bytes: total_bytes,
                    },
                    after_evidence,
                ));
            }
            hasher.update(&buffer[..read]);
        }

        let after_meta = file
            .metadata()
            .with_context(|| format!("stat blob {}", path.display()))?;
        let after_evidence = BlobFileEvidence::from_metadata(&after_meta);
        let stable_evidence = (before_evidence == after_evidence
            && total_bytes == after_evidence.len())
        .then_some(after_evidence);

        let actual = hasher.finalize().to_hex().to_string();
        if actual != id.0 {
            return Ok((
                StreamVerifyDetail::DigestMismatch { actual },
                stable_evidence,
            ));
        }
        Ok((StreamVerifyDetail::Valid, stable_evidence))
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
