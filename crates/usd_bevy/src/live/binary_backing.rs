use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::ar::{self, AssetBuffer, SharedBuffer};
use openusd::sdf::AbstractData;

use super::visual_stage::binding_key;

/// Pinned recipe identifier binding qualified binary crate layers to the
/// exact OpenUSD writer/reader semantics verified at qualification time.
pub const BINARY_BACKING_RECIPE_ID: &str = "openusd-0.9.0-29e87dd-usdc-v2";

/// Context identifier describing authored-layer binary mirrors produced
/// without flattening or rewriting relative asset paths.
pub const LAYER_MIRROR_CONTEXT_ID: &str = "authored-no-rewrite-v1";

/// Default maximum encoded byte size accepted when encoding a canonical
/// `.usda` layer into a binary crate backing buffer.
pub const DEFAULT_MAX_BINARY_LAYER_BYTES: usize = 64 * 1024 * 1024;

/// Computes a domain-separated BLAKE3 key uniquely identifying a persisted
/// binary mirror for a canonical `.usda` digest, recipe, and context.
pub fn layer_mirror_key(canonical_blake3: [u8; 32], recipe_id: &str, context_id: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nemeton.layer-binary-mirror-key.v1\0");
    hasher.update(&canonical_blake3);
    hasher.update(&(recipe_id.len() as u64).to_le_bytes());
    hasher.update(recipe_id.as_bytes());
    hasher.update(&(context_id.len() as u64).to_le_bytes());
    hasher.update(context_id.as_bytes());
    *hasher.finalize().as_bytes()
}

/// In-memory `Write + Seek` sink that rejects writes and seeks past a fixed
/// byte budget before growing its backing buffer.
struct BoundedWriteCursor {
    bytes: Vec<u8>,
    pos: usize,
    max_bytes: usize,
}

impl BoundedWriteCursor {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            pos: 0,
            max_bytes,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for BoundedWriteCursor {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let end = self.pos.checked_add(buf.len()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "encoded binary layer exceeds maximum output budget of {} bytes",
                    self.max_bytes
                ),
            )
        })?;
        if end > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "encoded binary layer exceeds maximum output budget of {} bytes",
                    self.max_bytes
                ),
            ));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if end > self.bytes.len() {
            self.bytes.resize(end, 0);
        }
        self.bytes[self.pos..end].copy_from_slice(buf);
        self.pos = end;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for BoundedWriteCursor {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let target = match style {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::End(offset) => i128::try_from(self.bytes.len())
                .ok()
                .and_then(|len| len.checked_add(i128::from(offset)))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek offset overflowed binary layer output cursor",
                    )
                })?,
            SeekFrom::Current(offset) => i128::try_from(self.pos)
                .ok()
                .and_then(|pos| pos.checked_add(i128::from(offset)))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek offset overflowed binary layer output cursor",
                    )
                })?,
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position in binary layer output cursor",
            ));
        }
        let max_bytes = i128::try_from(self.max_bytes).unwrap_or(i128::MAX);
        if target > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "encoded binary layer seek exceeds maximum output budget of {} bytes",
                    self.max_bytes
                ),
            ));
        }
        let pos = usize::try_from(target).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "encoded binary layer seek exceeds maximum output budget of {} bytes",
                    self.max_bytes
                ),
            )
        })?;
        self.pos = pos;
        Ok(pos as u64)
    }
}

/// Digest-verified and equivalence-qualified binary crate backing for a
/// canonical `.usda` layer.
#[derive(Debug, Clone)]
pub struct QualifiedBinaryLayer {
    canonical_blake3: [u8; 32],
    artifact_blake3: [u8; 32],
    recipe_id: &'static str,
    usdc_bytes: SharedBuffer,
}

impl QualifiedBinaryLayer {
    /// BLAKE3 digest of the canonical UTF-8 `.usda` source bytes.
    pub fn canonical_blake3(&self) -> [u8; 32] {
        self.canonical_blake3
    }

    /// BLAKE3 digest of the qualified immutable binary crate bytes.
    pub fn artifact_blake3(&self) -> [u8; 32] {
        self.artifact_blake3
    }

    /// Pinned encoding and verification recipe identifier.
    pub fn recipe_id(&self) -> &'static str {
        self.recipe_id
    }

    /// Byte length of the qualified binary crate buffer.
    pub fn byte_len(&self) -> usize {
        self.usdc_bytes.as_ref().len()
    }

    /// Returns `true` when the binary crate buffer is backed by a sealed
    /// read-only mapping rather than heap memory.
    pub fn is_mapped(&self) -> bool {
        self.usdc_bytes.is_mapping()
    }

    /// Raw qualified immutable binary crate bytes.
    pub fn usdc_bytes(&self) -> &[u8] {
        self.usdc_bytes.as_ref()
    }
}

/// Immutable registry of digest-verified binary crate buffers keyed by
/// canonical logical `.usda` layer paths.
///
/// The canonical `.usda` source bytes remain authoritative for identity,
/// relative asset anchoring, source proofs, and saving. Binary backing is
/// admitted only when the layer is sealed, non-dirty, non-package-relative,
/// `.usda`, qualified against the canonical layer under the pinned recipe,
/// matches both canonical and artifact BLAKE3 digests, and begins with valid
/// crate magic.
#[derive(Debug, Clone, Default)]
pub struct QualifiedBinaryBacking {
    layers: BTreeMap<PathBuf, QualifiedBinaryLayer>,
}

/// Per-registry admission report recorded while opening or synchronizing a
/// sealed stage with a [`QualifiedBinaryBacking`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryBinaryAdmission {
    pub admitted: BTreeSet<PathBuf>,
    pub mapped: BTreeSet<PathBuf>,
    pub fallback_reasons: BTreeMap<PathBuf, String>,
}

/// Admission report tracking binary backing outcomes independently for the
/// canonical authoring registry and the visual projection registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinaryBackingAdmission {
    pub canonical: RegistryBinaryAdmission,
    pub visual: RegistryBinaryAdmission,
}

impl QualifiedBinaryBacking {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// Returns read-only qualification metadata for `canonical_path`, if
    /// present.
    pub fn layer(&self, canonical_path: impl AsRef<Path>) -> Option<&QualifiedBinaryLayer> {
        let key = normalize_binary_backing_key(canonical_path.as_ref());
        self.layers.get(&key)
    }

    /// Verifies that `candidate_usdc_bytes` is a valid binary crate with exact
    /// authored-layer typed equivalence to `canonical_usda_bytes` before
    /// recording it under `canonical_path`.
    pub fn qualify_candidate_layer(
        &mut self,
        canonical_path: impl AsRef<Path>,
        canonical_usda_bytes: &[u8],
        candidate_usdc_bytes: impl Into<SharedBuffer>,
    ) -> Result<()> {
        let key = validate_layer_key(canonical_path.as_ref())?;
        let text = std::str::from_utf8(canonical_usda_bytes)
            .context("canonical USDA layer must be valid UTF-8")?;
        let original = openusd::usda::parse(text).context("parse canonical USDA layer")?;
        self.qualify_parsed_candidate(
            key,
            canonical_usda_bytes,
            &original,
            candidate_usdc_bytes.into(),
        )
    }

    /// Encodes a canonical `.usda` layer into an in-memory binary crate
    /// without flattening or rewriting relative asset paths, using
    /// [`DEFAULT_MAX_BINARY_LAYER_BYTES`] as the output budget, then qualifies
    /// it against the parsed canonical layer before inserting it.
    pub fn encode_and_qualify_usda_layer(
        &mut self,
        canonical_path: impl AsRef<Path>,
        canonical_usda_bytes: &[u8],
    ) -> Result<()> {
        self.encode_and_qualify_usda_layer_bounded(
            canonical_path,
            canonical_usda_bytes,
            DEFAULT_MAX_BINARY_LAYER_BYTES,
        )
    }

    /// Encodes a canonical `.usda` layer into an in-memory binary crate
    /// without flattening or rewriting relative asset paths while enforcing
    /// `max_output_bytes` during writing, then qualifies it against the parsed
    /// canonical layer before inserting it.
    pub fn encode_and_qualify_usda_layer_bounded(
        &mut self,
        canonical_path: impl AsRef<Path>,
        canonical_usda_bytes: &[u8],
        max_output_bytes: usize,
    ) -> Result<()> {
        ensure!(
            max_output_bytes > 0,
            "binary layer output budget must be greater than zero"
        );
        let key = validate_layer_key(canonical_path.as_ref())?;
        let text = std::str::from_utf8(canonical_usda_bytes)
            .context("canonical USDA layer must be valid UTF-8")?;
        let original = openusd::usda::parse(text).context("parse canonical USDA layer")?;
        let mut bounded_cursor = BoundedWriteCursor::new(max_output_bytes);
        openusd::usdc::CrateWriter::write(&original, &mut bounded_cursor)
            .context("encode binary backing crate")?;
        let encoded = bounded_cursor.into_inner();
        ensure!(
            encoded.len() <= max_output_bytes,
            "encoded binary layer exceeds maximum output budget of {max_output_bytes} bytes for {}",
            key.display()
        );
        self.qualify_parsed_candidate(
            key,
            canonical_usda_bytes,
            &original,
            SharedBuffer::new(encoded),
        )
    }

    /// Convenience constructor encoding and qualifying a single canonical
    /// `.usda` layer using [`DEFAULT_MAX_BINARY_LAYER_BYTES`].
    pub fn from_canonical_usda_layer(
        canonical_path: impl AsRef<Path>,
        canonical_usda_bytes: &[u8],
    ) -> Result<Self> {
        Self::from_canonical_usda_layer_bounded(
            canonical_path,
            canonical_usda_bytes,
            DEFAULT_MAX_BINARY_LAYER_BYTES,
        )
    }

    /// Convenience constructor encoding and qualifying a single canonical
    /// `.usda` layer while enforcing `max_output_bytes` during writing.
    pub fn from_canonical_usda_layer_bounded(
        canonical_path: impl AsRef<Path>,
        canonical_usda_bytes: &[u8],
        max_output_bytes: usize,
    ) -> Result<Self> {
        let mut backing = Self::new();
        backing.encode_and_qualify_usda_layer_bounded(
            canonical_path,
            canonical_usda_bytes,
            max_output_bytes,
        )?;
        Ok(backing)
    }

    fn qualify_parsed_candidate(
        &mut self,
        key: PathBuf,
        canonical_usda_bytes: &[u8],
        original: &openusd::sdf::Data,
        usdc_bytes: SharedBuffer,
    ) -> Result<()> {
        ensure!(
            !usdc_bytes.is_empty() && usdc_bytes.starts_with(openusd::usdc::MAGIC),
            "binary backing candidate is empty or lacks PXR-USDC magic: {}",
            key.display()
        );
        let decoded = openusd::usdc::CrateData::open(AssetBuffer::Shared(usdc_bytes.clone()), true)
            .with_context(|| format!("decode binary backing candidate for {}", key.display()))?;
        verify_authored_layer_equivalence(original, &decoded)
            .with_context(|| format!("verify authored parity for {}", key.display()))?;
        let canonical_blake3 = *blake3::hash(canonical_usda_bytes).as_bytes();
        let artifact_blake3 = *blake3::hash(usdc_bytes.as_ref()).as_bytes();
        self.layers.insert(
            key,
            QualifiedBinaryLayer {
                canonical_blake3,
                artifact_blake3,
                recipe_id: BINARY_BACKING_RECIPE_ID,
                usdc_bytes,
            },
        );
        Ok(())
    }

    pub(super) fn contains_key(&self, key: &Path) -> bool {
        self.layers.contains_key(key)
    }

    pub(super) fn get_by_key(&self, key: &Path) -> Option<&QualifiedBinaryLayer> {
        self.layers.get(key)
    }

    pub(super) fn verify_entry(
        entry: &QualifiedBinaryLayer,
        canonical_bytes: &[u8],
    ) -> std::result::Result<SharedBuffer, &'static str> {
        if entry.recipe_id != BINARY_BACKING_RECIPE_ID {
            return Err("binary_recipe_mismatch");
        }
        if entry.canonical_blake3 != *blake3::hash(canonical_bytes).as_bytes() {
            return Err("source_proof_digest_mismatch");
        }
        if entry.usdc_bytes.is_empty() || !entry.usdc_bytes.starts_with(openusd::usdc::MAGIC) {
            return Err("invalid_usdc_magic_or_empty");
        }
        if *blake3::hash(entry.usdc_bytes.as_ref()).as_bytes() != entry.artifact_blake3 {
            return Err("artifact_integrity_mismatch");
        }
        Ok(entry.usdc_bytes.clone())
    }

    pub(super) fn upgrade_project_mappings(&mut self, root_path: &Path, project_root: &Path) {
        let root_key = binding_key(root_path);
        let project_key = binding_key(project_root);
        for (logical, entry) in &mut self.layers {
            if logical != &root_key
                && logical.starts_with(&project_key)
                && is_usda_path(logical)
                && ar::split_package_relative_path_outer(&logical.to_string_lossy()).is_none()
                && entry.recipe_id == BINARY_BACKING_RECIPE_ID
                && entry.usdc_bytes.starts_with(openusd::usdc::MAGIC)
                && let Some(view) = super::sealed_source::mapped_copy(&entry.usdc_bytes)
                && *blake3::hash(view.as_ref()).as_bytes() == entry.artifact_blake3
            {
                entry.usdc_bytes = view;
            }
        }
    }
}

fn validate_layer_key(path: &Path) -> Result<PathBuf> {
    let key = normalize_binary_backing_key(path);
    ensure!(
        ar::split_package_relative_path_outer(&key.to_string_lossy()).is_none(),
        "binary backing cannot target package-relative path: {}",
        key.display()
    );
    ensure!(
        is_usda_path(&key),
        "binary backing requires a canonical .usda path: {}",
        key.display()
    );
    Ok(key)
}

pub(super) fn verify_authored_layer_equivalence(
    original: &impl AbstractData,
    decoded: &impl AbstractData,
) -> Result<()> {
    let original_paths = original.spec_paths();
    let decoded_paths = decoded.spec_paths();
    ensure!(
        !original_paths.is_empty(),
        "canonical USDA layer contains no authored specs"
    );
    ensure!(
        original_paths == decoded_paths,
        "binary backing spec paths differ from canonical layer (canonical={}, candidate={})",
        original_paths.len(),
        decoded_paths.len()
    );
    for path in &original_paths {
        let original_type = original.spec_type(path);
        let decoded_type = decoded.spec_type(path);
        ensure!(
            original_type.is_some() && original_type == decoded_type,
            "binary backing spec type differs at {path} (canonical={original_type:?}, candidate={decoded_type:?})"
        );
        let original_fields = original
            .list_fields(path)
            .with_context(|| format!("canonical layer spec {path}: list_fields returned None"))?;
        let decoded_fields = decoded
            .list_fields(path)
            .with_context(|| format!("binary candidate spec {path}: list_fields returned None"))?;
        ensure!(
            original_fields == decoded_fields,
            "binary backing field list or authored field order differs at {path}"
        );
        for field in &original_fields {
            let original_value = original
                .try_field(path, field)
                .with_context(|| format!("read canonical layer field {path}.{field}"))?
                .with_context(|| {
                    format!(
                        "listed authored field '{field}' on '{path}' decoded to None in canonical layer"
                    )
                })?;
            let decoded_value = decoded
                .try_field(path, field)
                .with_context(|| format!("decode binary candidate field {path}.{field}"))?
                .with_context(|| {
                    format!(
                        "listed authored field '{field}' on '{path}' decoded to None in binary candidate"
                    )
                })?;
            ensure!(
                original_value.as_ref() == decoded_value.as_ref(),
                "binary backing typed value or sequence order differs at {path}.{field}"
            );
        }
    }
    Ok(())
}

pub(super) fn is_usda_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"))
}

pub(super) fn normalize_binary_backing_key(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    binding_key(&resolved)
}

#[cfg(test)]
#[path = "../../tests/unit/live/binary_backing_tests.rs"]
mod tests;
